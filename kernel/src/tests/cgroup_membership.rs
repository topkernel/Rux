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

/// `echo <pid> > cgroup.procs`: the pid is resolved exactly as the write
/// path resolves it.
fn attach_by_pid(node: &alloc::sync::Arc<cgroup::CgroupNode>, pid: u32) -> Result<(), i32> {
    cgroup::cgroup_migrate_target(pid).map(|task| cgroup::cgroup_attach_task(node, task))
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
    match attach_by_pid(&a, T_PID) {
        Ok(()) => {}
        Err(e) => {
            pid_hash_remove(T_PID);
            let _ = cgroup::cgroup_rmdir(&root, "ktest-a");
            let _ = cgroup::cgroup_rmdir(&root, "ktest-b");
            test_fail("cgroup attach", &alloc::format!("cgroup_attach_task failed: {}", e));
            return;
        }
    }
    if member(&a, T_PID, task) {
        test_pass("cgroup attach lists the pid and the task resolves to the node");
    } else {
        test_fail("cgroup attach", "pid not listed or task does not resolve to the node");
    }

    // 2. A second write moves the task: it leaves the previous cgroup.
    let moved = attach_by_pid(&b, T_PID).is_ok();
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

    // 5. The pid a cgroup.procs write names (cgroup_procs_write_start):
    //    "0" is the calling task — its thread-group leader — resolved
    //    BEFORE the pid hash lookup. The hash holds the per-CPU idle tasks
    //    under pid 0, so a literal 0 that reaches the lookup returns an
    //    idle task, whose membership made the destination cgroup
    //    permanent EBUSY for rmdir. This suite runs in the boot context, a
    //    task without a thread group: there the answer must be ESRCH (old
    //    code: an idle task). An unknown pid is ESRCH as well.
    let esrch = -crate::errno::constants::ESRCH;
    let zero_ok = match crate::sched::current() {
        Some(caller) if caller.tgid() != 0 => {
            let caller = caller as *const Task;
            match cgroup::cgroup_migrate_target(0) {
                Ok(t) => core::ptr::eq(t as *const Task, caller),
                Err(_) => false,
            }
        }
        _ => cgroup::cgroup_migrate_target(0).err() == Some(esrch),
    };
    let unknown_is_esrch = cgroup::cgroup_migrate_target(T_PID + 5).err() == Some(esrch);
    if zero_ok && unknown_is_esrch {
        test_pass("a cgroup.procs write of 0 names the calling task, an unknown pid is ESRCH");
    } else {
        test_fail("cgroup.procs pid resolution", "0 did not name the calling task or an unknown pid was not ESRCH");
    }

    // 6. cgroup.kill accepts only "1" (cgroup_kill_write): any other
    //    integer is ERANGE, a non-integer EINVAL. The members have left
    //    by now, so the accepted write has nothing to signal.
    let kill_io = |input: &str| crate::fs::cgroup::apply_kill(&a, input);
    let kill_mapped = kill_io("abc") == -crate::errno::constants::EINVAL
        && kill_io("0") == -crate::errno::constants::ERANGE
        && kill_io("2") == -crate::errno::constants::ERANGE
        && kill_io("1") == 0;
    if kill_mapped {
        test_pass("cgroup.kill takes 1 and refuses other values with ERANGE/EINVAL");
    } else {
        test_fail("cgroup.kill", "unexpected errno for a refused value or for 1");
    }

    // 7. kstrtoint(text, 0): base autodetect, the newline tail, and the
    //    EINVAL / ERANGE split.
    let einval = -crate::errno::constants::EINVAL;
    let erange = -crate::errno::constants::ERANGE;
    let parsed = [
        ("0", Ok(0)),
        ("313", Ok(313)),
        ("+5", Ok(5)),
        ("-5", Ok(-5)),
        ("0x10", Ok(16)),
        ("010", Ok(8)),
        ("1\n", Ok(1)),
        ("", Err(einval)),
        ("0x", Err(einval)),
        ("08", Err(einval)),
        ("5x", Err(einval)),
        ("5 5", Err(einval)),
        ("1\n\n", Err(einval)),
        ("2147483648", Err(erange)),
        ("-2147483649", Err(erange)),
        ("99999999999999999999999", Err(erange)),
    ];
    let parsed_ok = parsed
        .iter()
        .all(|(text, want)| crate::fs::cgroup::kstrtoint(text) == *want);
    if parsed_ok {
        test_pass("cgroup control-file number parsing matches kstrtoint(text, 0)");
    } else {
        test_fail("kstrtoint", "a case of the base-autodetect/errno table failed");
    }

    // Cleanup: detach the synthetic task, take it out of the pid hash,
    // drop the two cgroups. Both held members during the test; once the
    // last one has left each must be removable.
    cgroup::cgroup_exit(task);
    pid_hash_remove(T_PID);
    drop(child_box);
    drop(task_box);
    let removable =
        cgroup::cgroup_rmdir(&root, "ktest-a").is_ok() && cgroup::cgroup_rmdir(&root, "ktest-b").is_ok();
    if removable {
        test_pass("a cgroup whose members have left is removable");
    } else {
        test_fail("cgroup rmdir", "a cgroup without members or children refused rmdir");
    }
}

