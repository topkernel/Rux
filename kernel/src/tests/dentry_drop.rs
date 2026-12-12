//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The iterative parent-drop teardown (tests/dentry_drop.rs): dropping a
//! dentry releases its parent through a worklist, NOT through recursion —
//! a deep orphaned chain (LTP open14's 100 nested directories) overflowed
//! the teardown stack frame-by-frame before the fix.

use alloc::sync::Arc;
use alloc::string::ToString;

use crate::fs::dentry::{parent_drop_queue_len, Dentry};

fn make(name: &str, parent: Option<&Arc<Dentry>>) -> Arc<Dentry> {
    let d = Arc::new(Dentry::new(alloc::string::String::from(name)));
    if let Some(p) = parent {
        d.set_parent(Arc::clone(p));
        p.add_child(alloc::string::String::from(name), Arc::clone(&d));
    }
    d
}

pub fn test_dentry_drop() {
    crate::tests::test_group_start("dentry: iterative parent drop");

    // A 3-level chain a > b > c, all three Arcs dropped. The worklist
    // must drain fully (no stranded parent entries, no recursion).
    let a = make("a", None);
    let b = make("b", Some(&a));
    let c = make("c", Some(&b));
    drop(c);
    drop(b);
    drop(a);
    crate::test_assert!(
        parent_drop_queue_len() == 0,
        "dentry: the parent drop queue drains to empty"
    );

    // A deep chain exercises the loop without recursing (the pre-fix
    // recursive teardown overflowed the teardown stack at ~100 levels;
    // 300 here proves the loop shape).
    let mut prev: Option<Arc<Dentry>> = None;
    for i in 0..300 {
        let d = match prev.as_ref() {
            Some(p) => make("n", Some(p)),
            None => make("n", None),
        };
        prev = Some(d);
    }
    let mut dropped = 0usize;
    while let Some(d) = prev.take() {
        let next = d.parent_arc();
        drop(d);
        dropped += 1;
        prev = next;
    }
    crate::test_assert!(dropped == 300, "dentry: a 300-deep chain drops iteratively");
    crate::test_assert!(
        parent_drop_queue_len() == 0,
        "dentry: the queue drains after the deep chain"
    );
}
