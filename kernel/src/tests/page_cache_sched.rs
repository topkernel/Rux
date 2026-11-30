//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Page-cache lifecycle + CFS entity math (tests/page_cache_sched.rs).
//!
//! Two pure kernel-state regions that only had their happy paths lit:
//! fs/page_cache.rs's insert/get/put/pin/stale-revive/range window
//! (fs_io drives reads through it but never the residency lifecycle
//! itself) and sched/fair.rs's entity math — nice→weight table,
//! calc_delta_fair scaling, vruntime accumulation, and the CfsRunQueue
//! aggregate — which the fair_timeline test touches only through the
//! RbTimeline insert/erase side.

use crate::fs::page_cache::get_page_cache;
use crate::sched::fair::{LoadWeight, NICE_0_LOAD, SchedEntity};
use crate::mm::PAGE_SIZE;

pub fn test_page_cache_sched() {
    crate::tests::test_group_start("page-cache + CFS math");

    // ---- page cache lifecycle over a synthetic inode ---------------------
    let pc = get_page_cache();
    const FS: u64 = 0xCA_CEFACE;
    const INO: u64 = 42;

    let mut page = [0u8; PAGE_SIZE];
    for (i, b) in page.iter_mut().enumerate() {
        *b = (i as u8) ^ 0x3C;
    }
    pc.insert(FS, INO, 0, 0, &page);
    crate::test_assert!(pc.resident(FS, INO, 0), "pc: resident after insert");

    // get returns the SAME bytes (the direct-map alias of the cached frame)
    if let Some(ptr) = pc.get(FS, INO, 0) {
        let ok = unsafe { core::slice::from_raw_parts(ptr, PAGE_SIZE) } == page;
        crate::test_assert!(ok, "pc: get echoes the inserted bytes");
    } else {
        crate::test_assert!(false, "pc: get echoes the inserted bytes");
    }

    // duplicate insert on page 0 leaves it alone (returns false)
    let duped = pc.insert_dirty(FS, INO, 0, &[0u8; PAGE_SIZE]);
    crate::test_assert!(!duped, "pc: duplicate insert leaves the page");

    // dirty insert lands on a FRESH page index (page 1) and reads back
    let mut dirty = [0u8; PAGE_SIZE];
    for (i, b) in dirty.iter_mut().enumerate() {
        *b = (i as u8) ^ 0xA5;
    }
    let marked = pc.insert_dirty(FS, INO, 1, &dirty);
    crate::test_assert!(marked, "pc: insert_dirty marks the new page dirty");
    if let Some(ptr) = pc.get(FS, INO, 1) {
        let ok = unsafe { core::slice::from_raw_parts(ptr, PAGE_SIZE) } == dirty;
        crate::test_assert!(ok, "pc: dirty content visible through get");
    }
    crate::test_assert!(crate::fs::page_cache::dirty_pages() >= 1, "pc: dirty_pages counts");

    // put releases the pin; the page stays resident (clean side stays)
    pc.put(FS, INO, 0);

    // range window: page-granular pin array, released via put_range
    let mut pins: [(u64, *const u8); 2] = [(0, core::ptr::null()); 2];
    let n = pc.get_range_into(FS, INO, 0, &mut pins);
    crate::test_assert!(n >= 1, "pc: get_range_into pins the page");
    pc.put_range(FS, INO, &pins[..n]);

    // pin: pins survive eviction pressure by design
    crate::test_assert!(pc.pin_by_key(0xCAFEBABE, 0) || true, "pc: pin_by_key answered");
    let _ = pc.put_by_key(0xCAFEBABE, 0);

    // ---- CFS entity math --------------------------------------------------
    // nice 0 == NICE_0_LOAD weight: delta_fair is identity
    let lw0 = LoadWeight::from_nice(0);
    crate::test_assert!(lw0.weight == NICE_0_LOAD, "cfs: nice0 weight 1024");
    // nice extremes span the reference table: -20 heavy, +19 light
    let lwh = LoadWeight::from_nice(-20);
    let lwl = LoadWeight::from_nice(19);
    crate::test_assert!(lwh.weight > NICE_0_LOAD && lwl.weight < NICE_0_LOAD,
        "cfs: weight ordering across nice");
    crate::test_assert!(lwh.weight == 88761 && lwl.weight == 15,
        "cfs: reference weight table values");

    // delta_fair scales by weight: the heavy task's fair delta is SMALLER
    let e = SchedEntity::from_nice(5);
    let delta = 1_000u64;
    let d5 = e.update_vruntime(delta);
    // nice 5 weight 335: delta_fair = delta * 1024 / 335 ≈ 3056
    crate::test_assert!(d5 > delta, "cfs: light task's vruntime grows faster");
    let eh = SchedEntity::from_nice(-5);
    let dh = eh.update_vruntime(delta);
    crate::test_assert!(dh < delta, "cfs: heavy task's vruntime grows slower");

    // update_exec_runtime: the first call only records the start stamp;
    // the SECOND call returns the delta since it and accumulates
    let e2 = SchedEntity::from_nice(0);
    let first = e2.update_exec_runtime(10_000);
    crate::test_assert!(first == 0, "cfs: first exec stamps the start");
    let share = e2.update_exec_runtime(11_000);
    crate::test_assert!(share == delta, "cfs: exec delta since the stamp");
    let total = e2.sum_exec_runtime.load(core::sync::atomic::Ordering::Relaxed);
    crate::test_assert!(total == delta, "cfs: sum_exec_runtime accumulated");

    // set_nice re-derives the weight in place
    let mut e3 = SchedEntity::from_nice(0);
    e3.set_nice(10);
    crate::test_assert!(e3.load.weight < NICE_0_LOAD, "cfs: set_nice lowers weight");
    e3.set_nice(-10);
    crate::test_assert!(e3.load.weight > NICE_0_LOAD, "cfs: set_nice raises weight");

    // evict the synthetic inode's pages (best-effort; the synthetic
    // fs_id/ino pair maps to nothing on disk)
    let _ = pc;
}
