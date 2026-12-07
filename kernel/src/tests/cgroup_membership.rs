//! cgroup v2 membership: attach / migrate / fork-inherit / exit-leave.
//!
//! Regression for the `sched::cgroup::task_cgroup` pointer screen: it
//! compared the VIRTUAL cgroup node pointer against the PHYSICAL heap
//! window and answered None for every task on every architecture, so
//! nothing ever left a cgroup (cgroup.procs kept dead pids, systemd's
//! KillMode=control-group services waited out their stop timeout on every
//! exit), no child inherited one, and the cpu/pids/memory controllers saw
//! no task at all. The hooks are driven on a synthetic task here; it is
//! entered in the pid hash for the duration because the migration hook
//! resolves its argument by pid.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use crate::process::Task;
use crate::process::pid_hash::{pid_hash_insert, pid_hash_remove};
use crate::process::task::SchedPolicy;
use crate::sched::cgroup::{self, cgroup_root, task_cgroup};
use super::{test_pass, test_fail, test_skip, test_group_start};

/// Synthetic pids far outside any allocated range.
const T_PID: u32 = 0x7E00_0001;
const T_CHILD_PID: u32 = 0x7E00_0002;

/// Is `pid` a member of `node`, and does the task resolve to `node`?
fn member(node: &alloc::sync::Arc<cgroup::CgroupNode>, pid: u32, task: *mut Task) -> bool {
    let listed = node.tasks.lock_irqsave().contains(&pid);
    let resolves = task_cgroup(task)
        .map(|n| core::ptr::eq(n, alloc::sync::Arc::as_ptr(node)))
        .unwrap_or(false);
    listed && resolves
}

pub fn test_cgroup_membership() {
    test_group_start("cgroup membership");

    let root = match cgroup_root() {
        Some(r) => r,
        None => {
            test_skip("cgroup membership", "cgroup root not initialized");
            return;
        }
    };
    let a = match cgroup::cgroup_create(&root, "ktest-a") {
        Ok(n) => n,
        Err(e) => {
            test_skip("cgroup membership", &alloc::format!("ktest-a create failed: {}", e));
            return;
        }
    };
    let b = match cgroup::cgroup_create(&root, "ktest-b") {
        Ok(n) => n,
        Err(e) => {
            let _ = cgroup::cgroup_rmdir(&root, "ktest-a");
            test_skip("cgroup membership", &alloc::format!("ktest-b create failed: {}", e));
            return;
        }
    };

    let mut task_box = Task::new_boxed(T_PID, SchedPolicy::Normal);
    let task: *mut Task = &mut *task_box;
    pid_hash_insert(task);

    // 1. echo <pid> > cgroup.procs: the pid is listed and the task
    //    resolves to that node.
    match cgroup::cgroup_attach_pid(&a, T_PID) {
        Ok(()) => {}
        Err(e) => {
            pid_hash_remove(T_PID);
            let _ = cgroup::cgroup_rmdir(&root, "ktest-a");
            let _ = cgroup::cgroup_rmdir(&root, "ktest-b");
            test_fail("cgroup attach", &alloc::format!("cgroup_attach_pid failed: {}", e));
            return;
        }
    }
    if member(&a, T_PID, task) {
        test_pass("cgroup attach lists the pid and the task resolves to the node");
    } else {
        test_fail("cgroup attach", "pid not listed or task does not resolve to the node");
    }

    // 2. A second write moves the task: it leaves the previous cgroup.
    let moved = cgroup::cgroup_attach_pid(&b, T_PID).is_ok();
    let left_a = !a.tasks.lock_irqsave().contains(&T_PID);
    if moved && left_a && member(&b, T_PID, task) {
        test_pass("cgroup migration removes the pid from the previous cgroup");
    } else {
        test_fail("cgroup migration", "old cgroup still lists the pid or new one does not");
    }

    // 3. fork: the child is born in the parent's cgroup.
    let mut child_box = Task::new_boxed(T_CHILD_PID, SchedPolicy::Normal);
    let child: *mut Task = &mut *child_box;
    let forked = cgroup::cgroup_on_fork(task, child).is_ok();
    if forked && member(&b, T_CHILD_PID, child) {
        test_pass("fork inherits the parent's cgroup");
    } else {
        test_fail("fork inheritance", "child not a member of the parent's cgroup");
    }

    // 4. exit: the child leaves; the parent stays.
    cgroup::cgroup_exit(child);
    let child_gone = !b.tasks.lock_irqsave().contains(&T_CHILD_PID);
    let parent_stays = b.tasks.lock_irqsave().contains(&T_PID);
    if child_gone && parent_stays {
        test_pass("exit removes the pid from the cgroup");
    } else {
        test_fail("exit leaves the cgroup", "exited pid still listed or the parent gone");
    }

    // Cleanup: detach the synthetic task, take it out of the pid hash,
    // drop the two cgroups.
    cgroup::cgroup_exit(task);
    pid_hash_remove(T_PID);
    drop(child_box);
    drop(task_box);
    let _ = cgroup::cgroup_rmdir(&root, "ktest-a");
    let _ = cgroup::cgroup_rmdir(&root, "ktest-b");
}
