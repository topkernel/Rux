//! Boot-time unit tests of the count and the gate that keep a direct
//! read and a truncate of one inode apart (`fs::dio`).
//!
//! The rows here are the ones a boot task can reach: the word of an
//! inode through its transitions. The waits need two tasks and are held
//! by LTP dio_truncate (sixteen readers against a file that is
//! truncated and written again).

use super::{test_fail, test_group_start, test_pass};
use crate::fs::dio;
use crate::fs::inode::{Inode, InodeMode};

const GROUP: &str = "dio-gate";

pub fn test_dio_gate() {
    test_group_start(GROUP);

    let inode = Inode::new(12, InodeMode::new(InodeMode::S_IFREG | 0o600));

    let name = "a new inode counts no direct request and holds no gate";
    if inode.dio_in_flight() == 0 && !inode.dio_gated() {
        test_pass(name);
    } else {
        test_fail(name, "count or gate is not zero");
    }

    // Counted until the guard is dropped.
    let name = "a direct request is counted until its guard is dropped";
    let first = inode.dio_begin();
    let second = match inode.dio_try_begin() {
        Some(second) => second,
        None => {
            test_fail(name, "the second request was refused with no gate");
            return;
        }
    };
    if inode.dio_in_flight() == 2 {
        test_pass(name);
    } else {
        test_fail(name, "two requests are not two");
    }
    drop(second);
    let name = "the count leaves with the guard";
    if inode.dio_in_flight() == 1 {
        test_pass(name);
    } else {
        test_fail(name, "one guard dropped, the count is not one");
    }
    drop(first);
    let name = "the last guard takes the count to zero";
    if inode.dio_in_flight() == 0 {
        test_pass(name);
    } else {
        test_fail(name, "the count is not zero");
    }

    // A request counted before the gate is still counted under it.
    let name = "a request that comes after the gate is refused";
    let gate = dio::gate(&inode);
    if inode.dio_gated() && inode.dio_try_begin().is_none() {
        test_pass(name);
    } else {
        test_fail(name, "a request began under the gate");
    }
    let name = "the wait of the gate passes when nothing is in flight";
    gate.wait();
    if inode.dio_gated() {
        test_pass(name);
    } else {
        test_fail(name, "the gate left with the wait");
    }
    drop(gate);
    let name = "the gate leaves with its guard";
    match inode.dio_try_begin() {
        Some(_) if !inode.dio_gated() => test_pass(name),
        _ => test_fail(name, "a request is still refused"),
    }

    let name = "a request counted before the gate is counted under it";
    let counted = inode.dio_begin();
    let gate = dio::gate(&inode);
    if inode.dio_gated() && inode.dio_in_flight() == 1 {
        test_pass(name);
    } else {
        test_fail(name, "the count under the gate is not one");
    }
    drop(counted);
    let name = "the count leaves under the gate";
    if inode.dio_in_flight() == 0 {
        test_pass(name);
    } else {
        test_fail(name, "the count is not zero");
    }
    drop(gate);
    let name = "the word is as it began";
    if inode.dio_in_flight() == 0 && !inode.dio_gated() {
        test_pass(name);
    } else {
        test_fail(name, "a count or a gate is left");
    }
}
