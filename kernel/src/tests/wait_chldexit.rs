//! The child-exit wait queue of a thread group.
//!
//! The reference hangs wait4/waitid off `signal->wait_chldexit`, one wait
//! queue for the whole group: every thread parked in a wait is on it, and
//! the exit paths wake it without walking the thread ring. A queue per
//! task made the exit paths walk the ring under the process tree lock
//! instead, and the deferred exit notification does that from the
//! softirq: against a task interrupted while holding the lock, the CPU
//! waited for its own lock (the login wedge of 2026-12-10).

use alloc::boxed::Box;
use alloc::sync::Arc;
use super::{test_fail, test_group_start, test_pass};
use crate::process::task::{SchedPolicy, Task, TaskState};
use crate::signal::SignalStruct;

fn task(pid: u32, signal: Option<Arc<SignalStruct>>) -> Box<Task> {
    let mut t = Task::new_boxed(pid, SchedPolicy::Normal);
    t.children.init();
    t.sibling.init();
    t.signal = signal;
    t
}

pub fn test_wait_chldexit() {
    test_group_start("the child-exit wait queue of a thread group");

    // Threads share the signal structure (CLONE_SIGHAND).
    let group = Arc::new(SignalStruct::new());
    let mut leader = task(24001, Some(group.clone()));
    let mut member = task(24002, Some(group.clone()));

    match (leader.chldexit_queue(), member.chldexit_queue()) {
        (Some(a), Some(b)) if core::ptr::eq(a, b) => {
            test_pass("the threads of a group wait on one queue")
        }
        _ => test_fail(
            "the threads of a group wait on one queue",
            "the leader and the member have different queues",
        ),
    }

    // A task without a signal structure has nowhere to wait.
    let bare = task(24003, None);
    if bare.chldexit_queue().is_none() {
        test_pass("a task without a signal structure has no queue");
    } else {
        test_fail(
            "a task without a signal structure has no queue",
            "a queue was found",
        );
    }

    // A fork copies the signal structure; the copy has its own queue.
    let forked = Arc::new((*group).clone());
    let mut child = task(24004, Some(forked));
    match (leader.chldexit_queue(), child.chldexit_queue()) {
        (Some(a), Some(b)) if !core::ptr::eq(a, b) && b.waiter_count_hint() == 0 => {
            test_pass("a copy of the signal structure starts with an empty queue of its own")
        }
        _ => test_fail(
            "a copy of the signal structure starts with an empty queue of its own",
            "the copy shares the queue or is not empty",
        ),
    }

    // A thread that parks is on the queue every member of the group sees.
    let mut waiter = task(24005, Some(group.clone()));
    let waiter_ptr = &mut *waiter as *mut Task;
    if let Some(q) = leader.chldexit_queue() {
        q.prepare_to_wait(waiter_ptr, false, true);
    }
    let parked = leader.chldexit_queue().map(|q| q.waiter_count_hint()) == Some(1)
        && member.chldexit_queue().map(|q| q.waiter_count_hint()) == Some(1)
        && child.chldexit_queue().map(|q| q.waiter_count_hint()) == Some(0)
        && waiter.state().bits() == TaskState::INTERRUPTIBLE;
    if parked {
        test_pass("a thread parked through the leader is seen from a member, not from the fork");
    } else {
        test_fail(
            "a thread parked through the leader is seen from a member, not from the fork",
            "the waiter counts or the waiter state are wrong",
        );
    }

    // It leaves through any member.
    if let Some(q) = member.chldexit_queue() {
        q.finish_wait(waiter_ptr);
    }
    let gone = leader.chldexit_queue().map(|q| q.waiter_count_hint()) == Some(0)
        && waiter.state().bits() == TaskState::RUNNING;
    if gone {
        test_pass("the thread leaves the queue through a member");
    } else {
        test_fail(
            "the thread leaves the queue through a member",
            "the waiter is still counted or not running",
        );
    }
}
