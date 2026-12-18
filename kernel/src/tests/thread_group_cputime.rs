//! The CPU time a thread group reports (`Task::thread_group_ticks`).
//!
//! RUSAGE_SELF, times() and the `/proc/<pid>/stat` entry of the group's
//! leader carry the time of the whole thread group, as the reference's
//! `thread_group_cputime_adjusted` sums it: every member still on the
//! ring and what the members that left deposited with the leader.
//! RUSAGE_SELF read the calling task alone, so a thread burning user
//! time raised no figure the other threads read (the LTP campaign's
//! probe `rusage_group`, 2026-12-19). The ring here is the real one:
//! the members join it through `thread_group_join`, with the counters
//! a timer interrupt charges.

use alloc::boxed::Box;
use core::sync::atomic::Ordering::Relaxed;

use super::{test_fail, test_group_start, test_pass};
use crate::process::task::{SchedPolicy, Task};

const GROUP: &str = "the CPU time a thread group reports";

fn task(pid: u32) -> Box<Task> {
    let mut t = Task::new_boxed(pid, SchedPolicy::Normal);
    t.children.init();
    t.sibling.init();
    t
}

/// Puts `utime` and `stime` on the task's own counters.
fn charged(t: &mut Task, utime: u64, stime: u64) {
    t.utime_ticks.store(utime, Relaxed);
    t.stime_ticks.store(stime, Relaxed);
}

pub fn test_thread_group_cputime() {
    test_group_start(GROUP);

    // A new task is a group of one and starts without time.
    let alone = task(26001);
    if alone.is_thread_group_leader() && alone.thread_group_ticks() == (0, 0) {
        test_pass("a new task reports no time");
    } else {
        test_fail(GROUP, "a new task is not a group of one that starts without time");
    }

    // A group of three: the leader, then two members on its ring.
    let mut leader = task(26002);
    let mut first = task(26003);
    let mut second = task(26004);
    let first_ptr = &mut *first as *mut Task;
    let second_ptr = &mut *second as *mut Task;
    leader.thread_group_join(first_ptr);
    leader.thread_group_join(second_ptr);
    charged(&mut leader, 10, 1);
    charged(&mut first, 20, 2);
    charged(&mut second, 40, 4);

    if leader.nr_threads() == 3 {
        test_pass("the ring holds the leader and both members");
    } else {
        test_fail(GROUP, "the members did not join the ring");
    }

    // The group's time from every thread of it: 10 + 20 + 40, 1 + 2 + 4.
    let want = (70, 7);
    if leader.thread_group_ticks() == want
        && first.thread_group_ticks() == want
        && second.thread_group_ticks() == want
    {
        test_pass("every thread of the group reads the group's time");
    } else {
        test_fail(GROUP, "a thread read a time other than the group's");
    }

    // A member's own counters stay its own (RUSAGE_THREAD) and only the
    // leader's `/proc` entry is the group's.
    let own = (first.utime_ticks.load(Relaxed), first.stime_ticks.load(Relaxed));
    if own == (20, 2) && !first.is_thread_group_leader() && leader.is_thread_group_leader() {
        test_pass("a member keeps its own time and is not the group's entry");
    } else {
        test_fail(GROUP, "a member's own time or its place in the group changed");
    }

    // The time charged to the leader alone counts once: it is on the ring
    // as the walk's first member, not beside it.
    charged(&mut leader, 0, 0);
    if leader.thread_group_ticks() == (60, 6) {
        test_pass("the leader's own time is counted once");
    } else {
        test_fail(GROUP, "the leader's own time is counted differently");
    }
}
