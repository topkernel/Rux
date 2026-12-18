//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The write-back dirty-bit rules of fs/page_cache.rs
//! (tests/page_cache_writeback.rs).
//!
//! A flush takes a frame's bytes AND its dirty bit when it collects the
//! page. The rules that follow from it, each one the ftest01 shape needs:
//! a write that lands in the frame while the flush is in flight survives
//! the flush's completion; a second flush does not take the same page
//! twice; a write that did not reach the file gives the bit back; a frame
//! a truncate retired while the flush held it is no longer the file's,
//! and is not revived under the flush.

use crate::fs::page_cache::{dirty_pages, get_page_cache};
use crate::mm::PAGE_SIZE;

pub fn test_page_cache_writeback() {
    crate::tests::test_group_start("page-cache write-back dirty-bit rules");

    let pc = get_page_cache();
    const FS: u64 = 0xCA_CEFACE;
    const INO: u64 = 43;
    const INO_CUT: u64 = 44;

    let before = dirty_pages();
    let zeros = [0u8; PAGE_SIZE];
    let ps = PAGE_SIZE as u64;
    let mut run: [(u64, u64); 8] = [(0, 0); 8];

    // ---- 1. the flush takes the dirty bit at collection -----------------
    crate::test_assert!(pc.insert_dirty(FS, INO, 0, &zeros), "wb: page 0 installed dirty");
    crate::test_assert!(dirty_pages() == before + 1, "wb: the new page is counted dirty");
    let n = pc.collect_dirty_range(FS, INO, 0, u64::MAX, &mut run);
    crate::test_assert!(n == 1 && run[0].0 == 0, "wb: the flush collects page 0");
    let pfn0 = run[0].1;
    crate::test_assert!(dirty_pages() == before, "wb: the flush takes the dirty bit");
    crate::test_assert!(
        pc.dirty_extent_hint(FS, INO) == Some(ps),
        "wb: a page in write-back still bounds the unwritten tail"
    );
    crate::test_assert!(
        pc.collect_dirty_range(FS, INO, 0, u64::MAX, &mut run[1..]) == 0,
        "wb: a second flush does not collect the page again"
    );
    crate::test_assert!(pc.frame_is_live(FS, INO, 0, pfn0), "wb: the staged frame is the file's");

    // A write lands in the frame while the flush is in flight: the
    // buffered-write path's pin, copy, mark_dirty, put.
    if let Some(frame) = pc.get(FS, INO, 0) {
        // SAFETY: get() returns the pinned frame, PAGE_SIZE bytes long.
        unsafe { core::ptr::write_volatile(frame as *mut u8, 0x5A) };
        pc.mark_dirty(FS, INO, 0);
        pc.put(FS, INO, 0);
    } else {
        crate::test_assert!(false, "wb: the frame is readable during the flush");
    }
    pc.flush_done(FS, INO, &[(0, pfn0, true)]);
    crate::test_assert!(
        pc.dirty_extent_hint(FS, INO) == Some(ps),
        "wb: a write that landed during the flush survives the flush's completion"
    );
    crate::test_assert!(dirty_pages() == before + 1, "wb: the frame is dirty again");
    // The next flush writes the frame a second time, and then it is clean.
    let n = pc.collect_dirty_range(FS, INO, 0, u64::MAX, &mut run);
    crate::test_assert!(n == 1 && run[0].1 == pfn0, "wb: the next flush collects the frame");
    pc.flush_done(FS, INO, &[(0, pfn0, true)]);
    crate::test_assert!(pc.dirty_extent_hint(FS, INO).is_none(), "wb: written back: clean");
    crate::test_assert!(dirty_pages() == before, "wb: clean pages are not counted");

    // ---- 2. a write that did not reach the file gives the bit back ------
    crate::test_assert!(pc.insert_dirty(FS, INO, 1, &zeros), "wb: page 1 installed dirty");
    let n = pc.collect_dirty_range(FS, INO, 0, u64::MAX, &mut run);
    crate::test_assert!(n == 1 && run[0].0 == 1, "wb: the flush collects page 1");
    let pfn1 = run[0].1;
    pc.flush_done(FS, INO, &[(1, pfn1, false)]);
    crate::test_assert!(
        pc.dirty_extent_hint(FS, INO) == Some(2 * ps),
        "wb: a failed write-back leaves the page dirty"
    );

    // ---- 3. a truncate retires the frame the flush holds ----------------
    crate::test_assert!(
        pc.insert_dirty(FS, INO_CUT, 0, &zeros),
        "wb: the cut file's page installed dirty"
    );
    let n = pc.collect_dirty_range(FS, INO_CUT, 0, u64::MAX, &mut run);
    crate::test_assert!(n == 1, "wb: the flush collects the cut file's page");
    let pfn_cut = run[0].1;
    crate::test_assert!(pc.frame_is_live(FS, INO_CUT, 0, pfn_cut), "wb: staged: the file's");
    pc.invalidate_inode(FS, INO_CUT);
    crate::test_assert!(!pc.frame_is_live(FS, INO_CUT, 0, pfn_cut), "wb: retired: not the file's");
    crate::test_assert!(!pc.resident(FS, INO_CUT, 0), "wb: a retired frame serves no reader");

    // ---- 4. the retired frame is not revived under the flush ------------
    crate::test_assert!(
        pc.insert_dirty(FS, INO_CUT, 0, &zeros) == false,
        "wb: a frame a flush still writes back is not revived"
    );
    crate::test_assert!(!pc.frame_is_live(FS, INO_CUT, 0, pfn_cut), "wb: still retired");
    pc.flush_done(FS, INO_CUT, &[(0, pfn_cut, true)]);
    crate::test_assert!(
        pc.dirty_extent_hint(FS, INO_CUT).is_none(),
        "wb: the flush's completion releases the retired frame"
    );
    crate::test_assert!(
        pc.insert_dirty(FS, INO_CUT, 0, &zeros),
        "wb: once the flush is done the page is cacheable again"
    );

    // A mapped frame (a pin the flush does not own) keeps its dirty bit:
    // the mapper may store again, and the next flush rewrites the page.
    if let Some(_frame) = pc.get(FS, INO_CUT, 0) {
        let n = pc.collect_dirty_range(FS, INO_CUT, 0, u64::MAX, &mut run);
        crate::test_assert!(n == 1, "wb: the flush collects the mapped page");
        crate::test_assert!(
            pc.dirty_extent_hint(FS, INO_CUT) == Some(ps),
            "wb: a frame a mapping pins keeps its dirty bit"
        );
        pc.flush_done(FS, INO_CUT, &[(0, run[0].1, true)]);
        crate::test_assert!(
            pc.dirty_extent_hint(FS, INO_CUT) == Some(ps),
            "wb: ... and stays dirty after the flush"
        );
        pc.put(FS, INO_CUT, 0);
    } else {
        crate::test_assert!(false, "wb: the revived frame is readable");
    }

    pc.invalidate_inode(FS, INO);
    pc.invalidate_inode(FS, INO_CUT);
    crate::test_assert!(dirty_pages() == before, "wb: no dirty page of these files is left");
}
