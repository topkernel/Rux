//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The values /proc/[pid]/status reports for a task (tests/proc_status.rs).
//!
//! `task_state` and `task_seccomp` (fs/proc/array.c of the reference)
//! print the umask of the task's file system table, the pid of its
//! tracer, its supplementary groups and its seccomp mode. The file here
//! printed a fixed umask, an empty Groups line, and a zero for the
//! tracer and for the seccomp mode, for every task. The Groups line cost
//! one wrong reading of the OH image on 2026-12-09: the supplementary
//! groups of a service were taken for lost while getgroups(2) in the
//! guest reported them.
//!
//! The reference ends the Groups row with one space, after the last
//! group or alone when the task has none.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use super::{test_fail, test_group_start, test_pass};

const NAME: &str = "proc: the status file reports the values of the task";

/// The value of one row of the status of the calling task, after
/// `Key:\t`; the trailing space of the Groups row is part of the value.
fn status_value(key: &str) -> String {
    let pid = crate::process::current_pid() as u64;
    let text = String::from_utf8(crate::fs::procfs::pid::generate_status(pid))
        .unwrap_or_else(|_| panic!("the status file must be UTF-8"));
    let prefix = format!("{}:\t", key);
    text.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("no {} row in the status file", key))
        .into()
}

pub fn test_proc_status() {
    test_group_start(NAME);

    macro_rules! check {
        ($name:expr, $cond:expr, $($arg:tt)*) => {
            if $cond {
                test_pass($name);
            } else {
                test_fail($name, &format!($($arg)*));
            }
        };
    }

    if crate::sched::current().is_none() {
        test_fail(NAME, "no current task");
        return;
    }

    // ---- the umask ---------------------------------------------------------
    // The runner may be a kernel thread without a file system table: one
    // is installed for the test, and the old table is put back at the end.
    let old_fs = crate::sched::current().and_then(|t| t.fs_arc());
    let fs = old_fs
        .clone()
        .unwrap_or_else(|| alloc::sync::Arc::new(crate::fs::FsStruct::new()));
    if let Some(t) = crate::sched::current() {
        t.set_fs(Some(fs.clone()));
    }
    let old_umask = fs.set_umask(0o027);
    let got = status_value("Umask");
    fs.set_umask(old_umask);
    check!("status: the umask of the task",
        got == "0027",
        "Umask row {:?}", got);

    // ---- the supplementary groups ------------------------------------------
    let saved_groups = crate::sched::current().map(|t| t.cred().groups.clone()).unwrap_or_default();
    crate::sched::current().map(|t| t.cred_mut().groups = vec![1007, 3009]);
    let two = status_value("Groups");
    crate::sched::current().map(|t| t.cred_mut().groups = Vec::new());
    let none = status_value("Groups");
    crate::sched::current().map(|t| t.cred_mut().groups = saved_groups);
    check!("status: the supplementary groups of a task with two",
        two == "1007 3009 ",
        "Groups row {:?}", two);
    check!("status: the supplementary groups of a task with none",
        none == " ",
        "Groups row {:?}", none);

    // ---- the tracer --------------------------------------------------------
    let saved_tracer = crate::sched::current().map(|t| t.tracer_pid()).unwrap_or(0);
    crate::sched::current().map(|t| t.set_tracer_pid(4242));
    let got = status_value("TracerPid");
    crate::sched::current().map(|t| t.set_tracer_pid(saved_tracer));
    check!("status: the tracer of a traced task",
        got == "4242",
        "TracerPid row {:?}", got);

    // ---- the seccomp mode --------------------------------------------------
    let saved_mode = crate::sched::current().map(|t| t.seccomp_mode()).unwrap_or(0);
    crate::sched::current().map(|t| t.set_seccomp_mode(2));
    let got = status_value("Seccomp");
    crate::sched::current().map(|t| t.set_seccomp_mode(saved_mode));
    check!("status: the seccomp mode of a filtered task",
        got == "2",
        "Seccomp row {:?}", got);

    // ---- the rows the reference prints and the file lacked ------------------
    // The ambient set, NoNewPrivs, and the numbers in the pid namespace.
    use crate::security::capability::{Cap, CAP_KILL, CAP_SYS_PTRACE};
    let saved_ambient = crate::sched::current().map(|t| t.cred().cap_ambient).unwrap_or(Cap::EMPTY);
    let mut ambient = Cap::EMPTY;
    ambient.set(CAP_KILL);
    ambient.set(CAP_SYS_PTRACE);
    crate::sched::current().map(|t| t.cred_mut().cap_ambient = ambient);
    let got = status_value("CapAmb");
    crate::sched::current().map(|t| t.cred_mut().cap_ambient = saved_ambient);
    check!("status: the ambient set of the task",
        got == alloc::format!("{:016x}", (1u64 << CAP_KILL) | (1u64 << CAP_SYS_PTRACE)),
        "CapAmb row {:?}", got);

    crate::sched::current().map(|t| t.set_no_new_privs(true));
    let on = status_value("NoNewPrivs");
    crate::sched::current().map(|t| t.set_no_new_privs(false));
    let off = status_value("NoNewPrivs");
    check!("status: no_new_privs of the task, set and clear",
        on == "1" && off == "0",
        "NoNewPrivs rows {:?} and {:?}", on, off);
    let got = status_value("Seccomp_filters");
    check!("status: a task without a seccomp filter has none",
        got == "0",
        "Seccomp_filters row {:?}", got);

    let pid = crate::process::current_pid();
    let (pgid, sid) = crate::sched::current().map(|t| (t.pgid(), t.sid())).unwrap_or((0, 0));
    let tgids = status_value("NStgid");
    let pids = status_value("NSpid");
    let pgids = status_value("NSpgid");
    let sids = status_value("NSsid");
    // The key, the tab of the renderer, then one number per pid
    // namespace (`NStgid:\t691`).
    check!("status: the numbers of a task of the initial pid namespace",
        tgids == alloc::format!("{}", pid)
            && pids == alloc::format!("{}", pid)
            && pgids == alloc::format!("{}", pgid)
            && sids == alloc::format!("{}", sid),
        "NStgid {:?}, NSpid {:?}, NSpgid {:?}, NSsid {:?}; pid {}, pgid {}, sid {}",
        tgids, pids, pgids, sids, pid, pgid, sid);

    let (core, thp) = (status_value("CoreDumping"), status_value("THP_enabled"));
    check!("status: a task is not in a core dump and has no transparent huge pages",
        core == "0" && thp == "0",
        "CoreDumping {:?}, THP_enabled {:?}", core, thp);

    // The affinity of the task, in the two forms of the reference.
    let allowed = crate::sched::current().map(|t| t.cpus_allowed() as u64).unwrap_or(0);
    let (bitmap, list) = crate::fs::procfs::procfile::cpumask_forms(
        allowed,
        crate::config::MAX_CPUS,
    );
    let got_bitmap = status_value("Cpus_allowed");
    let got_list = status_value("Cpus_allowed_list");
    check!("status: the cpus the task may run on",
        got_bitmap == bitmap && got_list == list && got_bitmap.len() == 8 && !got_list.is_empty(),
        "Cpus_allowed {:?} (expected {:?}), Cpus_allowed_list {:?} (expected {:?})",
        got_bitmap, bitmap, got_list, list);
    check!("status: the two forms of a cpu mask",
        crate::fs::procfs::procfile::cpumask_forms(0b1011, 8) == ("0000000b".into(), "0-1,3".into())
            && crate::fs::procfs::procfile::cpumask_forms(0xff, 8) == ("000000ff".into(), "0-7".into())
            && crate::fs::procfs::procfile::cpumask_forms(0, 8) == ("00000000".into(), "".into())
            && crate::fs::procfs::procfile::cpumask_forms((1 << 35) | 0b11, 64)
                == ("00000008,00000003".into(), "0-1,35".into()),
        "the forms of a cpu mask drifted");

    // ---- the old table is back ---------------------------------------------
    if let Some(t) = crate::sched::current() {
        t.set_fs(old_fs.clone());
    }
    let restored = crate::sched::current().and_then(|t| t.fs_arc());
    check!("status: the file system table of the task is the old one again",
        match (&restored, &old_fs) {
            (Some(a), Some(b)) => alloc::sync::Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        },
        "the table was not put back");
}