/// cgroup.procs migration permission (cgroup_procs_write_permission): the
/// opener of the migration file must be allowed to write the cgroup.procs
/// of the common ancestor of the source and the destination, judged with
/// the OPENER's credentials.
pub fn test_cgroup_procs_write_permission() {
    use crate::fs::cgroup::{cgroup_procs_write_permission, CgroupFileKind};
    use crate::process::task::Cred;
    use crate::sched::cgroup::CgroupIattr;

    test_group_start("cgroup.procs write permission");

    let eacces = crate::errno::Errno::PermissionDenied.as_neg_i32();
    // root -> ktest-com -> {ktest-src, ktest-dst}, and root -> ktest-out
    let root = match cgroup_root() {
        Some(r) => r,
        None => {
            test_skip("cgroup.procs write permission", "cgroup root not initialized");
            return;
        }
    };
    let created = cgroup::cgroup_create(&root, "ktest-com")
        .and_then(|com| {
            cgroup::cgroup_create(&com, "ktest-src")?;
            cgroup::cgroup_create(&com, "ktest-dst")?;
            cgroup::cgroup_create(&root, "ktest-out")?;
            Ok(com)
        });
    let com = match created {
        Ok(com) => com,
        Err(e) => {
            test_skip("cgroup.procs write permission", &alloc::format!("cgroup create failed: {}", e));
            return;
        }
    };
    let lookup = |parent: &alloc::sync::Arc<cgroup::CgroupNode>, name: &str| {
        cgroup::cgroup_lookup_child(parent, name).unwrap()
    };
    let src = lookup(&com, "ktest-src");
    let dst = lookup(&com, "ktest-dst");
    let out = lookup(&root, "ktest-out");

    // The opener's credentials: root, and a plain user.
    let root_cred = Cred::new_init();
    let mut user_cred = Cred::new_init();
    user_cred.uid = 1000;
    user_cred.euid = 1000;
    user_cred.suid = 1000;
    user_cred.fsuid = 1000;
    user_cred.cap_effective = crate::security::capability::Cap::EMPTY;
    user_cred.cap_permitted = crate::security::capability::Cap::EMPTY;
    let user = &user_cred;
    let migrate = |s: Option<&cgroup::CgroupNode>, d: &cgroup::CgroupNode, opener: &Cred| {
        cgroup_procs_write_permission(s, d, opener)
    };
    let src_node = alloc::sync::Arc::as_ref(&src);
    let dst_node = alloc::sync::Arc::as_ref(&dst);
    let out_node = alloc::sync::Arc::as_ref(&out);

    // 1. The common ancestor's cgroup.procs is root's: root may migrate,
    //    a plain user may not — neither from a cgroup nor from outside
    //    the hierarchy.
    let root_migrates = migrate(Some(src_node), dst_node, &root_cred).is_ok()
        && migrate(None, dst_node, &root_cred).is_ok();
    let user_refused = migrate(Some(src_node), dst_node, user) == Err(eacces)
        && migrate(None, dst_node, user) == Err(eacces);
    if root_migrates && user_refused {
        test_pass("cgroup.procs migration needs write access to the common ancestor's file");
    } else {
        test_fail("cgroup.procs write permission", "root was refused or a plain user was allowed");
    }

    // 2. Delegation: cgroup.procs of the common ancestor made the user's
    //    (the stored chown the VFS inode is built from).
    {
        let mut slot = com.file_iattr.lock();
        if slot.is_none() {
            *slot = Some((0..16).map(|_| CgroupIattr::new()).collect());
        }
        if let Some(table) = slot.as_deref() {
            table[CgroupFileKind::CgroupProcs as usize]
                .uid
                .store(1000, core::sync::atomic::Ordering::Relaxed);
        }
    }
    let delegated = migrate(Some(src_node), dst_node, user).is_ok();
    // ...and it stops at the delegation boundary: a destination outside
    // the delegated subtree has the undelegated root as common ancestor.
    let bounded = migrate(Some(src_node), out_node, user) == Err(eacces)
        && migrate(None, dst_node, user) == Err(eacces);
    if delegated && bounded {
        test_pass("a delegated common ancestor admits its user, and only inside it");
    } else {
        test_fail("cgroup.procs delegation", "the delegated user was refused or crossed the boundary");
    }

    for (parent, name) in [(&com, "ktest-src"), (&com, "ktest-dst"), (&root, "ktest-out"), (&root, "ktest-com")] {
        let _ = cgroup::cgroup_rmdir(parent, name);
    }
}

/// Every control file keeps its chmod. The table that stores them is
/// indexed by the file's kind, and the last file's kind is the number of
/// files: with one slot per file that file had none, and the chmod init
/// makes of memory.pressure_level on the OH image was dropped.
pub fn test_cgroup_control_file_attrs() {
    test_group_start("cgroup control file attributes");

    let root = match cgroup_root() {
        Some(r) => r,
        None => {
            test_skip("cgroup control file attributes", "cgroup root not initialized");
            return;
        }
    };
    let mut total = 0usize;
    let mut kept = 0usize;
    let mut lost = "";
    for (name, kind) in crate::fs::cgroup::control_files() {
        total += 1;
        crate::fs::cgroup::set_control_file_mode(&root, kind, 0o600);
        if crate::fs::cgroup::control_file_mode(&root, kind) == 0o600 {
            kept += 1;
        } else {
            lost = name;
        }
        crate::fs::cgroup::set_control_file_mode(&root, kind, 0);
    }
    if kept == total {
        test_pass("cgroup attributes: every control file keeps its chmod");
    } else {
        test_fail(
            "cgroup attributes: every control file keeps its chmod",
            &alloc::format!("{} of {} kept, {} lost", kept, total, lost),
        );
    }
}
