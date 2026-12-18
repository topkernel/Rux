//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The validation of lock-free extent-tree walks against the sections
//! that change a tree (fs/ext4/extent.rs: TREE_STATE, TreeWrite,
//! tree_read).
//!
//! A walk's result is used only when no tree changed while the walk ran.
//! A section of the changing code brackets every tree change; the rules
//! checked here: a quiet walk is taken as it is; a section that starts
//! and ends inside a walk makes the reader walk again; a section counts
//! as in progress from its start to its end and advances the generation
//! by exactly one when it ends; sections nest.

use crate::fs::ext4::extent::{tree_read, TreeWrite, TREE_STATE};
use core::sync::atomic::{AtomicU32, Ordering};

/// Walks the test's closure made so far.
static WALKS: AtomicU32 = AtomicU32::new(0);

/// The low half of the state word: the sections in progress.
fn active(state: u64) -> u32 {
    state as u32
}

/// The high half: advanced once per section that ended.
fn generation(state: u64) -> u32 {
    (state >> 32) as u32
}

pub fn test_extent_tree_read() {
    crate::tests::test_group_start("extent tree walk validation");

    // ---- 1. a quiet walk is taken as it is ------------------------------
    // A section that runs on another CPU during the test is allowed to
    // repeat the walk: the check is that a walk is repeated only when the
    // state word moved.
    WALKS.store(0, Ordering::SeqCst);
    let before = TREE_STATE.load(Ordering::SeqCst);
    let out = tree_read(|| {
        WALKS.fetch_add(1, Ordering::SeqCst);
        7
    });
    let after = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(out == 7, "tr: the walk's result comes back");
    crate::test_assert!(
        WALKS.load(Ordering::SeqCst) == 1 || before != after,
        "tr: a walk is repeated only when a section moved the state word"
    );

    // ---- 2. a section that ran inside the walk invalidates it ------------
    // The closure plays a writer on another CPU: its first run brackets
    // a whole section. That run's result is not used; the reader walks
    // again and returns the second run's.
    WALKS.store(0, Ordering::SeqCst);
    let out = tree_read(|| {
        let n = WALKS.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            drop(TreeWrite::new());
        }
        11
    });
    crate::test_assert!(out == 11, "tr: the repeated walk's result comes back");
    crate::test_assert!(
        WALKS.load(Ordering::SeqCst) >= 2,
        "tr: a walk that met a section is not used: the reader walks again"
    );

    // ---- 3. a section is counted while it runs and moves the generation --
    // Other sections may run on other CPUs during a unit-test boot, so
    // the checks are relative: this section adds one to the count for as
    // long as it lives and adds one to the generation when it ends.
    let before = TREE_STATE.load(Ordering::SeqCst);
    let section = TreeWrite::new();
    let during = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        active(during).wrapping_sub(active(before)) >= 1,
        "tr: a section in progress is counted"
    );
    drop(section);
    let after = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        generation(after).wrapping_sub(generation(during)) >= 1,
        "tr: the end of a section advances the generation"
    );
    crate::test_assert!(
        active(after) <= active(during).wrapping_sub(1),
        "tr: the end of a section removes its count"
    );

    // ---- 4. sections nest -----------------------------------------------
    let before = TREE_STATE.load(Ordering::SeqCst);
    let outer = TreeWrite::new();
    let inner = TreeWrite::new();
    let during = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        active(during).wrapping_sub(active(before)) >= 2,
        "tr: two sections of one task are both counted"
    );
    drop(inner);
    let middle = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        generation(middle).wrapping_sub(generation(during)) >= 1
            && active(middle) >= active(during).wrapping_sub(1),
        "tr: the inner section's end moves the word with the outer one still open"
    );
    drop(outer);
    let after = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        generation(after).wrapping_sub(generation(middle)) >= 1,
        "tr: the outer section's end moves the word again"
    );

    // ---- 5. a walk inside a section of the same task sees a busy tree ----
    // (It is the caller's own section: a writer's lookups between two of
    // its edits. The test only checks the busy reading, not the wait that
    // follows it, which belongs to the big lock.)
    let section = TreeWrite::new();
    let state = TREE_STATE.load(Ordering::SeqCst);
    crate::test_assert!(
        active(state) >= 1,
        "tr: a reader inside an open section does not see a quiet tree"
    );
    drop(section);
}
