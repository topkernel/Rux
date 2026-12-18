#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/[pid] - Process information directory
//!
//! Contains process-specific files like:
//! - /proc/[pid]/status - Process status
//! - /proc/[pid]/cmdline - Command line arguments
//! - /proc/[pid]/stat - Process statistics
//! - /proc/[pid]/fd/ - File descriptors

// (INV-PROC-PIN-1: the PinnedTask family — the task is pinned at
// construction (pid_hash_lookup_pinned/task_refcnt+), released only in
// Drop; every generate_* reader and the mm-read rows go through the
// pin/TaskBorrow borrow; the target mm rides the aspace Arc.)
use alloc::vec::Vec;
use alloc::string::String;
use alloc::format;
use alloc::sync::Arc;

/// Check if a directory name is a valid PID directory
///
/// PID directories are numeric strings like "1", "123", etc.
pub fn is_pid_dir(name: &[u8]) -> bool {
    if name.is_empty() {
        return false;
    }
    name.iter().all(|&c| c >= b'0' && c <= b'9')
}

/// Check if a PID value corresponds to a valid (existing) process
pub fn is_valid_pid(pid: u64) -> bool {
    if pid == 0 {
        return false;
    }
    use crate::process::{current_pid, find_task_by_pid};
    current_pid() as u64 == pid || find_task_by_pid(pid as u32).is_some()
}

/// True when `pid` is a thread-group leader (tid == tgid).
///
/// The top level of /proc names leaders only: the reference's
/// proc_pid_readdir walks next_tgid and proc_pid_lookup resolves
/// PIDTYPE_TGID, so /proc/<tid> of a non-leader thread is ENOENT and
/// never appears in a readdir. Threads are reached through
/// /proc/[pid]/task/<tid>. Listing threads here made every task-table
/// walk in userspace count them as processes (`ps aux` printed one row
/// per thread, `ls /proc` and pgrep returned thread ids).
pub fn is_thread_group_leader(pid: u32) -> bool {
    use crate::process::find_task_by_pid;
    match find_task_by_pid(pid) {
        Some(t) => t.pid() == t.tgid(),
        None => false,
    }
}

/// Parse PID from directory name.
/// Rejects leading zeros (except "0" itself) and checks for overflow.
pub fn parse_pid(name: &[u8]) -> Option<u64> {
    if !is_pid_dir(name) {
        return None;
    }
    // Reject leading zeros (e.g., "01", "00")
    if name.len() > 1 && name[0] == b'0' {
        return None;
    }

    let mut pid: u64 = 0;
    for &c in name {
        let digit = (c - b'0') as u64;
        // Check overflow: pid * 10 + digit must not overflow
        pid = pid.checked_mul(10)?.checked_add(digit)?;
    }
    Some(pid)
}

/// Return the single-character task state code used in /proc/[pid]/stat.
///
/// Mirrors the kernel's `task_state_array[]` ordering:
/// R=running, S=sleeping, D=disk sleep, T=stopped, Z=zombie, X=dead.
fn task_state_char(task: &crate::process::Task) -> u8 {
    use crate::process::task::TaskState;
    let st = task.state();
    if st.is_running() { b'R' }
    else if st.contains(TaskState::INTERRUPTIBLE) { b'S' }
    else if st.contains(TaskState::UNINTERRUPTIBLE) { b'D' }
    else if st.contains(TaskState::STOPPED) { b'T' }
    else if st.contains(TaskState::ZOMBIE) { b'Z' }
    else if st.contains(TaskState::DEAD) { b'X' }
    else { b'S' }
}

/// Return the human-readable task state string used in /proc/[pid]/status.
fn task_state_str(task: &crate::process::Task) -> &'static str {
    use crate::process::task::TaskState;
    let st = task.state();
    if st.is_running() { "running" }
    else if st.contains(TaskState::INTERRUPTIBLE) { "sleeping" }
    else if st.contains(TaskState::UNINTERRUPTIBLE) { "disk sleep" }
    else if st.contains(TaskState::STOPPED) { "stopped" }
    else if st.contains(TaskState::ZOMBIE) { "zombie" }
    else if st.contains(TaskState::DEAD) { "dead" }
    else { "sleeping" }
}

/// The task's comm: Linux reads task->comm — set at exec (binary
/// basename), copied at fork, overwritten by prctl(PR_SET_NAME). Thread
/// names (OH's OS_IPC_* workers) live in the same field; deriving comm
/// from the exe path hid every thread's name. Falls back to the exe
/// basename / kthread name when Task.comm is empty (early tasks).
/// Truncated to 15 characters (Linux TASK_COMM_LEN - 1). Used for
/// /proc/[pid]/comm, the "Name:" line of /proc/[pid]/status and field 2
/// of /proc/[pid]/stat — systemd's PID 1 check compares /proc/1/comm
/// against "systemd". Kernel threads (no exe) report their kthread name
/// like Linux.
fn task_comm(task: &crate::process::Task) -> alloc::borrow::Cow<'_, str> {
    let comm = task.comm();
    let nul = comm.iter().position(|&b| b == 0).unwrap_or(comm.len());
    if nul > 0 {
        // Truncate to 15 bytes (TASK_COMM_LEN - 1) without splitting a
        // multi-byte UTF-8 sequence: shrink until the prefix is valid.
        let mut len = nul.min(15);
        while len > 0 {
            if let Ok(s) = core::str::from_utf8(&comm[..len]) {
                return alloc::borrow::Cow::Borrowed(s);
            }
            len -= 1;
        }
    }
    let path = task.get_exe_path();
    if path.is_empty() {
        if let Some(name) = crate::process::kthread::kthread_name(task.pid()) {
            let mut len = name.len().min(15);
            while len > 0 && !name.is_char_boundary(len) {
                len -= 1;
            }
            return alloc::borrow::Cow::Borrowed(&name[..len]);
        }
    }
    // Basename: everything after the last '/'.
    let base = match path.iter().rposition(|&b| b == b'/') {
        Some(i) => &path[i + 1..],
        None => path,
    };
    let s = core::str::from_utf8(base).unwrap_or("unknown");
    let mut len = s.len().min(15);
    // Do not split a multi-byte UTF-8 character.
    while len > 0 && !s.is_char_boundary(len) {
        len -= 1;
    }
    alloc::borrow::Cow::Borrowed(&s[..len])
}


/// Pinned foreign-task guard for procfs generators: the /proc walkers hold
/// raw &Task/&MmStruct borrows across multi-line (sometimes multi-second)
/// reads; a concurrent exit frees that memory under the walker (the
/// exitwalk #GP family). The guard pins the task slot (reaper cannot free
/// while pinned) and releases on scope end — including every early return.
struct PinnedTask {
    ptr: *mut crate::process::task::Task,
}
impl PinnedTask {
    fn lookup(pid: u32) -> Option<PinnedTask> {
        let p = crate::process::pid_hash::pid_hash_lookup_pinned(pid);
        if p.is_null() { None } else { Some(PinnedTask { ptr: p }) }
    }
    fn get(&mut self) -> &'static mut crate::process::task::Task {
        // pinned at construction; released only in Drop. The
        // 'static lifetime mirrors find_task_by_pid's contract — the pin
        // extends the slot's validity for the whole borrow.
        crate::process::edges::borrow_task_mut(self.ptr)
    }
}
impl core::ops::Drop for PinnedTask {
    fn drop(&mut self) {
        crate::process::task::Task::task_put(self.ptr);
    }
}

/// The owner of a task's directory and files in /proc/[pid] (the
/// reference's proc_pid_make_inode): the task's effective uid and gid
/// while the task is dumpable, root otherwise.
pub fn owner_of(pid: u64) -> (u32, u32) {
    let task = if crate::process::current_pid() as u64 == pid {
        crate::process::current_task()
    } else {
        crate::process::find_task_by_pid(pid as u32)
    };
    match task {
        Some(t) if t.dumpable != 0 => (t.cred().euid, t.cred().egid),
        _ => (0, 0),
    }
}

/// The user namespace of a task, by pid (None when there is no such task).
pub fn user_ns_of(pid: u64) -> Option<alloc::sync::Arc<crate::process::ns::UserNamespace>> {
    let task = if crate::process::current_pid() as u64 == pid {
        crate::process::current_task()
    } else {
        crate::process::find_task_by_pid(pid as u32)
    };
    task.map(|t| crate::process::ns::task_user_ns(t))
}

/// /proc/[pid]/uid_map for a reader in the calling task's user namespace
/// (process/idmap.rs: uid_m_show).
pub fn generate_uid_map(pid: u64) -> Vec<u8> {
    let viewer = crate::process::ns::current_user_ns();
    user_ns_of(pid)
        .map(|ns| {
            crate::process::idmap::show_map(&ns, crate::process::idmap::IdKind::Uid, &viewer)
                .into_bytes()
        })
        .unwrap_or_default()
}

/// /proc/[pid]/gid_map (gid_m_show).
pub fn generate_gid_map(pid: u64) -> Vec<u8> {
    let viewer = crate::process::ns::current_user_ns();
    user_ns_of(pid)
        .map(|ns| {
            crate::process::idmap::show_map(&ns, crate::process::idmap::IdKind::Gid, &viewer)
                .into_bytes()
        })
        .unwrap_or_default()
}

/// /proc/[pid]/setgroups: "allow" or "deny" (proc_setgroups_show).
pub fn generate_setgroups(pid: u64) -> Vec<u8> {
    user_ns_of(pid)
        .map(|ns| crate::process::idmap::show_setgroups(&ns).as_bytes().to_vec())
        .unwrap_or_default()
}

/// Generate /proc/[pid]/comm content (U2): "<comm>\n".
pub fn generate_comm(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    match task {
        Some(t) => {
            let mut out: Vec<u8> = task_comm(&t).as_bytes().to_vec();
            out.push(b'\n');
            out
        }
        None => b"\n".to_vec(),
    }
}

/// Generate /proc/[pid]/cgroup content: one unified-hierarchy line,
/// `0::<path>`, where `<path>` is the cgroup the task is really in.
///
/// The path is the task's membership in sched::cgroup — the node a
/// `echo <pid> > cgroup.procs` write attached it to, inherited by fork
/// ("/" for an unattached task: kernel threads and the usermode helpers
/// they spawn, which the reference keeps in the root cgroup as well).
///
/// It used to be assembled from the task's uid instead
/// (`/user.slice/user-<uid>.slice/user@<uid>.service` for every task,
/// gdm bring-up r74/r17b). That stood in for a working hierarchy in two
/// places but named no real cgroup, and logind resolves a session from
/// the caller's cgroup path (manager_get_session_by_pid ->
/// cg_pid_get_session): every "PID does not belong to any known
/// session" answer, the X server's failed logind integration, and every
/// session-scope walk that found no members came from it. Both original
/// reasons hold with the real path:
///
/// 1. sd-bus owner-uid augmentation (bus-creds.c, cg_path_get_owner_uid
///    wants a `user-<uid>.slice` component): a session's processes are
///    in `/user.slice/user-<uid>.slice/session-<id>.scope`, which parses;
///    a system service has no owner uid on the reference either.
/// 2. udevd's idle worker cleanup (cg_kill on its own cgroup): udevd is
///    in `/system.slice/systemd-udevd.service`, its workers in the `udev`
///    child — the sweep reaches only those.
///
/// PID 1 reports `/init.scope` once the init system has moved itself
/// there (it starts in the root cgroup, like every boot task):
/// cg_get_root_path() strips that suffix so every other task's path
/// shifts against "/" (the strip keeps the arithmetic correct with
/// runit as PID 1 too).
pub fn generate_cgroup(pid: u64) -> Vec<u8> {
    // The cgroup2 mount flag is only set after systemd mounts it, but
    // systemd reads /proc/self/cgroup BEFORE its own mount (to determine
    // the unified mode). The cgroup hierarchy is initialized at boot
    // (init_cgroupfs runs from the boot path), so the content is valid
    // from the start — don't gate on the mount flag (noble-desktop
    // "Cannot determine cgroup" freeze, 2026-11-13).
    let mut pinned;
    let task = if crate::process::current_pid() as u64 == pid {
        crate::process::current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(g) => g,
            // No such task: the reference has no /proc/[pid] directory at
            // all. An empty line keeps the file readable for a racing reader.
            None => return Vec::new(),
        };
        Some(pinned.get())
    };
    let path = match task {
        Some(t) => crate::sched::cgroup::task_cgroup_path(t as *mut _ as *const _),
        None => alloc::string::String::from("/"),
    };
    alloc::format!("0::{path}\n").into_bytes()
}

/// Generate /proc/[pid]/status content
pub fn generate_status(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let mut content = String::new();

    // Try to get task info
    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    let task = match task {
        Some(t) => t,
        None => {
            content.push_str(&super::procfile::render_kvtab(&[
                ("Pid", &pid),
                ("State", &"X (dead)"),
            ]));
            return content.into_bytes();
        }
    };

    let name_str = task_comm(&task);
    let state_str = task_state_str(task);
    let state_char = task_state_char(task) as char;
    let ppid = task.ppid();
    let tgid = task.tgid();
    let cred = task.cred();

    // Real VM counters (pages → kB). VmLck sums whole VMAs carrying
    // VM_LOCKED — our mlock pins at VMA granularity, so the locked size
    // is the locked VMA span (LTP mmap14 mlocks a 1MB mapping and reads
    // VmLck back). The old hardcoded zeros made every Vm* report 0 kB.
    // VmPin is the count of the pages the task pinned (task_mem in
    // fs/proc/task_mmu.c of the reference).
    let (vm_size_kb, vm_rss_kb, vm_lck_kb, vm_pin_kb) = {
        let page_kb = (crate::mm::page::PAGE_SIZE / 1024) as u64;
        let aspace = task.address_space_arc();
        let (total, rss, pinned) = match &aspace {
            Some(a) => (a.total_vm(), a.rss(), a.pinned_vm()),
            None => (0, 0, 0),
        };
        let lck_pages: u64 = match &aspace {
            Some(a) => a
                .vma_read()
                .iter()
                .filter(|v| v.flags().contains(crate::mm::vma::VmaFlags::LOCKED))
                .map(|v| (v.end().as_usize() - v.start().as_usize()) as u64)
                .sum::<u64>()
                / crate::mm::page::PAGE_SIZE as u64,
            None => 0,
        };
        (total * page_kb, rss * page_kb, lck_pages * page_kb, pinned * page_kb)
    };

    // Threads: live thread count from the thread-group leader (P2: real
    // count — single-threaded processes report 1, CLONE_THREAD groups
    // report the leader's nr_threads).
    let threads = {
        let leader = crate::process::edges::borrow_task(task.group_leader_ptr());
        leader.nr_threads().max(1)
    };

    // Signal masks (P2: real values). SigPnd = this task's private
    // pending set; ShdPnd shares it (no separate shared queue yet).
    // SigBlk = the task's blocked mask. SigIgn/SigCgt are computed from
    // the signal-handling table (SIG_IGN dispositions / user handlers).
    let sig_pnd = task.pending.get_all();
    let sig_blk = task.sigmask;
    let (sig_ign, sig_cgt) = task
        .signal
        .as_ref()
        .map(|s| s.ign_cgt_masks())
        .unwrap_or((0, 0));
    // Capability sets (real values — libcap-ng's capng_get_caps_process()
    // parses CapBnd from here; all-zero values made capng_change_id() fail
    // and killed dbus-daemon startup).
    let (cap_inh, cap_prm, cap_eff, cap_bnd) = (
        cred.cap_inheritable.bits(),
        cred.cap_permitted.bits(),
        cred.cap_effective.bits(),
        cred.cap_bounding.bits(),
    );
    // Context-switch counters (Linux /proc/[pid]/status tail): a
    // voluntary switch is one where the task went to sleep, an
    // involuntary one where it was preempted while still runnable.
    use core::sync::atomic::Ordering::Relaxed;
    let (nvcsw, nivcsw) = (
        task.nvcsw.load(Relaxed),
        task.nivcsw.load(Relaxed),
    );
    // The umask of the task's file system table, the pid of its tracer
    // and its seccomp mode (task_state and task_seccomp in
    // fs/proc/array.c).
    let umask = alloc::format!("{:04o}", task.get_umask());
    let tracer_pid = task.tracer_pid();
    let seccomp_mode = task.seccomp_mode();
    // The supplementary groups of the credentials, one space between
    // two, and the one space the reference prints after the last of
    // them, or alone when there is none.
    let mut groups = alloc::string::String::new();
    for (i, &gid) in cred.groups.iter().enumerate() {
        if i != 0 {
            groups.push(' ');
        }
        groups.push_str(&alloc::format!("{}", gid));
    }
    groups.push(' ');
    // The number of the thread group and of the task in each pid
    // namespace, from the initial one to the task's own. The process
    // group and the session are kept by one number, the one of the
    // initial namespace.
    let ns_tgids = ns_numbers(&pid_chain(crate::process::edges::borrow_task(
        task.group_leader_ptr(),
    )));
    let ns_pids = ns_numbers(&pid_chain(task));
    let ns_pgids = alloc::format!("{}", task.pgid());
    let ns_sids = alloc::format!("{}", task.sid());
    // Rux writes no core file and has no transparent huge pages, so the
    // task is never in a core dump and the flag reads 0 (task_core_dumping
    // and task_thp_status of the reference, without the two settings).
    let core_dumping = 0u32;
    let thp_enabled = 0u32;
    let cap_amb = cred.cap_ambient.bits();
    // NoNewPrivs and the number of seccomp filters (task_seccomp in
    // fs/proc/array.c). A task keeps one filter.
    let no_new_privs = task.no_new_privs() as u32;
    let seccomp_filters = task.seccomp_filter.lock().is_some() as u32;
    // The affinity mask of the task in the two forms of the reference.
    let (cpus_allowed, cpus_allowed_list) = super::procfile::cpumask_forms(
        task.cpus_allowed() as u64,
        crate::config::MAX_CPUS,
    );

    // The row list IS the file (D-4 kvtab form): keys in the order of
    // fs/proc/array.c and fs/proc/task_mmu.c of the reference, one
    // Display value per row. Multi-part rows (Uid/Gid quadruples, `kB`
    // suffixes, hex masks) arrive as one preformatted value, so the
    // `Key:\t<value>\n` discipline lives in the single renderer.
    // STATUS_FIELDS (pinned by the shape test) must name these keys in
    // exactly this order.
    let rows: &[(&'static str, &dyn core::fmt::Display)] = &[
        ("Name", &name_str),
        ("Umask", &umask),
        ("State", &alloc::format!("{} ({})", state_char, state_str)),
        ("Tgid", &tgid),
        ("Ngid", &0),
        ("Pid", &pid),
        ("PPid", &ppid),
        ("TracerPid", &tracer_pid),
        ("Uid", &alloc::format!("{}\t{}\t{}\t{}", cred.uid, cred.euid, cred.suid, cred.fsuid)),
        ("Gid", &alloc::format!("{}\t{}\t{}\t{}", cred.gid, cred.egid, cred.sgid, cred.fsgid)),
        ("FDSize", &64),
        ("Groups", &groups),
        ("NStgid", &ns_tgids),
        ("NSpid", &ns_pids),
        ("NSpgid", &ns_pgids),
        ("NSsid", &ns_sids),
        // No swap on Rux: VmSwap reports 0 like non-swapping Linux
        // boxes. LTP getrusage03 scans this line after each
        // mlockall+touch round.
        ("VmPeak", &alloc::format!("{} kB", vm_size_kb)),
        ("VmSize", &alloc::format!("{} kB", vm_size_kb)),
        ("VmLck", &alloc::format!("{} kB", vm_lck_kb)),
        ("VmPin", &alloc::format!("{} kB", vm_pin_kb)),
        ("VmRSS", &alloc::format!("{} kB", vm_rss_kb)),
        ("VmData", &"0 kB"),
        ("VmStk", &"0 kB"),
        ("VmExe", &"0 kB"),
        ("VmLib", &"0 kB"),
        ("VmSwap", &"0 kB"),
        ("CoreDumping", &core_dumping),
        ("THP_enabled", &thp_enabled),
        ("Threads", &threads),
        ("SigQ", &"0/0"),
        ("SigPnd", &alloc::format!("{:016x}", sig_pnd)),
        ("ShdPnd", &alloc::format!("{:016x}", sig_pnd)),
        ("SigBlk", &alloc::format!("{:016x}", sig_blk)),
        ("SigIgn", &alloc::format!("{:016x}", sig_ign)),
        ("SigCgt", &alloc::format!("{:016x}", sig_cgt)),
        ("CapInh", &alloc::format!("{:016x}", cap_inh)),
        ("CapPrm", &alloc::format!("{:016x}", cap_prm)),
        ("CapEff", &alloc::format!("{:016x}", cap_eff)),
        ("CapBnd", &alloc::format!("{:016x}", cap_bnd)),
        ("CapAmb", &alloc::format!("{:016x}", cap_amb)),
        ("NoNewPrivs", &no_new_privs),
        ("Seccomp", &seccomp_mode),
        ("Seccomp_filters", &seccomp_filters),
        ("Cpus_allowed", &cpus_allowed),
        ("Cpus_allowed_list", &cpus_allowed_list),
        ("voluntary_ctxt_switches", &nvcsw),
        ("nonvoluntary_ctxt_switches", &nivcsw),
    ];
    content.push_str(&super::procfile::render_kvtab(rows));

    content.into_bytes()
}

/// The pid of `task` in each pid namespace, from the initial one to the
/// task's own. A task of the initial namespace has the one number. A
/// task of a child namespace carries a number in every ancestor;
/// `ns_upids` holds those of the namespaces between the initial one and
/// the task's own, nearest first.
fn pid_chain(task: &crate::process::task::Task) -> alloc::vec::Vec<u32> {
    let mut chain = alloc::vec::Vec::new();
    chain.push(task.pid());
    if task.ns_pid.is_some() {
        for (_, nr) in task.ns_upids.iter().rev() {
            chain.push(*nr);
        }
        chain.push(task.ns_local_pid);
    }
    chain
}

/// The numbers of the pid namespaces behind the key of a row: the first
/// one behind the tab the renderer prints, each next one behind a tab
/// of its own, as `task_state` prints them.
fn ns_numbers(chain: &[u32]) -> alloc::string::String {
    let mut text = alloc::string::String::new();
    for (i, nr) in chain.iter().enumerate() {
        if i != 0 {
            text.push('\t');
        }
        text.push_str(&alloc::format!("{}", nr));
    }
    text
}

/// Declared key order of /proc/[pid]/status (fs/proc/array.c and
/// fs/proc/task_mmu.c of the reference): the drift floor for the
/// kvtab conversion above. The shape test asserts a live render carries
/// exactly these keys, in this order, each as `Key:\t<value>\n`. The
/// rows the reference prints that are not here: RssAnon, RssFile and
/// RssShmem, VmHWM and VmPTE, the two Speculation rows.
pub const STATUS_FIELDS: &[&str] = &[
    "Name",
    "Umask",
    "State",
    "Tgid",
    "Ngid",
    "Pid",
    "PPid",
    "TracerPid",
    "Uid",
    "Gid",
    "FDSize",
    "Groups",
    "NStgid",
    "NSpid",
    "NSpgid",
    "NSsid",
    "VmPeak",
    "VmSize",
    "VmLck",
    "VmPin",
    "VmRSS",
    "VmData",
    "VmStk",
    "VmExe",
    "VmLib",
    "VmSwap",
    "CoreDumping",
    "THP_enabled",
    "Threads",
    "SigQ",
    "SigPnd",
    "ShdPnd",
    "SigBlk",
    "SigIgn",
    "SigCgt",
    "CapInh",
    "CapPrm",
    "CapEff",
    "CapBnd",
    "CapAmb",
    "NoNewPrivs",
    "Seccomp",
    "Seccomp_filters",
    "Cpus_allowed",
    "Cpus_allowed_list",
    "voluntary_ctxt_switches",
    "nonvoluntary_ctxt_switches",
];


/// Read a range of USER memory from an arbitrary task's address space.
///
/// Review 5.7 (high): cmdline/environ used copy_from_user, which walks the
/// CURRENT task's page tables — reading another process's arg/env area
/// returned whatever lived at the same VA in the reader (garbage in `ps`).
/// This helper walks the TARGET's page tables directly (SV39, 3 levels,
/// 4 KiB and 2 MiB leaves) and copies through the kernel linear mapping.
///
/// Returns the bytes actually readable (shorter than requested when the
/// range runs into an unmapped page).
fn read_target_user_mm(
    addr_space: &crate::mm::mm_struct::AddressSpace,
    start: usize,
    len: usize,
) -> Vec<u8> {
    use crate::arch::mm::mm_ops::PageTableWalker;
    use crate::arch::mm::{phys_to_virt, PhysAddr};

    let root_ppn = addr_space.root_ppn();
    if root_ppn == 0 || len == 0 {
        return Vec::new();
    }

    // Arch page-table walker (x86_64 PML4 / riscv64 SV39 / aarch64 L4 —
    // same contract: (ppn, pte) for the page holding `virt`, huge-leaf
    // offsets folded in). This function USED to hand-roll an SV39 walk,
    // which on x86_64 read x86 PML4 entries as SV39 PTEs: every
    // /proc/<pid>/cmdline and /proc/<pid>/environ read of ANOTHER process
    // came back empty — on the OH image the EGL wrapper's process-name
    // lookup fgets() failed for every graphics process. Page-granular
    // copy keeps the arch leaf handling exact for any page-size mix.
    let mut out = Vec::with_capacity(len);
    let mut remaining = len;
    let mut va = start as u64;

    while remaining > 0 {
        // SAFETY: root_ppn belongs to the pinned target mm (callers hold
        // a PinnedTask or are the current task); walk is read-only.
        let Some((ppn, _pte)) = ( PageTableWalker::walk(root_ppn, va) ) else {
            break; // unmapped — truncated content, not a kernel error
        };
        let in_page_off = (va & 0xFFF) as usize;
        let copy = core::cmp::min(remaining, 4096 - in_page_off);
        // ppn<<12+off is a mapped user page of the target; the
        // kernel linear mapping makes it readable here.
        let src = phys_to_virt(PhysAddr::new((ppn << 12) + in_page_off as u64)).0 as *const u8;
        let chunk = crate::fs::edges::lin_slice(src, copy);
        out.extend_from_slice(chunk);

        remaining -= copy;
        va += copy as u64;
    }

    out
}

/// ptrace_may_access (minimal form) for /proc/[pid]/environ: the caller
/// must be the target itself or hold CAP_SYS_PTRACE (review 5.7).
pub fn environ_access_allowed(pid: u64) -> bool {
    use crate::process::current_pid;
    if current_pid() as u64 == pid {
        return true;
    }
    crate::security::capable(crate::security::CAP_SYS_PTRACE)
}

/// Generate /proc/[pid]/cmdline content
///
/// Format: arguments separated by null bytes, read from the TARGET process's
/// user memory via its own page tables (review 5.7: was read through the
/// caller's address space — garbage for other processes).
pub fn generate_cmdline(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let addr_space = match task.address_space_arc() {
        Some(a) => a,
        None => return Vec::new(),
    };

    let arg_start = addr_space.arg_start();
    let arg_end = addr_space.arg_end();
    if arg_start == 0 || arg_end == 0 || arg_end <= arg_start {
        return Vec::new();
    }

    let arg_len = core::cmp::min(arg_end - arg_start, 64 * 1024);
    read_target_user_mm(&addr_space, arg_start, arg_len)
}

/// Generate /proc/[pid]/stat content
///
/// Format: (pid) (comm) (state) (ppid) (pgrp) (session) (tty_nr) (tpgid) ...
/// 52 fields total, matching the format of /proc/[pid]/stat.
/// /proc/[pid]/schedstat — the per-task scheduler statistics triple
/// (Documentation/filesystems/proc.rst): "time spent on the cpu (in
/// nanoseconds), time spent waiting on a runqueue (in ns), # of
/// timeslices run on this cpu" — one line, three space-separated
/// numbers. The counters are maintained by the scheduler's schedstat
/// edges (sched/stats.rs gates them; /proc/sys/kernel/sched_schedstats
/// is the runtime knob, default off like the reference's). With the
/// gate off the file still renders — zeros, the honest value of never
/// having been counted.
pub fn generate_schedstat(pid: u64) -> Vec<u8> {
    use crate::process::{current_pid, current_task};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        match PinnedTask::lookup(pid as u32) {
            Some(mut g) => Some(g.get()),
            None => return Vec::new(),
        }
    };
    let Some(task) = task else { return Vec::new() };
    use core::sync::atomic::Ordering::Relaxed;
    alloc::format!(
        "{} {} {}\n",
        task.schedstat_runtime_ns.load(Relaxed),
        task.schedstat_wait_ns.load(Relaxed),
        task.schedstat_timeslices.load(Relaxed)
    )
    .into_bytes()
}

/// Kernel text segment bounds for the parked-stack scans — the same
/// discipline the hung-task HUNG-STK scan and taskdump::parked_kstack_syms
/// use (the two arch linker scripts spell the bounds differently).
fn text_bounds() -> (u64, u64) {
    #[cfg(feature = "x86_64")]
    extern "C" {
        static __stext: u8;
        static __etext: u8;
    }
    #[cfg(not(feature = "x86_64"))]
    extern "C" {
        static _stext: u8;
        static _etext: u8;
    }
    #[cfg(feature = "x86_64")]
    let lo = core::ptr::addr_of!(__stext) as u64;
    #[cfg(feature = "x86_64")]
    let hi = core::ptr::addr_of!(__etext) as u64;
    #[cfg(not(feature = "x86_64"))]
    let lo = core::ptr::addr_of!(_stext) as u64;
    #[cfg(not(feature = "x86_64"))]
    let hi = core::ptr::addr_of!(_etext) as u64;
    (lo, hi)
}

/// The task's kernel-text words on its parked kernel stack, innermost
/// (nearest the saved switch sp) first. Empty for a task that is on CPU
/// (its stack words belong to the live frame chain, not a parked chain)
/// or whose saved sp is not a canonical kernel stack pointer.
///
/// The walk is the bounds-checked KernelStackWindow read (INV-WINDOW-*)
/// over the task's own stack pages, identical in discipline to the
/// hung-task report and sysrq per-CPU scans; the Task pin (PinnedTask)
/// keeps the pages alive for the duration.
fn parked_stack_words(task: &crate::process::task::Task) -> Vec<u64> {
    let mut out = Vec::new();
    let thsp = task.thread().sp;
    if (thsp >> 48) != 0xffff || (thsp & 7) != 0 || thsp <= 0x1000 {
        return out;
    }
    // On-CPU task: the saved sp belongs to the switch machinery of a
    // LIVE frame chain, and reading a running task's stack races its
    // execution — the reference renders /proc/[pid]/stack empty for
    // running tasks too (its reader refuses unless the task is not on
    // a cpu).
    if task.on_cpu() {
        return out;
    }
    let (lo, hi) = text_bounds();
    let top = match task.kernel_stack_top_checked() {
        Some(t) => t,
        None => return out,
    };
    let Some(win) =
        crate::safety::frame::KernelStackWindow::new(top - crate::config::KERNEL_STACK_SIZE, top)
    else {
        return out;
    };
    for k in 0..512 {
        let v = match win.read_u64(thsp as usize + k * 8) {
            Some(v) => v,
            None => break,
        };
        if v >= lo && v < hi && (v & 1) == 0 {
            out.push(v);
            if out.len() >= 16 {
                break;
            }
        }
    }
    out
}

/// /proc/[pid]/stack — the task's parked kernel-stack backtrace (the
/// reference's CONFIG_STACKTRACE fs/proc/stack.c shape):
/// `[<0xaddr>] symbol+0xoff/0xsize` per line, innermost first. A task
/// running on a CPU renders an empty file, like the reference's.
pub fn generate_stack(pid: u64) -> Vec<u8> {
    use crate::process::{current_pid, current_task};
    use core::fmt::Write as _;

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        match PinnedTask::lookup(pid as u32) {
            Some(mut g) => Some(g.get()),
            None => return Vec::new(),
        }
    };
    let Some(task) = task else { return Vec::new() };
    let mut s = String::new();
    for v in parked_stack_words(task) {
        let _ = write!(s, "[<{:#x}>] {}\n", v, crate::debug::ksyms::format_symbol(v));
    }
    s.into_bytes()
}

/// The wait-channel symbol for /proc/[pid]/wchan and stat field 35: the
/// innermost kernel-text word on the task's parked stack, symbolized
/// ("0" when none — running task, no canonical sp, or no text words).
/// The reference resolves wchan from the scheduler's per-park symbol;
/// Rux derives it from the parked chain the same way its hung-task and
/// sysrq diagnostics do.
fn wchan_symbol(task: &crate::process::task::Task) -> String {
    match parked_stack_words(task).first() {
        Some(v) => {
            // A parked task's innermost surviving text word sits in the
            // context-switch machinery (schedule / the wait stitch); the
            // reference's wchan convention wants just the function name.
            match crate::debug::ksyms::lookup(*v) {
                Some((name, _, _)) => String::from(name),
                None => alloc::format!("{:#x}", v),
            }
        }
        None => String::from("0"),
    }
}

/// /proc/[pid]/wchan — one line, the symbol name of the function the
/// task is blocked in ("0" if not blocked in kernel text).
pub fn generate_wchan(pid: u64) -> Vec<u8> {
    use crate::process::{current_pid, current_task};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        match PinnedTask::lookup(pid as u32) {
            Some(mut g) => Some(g.get()),
            None => return Vec::new(),
        }
    };
    let Some(task) = task else { return Vec::new() };
    let mut s = wchan_symbol(task);
    s.push('\n');
    s.into_bytes()
}

/// /proc/[pid]/syscall — the syscall the task is parked in (the
/// reference's fs/proc/base.c proc_pid_syscall, the M44 fill). Shapes:
///
/// - `running` — the task is on a CPU (or is the reader itself): the
///   reference's task_current_syscall -EAGAIN path;
/// - `nr 0xarg0 0xarg1 0xarg2 0xarg3 0xarg4 0xarg5 0xsp 0xpc` — an
///   in-syscall task (nr DECIMAL, everything else hex, the reference
///   printf grammar);
/// - `-1 0xsp 0xpc` — parked outside a syscall.
///
/// Frame evidence per arch:
/// - riscv64: the saved scause (PtRegs.cause == 8 = supervisor
///   syscall) says the frame is a syscall frame; nr = a7, args =
///   orig_a0 a1..a5, sp = sp, pc = epc.
/// - x86_64: the reference's orig_ax=-1-on-non-syscall-entry
///   convention (TRAP_STUB pushes $-1 into the slot, the SYSCALL stub
///   pushes the nr); args = rdi rsi rdx r10 r8 r9, sp = rsp, pc = rip.
///
/// A task on a CPU renders `running` before the frame is touched (a
/// live frame is mid-flight — the same discipline as /proc/[pid]/stack).
pub fn generate_syscall(pid: u64) -> Vec<u8> {
    use crate::process::{current_pid, current_task};
    use alloc::string::ToString;

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        match PinnedTask::lookup(pid as u32) {
            Some(mut g) => Some(g.get()),
            None => return Vec::new(),
        }
    };
    let Some(task) = task else { return Vec::new() };
    if task.on_cpu() {
        return b"running\n".to_vec();
    }
    let Some(regs) = task.pt_regs_ref() else {
        return b"running\n".to_vec();
    };

    // Arch-narrowed (nr, args, sp, pc) + in_syscall flag.
    #[cfg(feature = "riscv64")]
    let (nr, args, sp, pc) = {
        let in_syscall = regs.cause == 8;
        (
            if in_syscall { regs.a7 as i64 } else { -1 },
            [
                regs.orig_a0, regs.a1, regs.a2, regs.a3, regs.a4, regs.a5,
            ],
            regs.sp,
            regs.epc,
        )
    };
    #[cfg(feature = "x86_64")]
    let (nr, args, sp, pc) = {
        let nr = regs.syscall_nr(); // orig_rax; -1 = not a syscall frame
        (
            nr,
            [
                regs.rdi, regs.rsi, regs.rdx, regs.r10, regs.r8, regs.r9,
            ],
            regs.rsp,
            regs.rip,
        )
    };
    #[cfg(feature = "aarch64")]
    let (nr, args, sp, pc) = {
        // syscallno (x8) is only meaningful on SVC frames; the ESR EC
        // field distinguishes them (0x15 = SVC from AArch64) the way the
        // reference's arm64 syscall_get_nr consumers do. Non-SVC frames
        // report the -1 row (the reference's arm64 entry also leaves
        // syscallno stale otherwise).
        let esr_ec = (regs.esr >> 26) & 0x3f;
        let in_syscall = esr_ec == 0x15 && regs.user_mode();
        (
            if in_syscall { regs.syscall_nr() } else { -1 },
            regs.syscall_args(),
            regs.sp,
            regs.pc,
        )
    };

    let mut out = alloc::string::String::new();
    if nr < 0 {
        core::fmt::write(
            &mut out,
            format_args!("-1 0x{:x} 0x{:x}\n", sp, pc),
        )
        .ok();
    } else {
        core::fmt::write(
            &mut out,
            format_args!(
                "{} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x} 0x{:x}\n",
                nr, args[0], args[1], args[2], args[3], args[4], args[5], sp, pc
            ),
        )
        .ok();
    }
    out.into_bytes()
}

pub fn generate_stat(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};
    use alloc::string::ToString;

    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    let (name_str, ppid, state_ch, vsize_pages, rss_pages, sig_mask, exit_code,
         utime, stime, cutime, cstime, priority, nice, threads, processor, policy,
         min_flt, maj_flt, start_jiffies, wchan_sym, start_stack) = match task {
        Some(t) => {
            let ch = task_state_char(&t) as char;
            let vsize = t.address_space_arc().map(|mm| mm.total_vm()).unwrap_or(0);
            // Field 28 startstack: the start of the stack as the reference
            // keeps it (mm->start_stack), the string of argv[0] of the
            // executable.
            let stack_start = t.address_space_arc().map(|mm| mm.start_stack()).unwrap_or(0);
            // Linux reports rss in PAGES (field 24); vsize stays in bytes.
            let rss = t.address_space_arc().map(|mm| mm.rss()).unwrap_or(0);
            let sigmask = t.sigmask;
            let ec = t.exit_code();
            use core::sync::atomic::Ordering::Relaxed;
            // A thread group's entry reports the group's time (the live
            // members and what the departed ones left with the leader); a
            // thread's entry, that thread's own.
            let (utime_ticks, stime_ticks) = if t.is_thread_group_leader() {
                t.thread_group_ticks()
            } else {
                (t.utime_ticks.load(Relaxed), t.stime_ticks.load(Relaxed))
            };
            let ticks = (
                utime_ticks,
                stime_ticks,
                t.cutime_ticks.load(Relaxed),
                t.cstime_ticks.load(Relaxed),
            );
            // Linux's prio field is the static priority of a normal task
            // (120 - nice); a real-time task carries its RT priority in
            // field 40 instead.
            let nice = t.nice();
            let prio = 120 - nice;
            let threads = {
                let leader = crate::process::edges::borrow_task(t.group_leader_ptr());
                leader.nr_threads().max(1)
            };
            // SchedPolicy already uses Linux's SCHED_* numbering
            // (SCHED_OTHER=0, FIFO=1, RR=2, BATCH=3, IDLE=5).
            let policy = t.policy() as i32;
            let processor = t.ti_cpu();
            // comm (basename, like Linux), not the full exe path. Owned:
            // the Cow would borrow from the match-local binding.
            let faults = (
                t.min_flt.load(Relaxed),
                t.maj_flt.load(Relaxed),
                t.start_jiffies.load(Relaxed),
            );
            // Field 35 wchan: the symbol the task is blocked in (the
            // reference renders the wait-channel symbol here; "0" for a
            // task not parked in kernel text).
            let wc = wchan_symbol(&t);
            (task_comm(&t).into_owned(), t.ppid(), ch, vsize, rss, sigmask, ec,
             ticks.0, ticks.1, ticks.2, ticks.3, prio, nice, threads, processor, policy,
             faults.0, faults.1, faults.2, wc, stack_start)
        }
        None => (alloc::string::String::from("unknown"), 0, 'X', 0, 0, 0, 0,
                 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, alloc::string::String::from("0"), 0),
    };

    // Linux's /proc/[pid]/stat has exactly 52 fields (verified against a
    // Linux guest: `awk '{print NF}' /proc/self/stat` → 52). The list is
    // built field by field here so the numbering stays visible and
    // checkable — a mistyped format string silently shifts every field
    // after it.
    //
    // Filled from the kernel: pid(1), comm(2), state(3), ppid(4),
    // pgrp(5), session(6), utime(14)/stime(15) (own user/system CPU in
    // ticks, sampled in the timer IRQ), cutime(16)/cstime(17) (reaped
    // children's CPU folded in at their exit), priority(18)/nice(19),
    // num_threads(20), vsize(23) in bytes, rss(24) in pages, signal
    // block mask(31), processor(39), policy(41), exit_code(52).
    // The rest report 0 until the matching accounting exists.
    let vsize_bytes = vsize_pages * 4096;
    let mut fields: Vec<String> = Vec::with_capacity(52);
    fields.push(pid.to_string()); // 1  pid
    fields.push(format!("({})", name_str)); // 2  comm
    fields.push(state_ch.to_string()); // 3  state
    fields.push(ppid.to_string()); // 4  ppid
    fields.push(pid.to_string()); // 5  pgrp
    fields.push(pid.to_string()); // 6  session
    fields.push("0".into()); // 7  tty_nr
    fields.push("0".into()); // 8  tpgid
    fields.push("0".into()); // 9  flags
    fields.push(min_flt.to_string()); // 10 minflt
    fields.push("0".into()); // 11 cminflt
    fields.push(maj_flt.to_string()); // 12 majflt
    fields.push("0".into()); // 13 cmajflt
    fields.push(utime.to_string()); // 14 utime
    fields.push(stime.to_string()); // 15 stime
    fields.push(cutime.to_string()); // 16 cutime
    fields.push(cstime.to_string()); // 17 cstime
    fields.push(priority.to_string()); // 18 priority
    fields.push(nice.to_string()); // 19 nice
    fields.push(threads.to_string()); // 20 num_threads
    fields.push("0".into()); // 21 itrealvalue
    fields.push(start_jiffies.to_string()); // 22 starttime
    fields.push(vsize_bytes.to_string()); // 23 vsize
    fields.push(rss_pages.to_string()); // 24 rss
    fields.push("0".into()); // 25 rsslim
    fields.push("0".into()); // 26 startcode
    fields.push("0".into()); // 27 endcode
    fields.push(start_stack.to_string()); // 28 startstack
    fields.push("0".into()); // 29 kstkesp
    fields.push("0".into()); // 30 kstkeip
    fields.push(sig_mask.to_string()); // 31 signal
    fields.push("0".into()); // 32 blocked
    fields.push("0".into()); // 33 sigignore
    fields.push("0".into()); // 34 sigcatch
    fields.push(wchan_sym); // 35 wchan
    fields.push("0".into()); // 36 nswap
    fields.push("0".into()); // 37 cnswap
    fields.push("0".into()); // 38 exit_signal
    fields.push(processor.to_string()); // 39 processor
    fields.push("0".into()); // 40 rt_priority
    fields.push(policy.to_string()); // 41 policy
    fields.push("0".into()); // 42 delayacct_blkio_ticks
    fields.push("0".into()); // 43 guest_time
    fields.push("0".into()); // 44 cguest_time
    fields.push("0".into()); // 45 start_data
    fields.push("0".into()); // 46 end_data
    fields.push("0".into()); // 47 start_brk
    fields.push("0".into()); // 48 arg_start
    fields.push("0".into()); // 49 arg_end
    fields.push("0".into()); // 50 env_start
    fields.push("0".into()); // 51 env_end
    fields.push(exit_code.to_string()); // 52 exit_code

    let mut content = fields.join(" ");
    content.push('\n');
    content.into_bytes()
}

/// Generate /proc/[pid]/exe symlink target
pub fn generate_exe_link(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let name = if current_pid() as u64 == pid {
        if let Some(task) = current_task() {
            task.get_exe_path()
        } else {
            b""
        }
    } else if let Some(task) = find_task_by_pid(pid as u32) {
        task.get_exe_path()
    } else {
        return b"/".to_vec();
    };

    let name_str = core::str::from_utf8(name).unwrap_or("");
    if name_str.starts_with('/') {
        name.to_vec()
    } else {
        format!("/{}", name_str).into_bytes()
    }
}

/// Generate /proc/[pid]/cwd symlink target
pub fn generate_cwd_link(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    if current_pid() as u64 == pid {
        if let Some(task) = current_task() {
            task.get_cwd().to_vec()
        } else {
            b"/".to_vec()
        }
    } else if let Some(task) = find_task_by_pid(pid as u32) {
        task.get_cwd().to_vec()
    } else {
        b"/".to_vec()
    }
}

/// /proc/[pid]/root — the task's root directory (fs/proc/base.c
/// proc_root_link): "/" unless the task is chrooted.
pub fn generate_root_link(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };
    match task {
        Some(t) => t.get_root().to_vec(),
        None => b"/".to_vec(),
    }
}

/// /proc/[pid]/statm — fs/proc/task_mmu.c task_statm: `size resident
/// shared text lib data dt 0 0`, in pages. `size` and `resident` are the
/// address space's totals (the same counters /proc/<pid>/status reports
/// in kB); Rux does not split the rss by file/anon, so the remaining
/// fields are 0 (no swap: the last two are always 0).
pub fn generate_statm(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };
    let (size, resident) = match task {
        Some(t) => match t.address_space_arc() {
            Some(a) => (a.total_vm(), a.rss()),
            None => (0, 0),
        },
        None => return Vec::new(),
    };
    alloc::format!("{} {} 0 0 0 0 0 0 0 0\n", size, resident).into_bytes()
}

/// Generate /proc/[pid]/environ content
///
/// Format: VAR=value\0VAR=value\0...
///
/// Read through the TARGET's page tables (review 5.7) and gated behind a
/// ptrace_may_access-style permission check (self or CAP_SYS_PTRACE) —
/// unauthorized readers get an empty buffer; sys_openat's /proc shortcut
/// additionally fails the open with EACCES.
pub fn generate_environ(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    if !environ_access_allowed(pid) {
        return Vec::new();
    }

    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let addr_space = match task.address_space_arc() {
        Some(a) => a,
        None => return Vec::new(),
    };

    let env_start = addr_space.env_start();
    let env_end = addr_space.env_end();
    if env_start == 0 || env_end == 0 || env_end <= env_start {
        return Vec::new();
    }

    let env_len = core::cmp::min(env_end - env_start, 64 * 1024);
    read_target_user_mm(&addr_space, env_start, env_len)
}

/// Generate /proc/[pid]/smaps content
///
/// Per-VMA block: the maps-style header line followed by the size
/// counters. LTP mlock05 locates its mapping by the header's starting
/// address and reads the Rss/Locked fields — Rss counts RESIDENT pages
/// (PTE walk), Locked reports the VM_LOCKED span of the VMA (mlock now
/// splits VMAs range-precisely, so this equals the locked bytes).
pub fn generate_smaps(pid: u64) -> Vec<u8> {
    let maps = generate_maps(pid);
    let task = if crate::process::current_pid() as u64 == pid {
        crate::process::current_task()
    } else {
        crate::process::find_task_by_pid(pid as u32)
    };
    let task = match task {
        Some(t) => t,
        None => return maps,
    };
    let addr_space = match task.address_space_arc() {
        Some(a) => a,
        None => return maps,
    };
    let page_kb = (crate::mm::page::PAGE_SIZE / 1024) as u64;

    // maps lines are VMA-ordered; append the counter block after each.
    let mut out = String::new();
    let header_re = re_header();
    for line in maps.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
        let line_str = String::from_utf8_lossy(line);
        out.push_str(&line_str);
        out.push('\n');
        if let Some((start, end)) = header_re(&line_str) {
            let size_kb = ((end - start) / 1024) as u64;
            // Resident pages: walk the PTEs of the VMA span.
            let mut rss_pages: u64 = 0;
            let root = addr_space.root_ppn();
            let mut p = start & !(crate::mm::page::PAGE_SIZE - 1);
            while p < end {
                // SAFETY: read-only walk of this task's own page tables.
                if                     crate::arch::mm::mm_ops::PageTableWalker::walk(root, p as u64)
                
                .is_some()
                {
                    rss_pages += 1;
                }
                p += crate::mm::page::PAGE_SIZE;
            }
            let locked_kb = {
                let mgr = addr_space.vma_read();
                let mut lck = 0u64;
                for v in mgr.iter() {
                    if v.start().as_usize() == start
                        && v.flags().contains(crate::mm::vma::VmaFlags::LOCKED)
                    {
                        lck = ((v.end().as_usize() - v.start().as_usize()) / 1024) as u64;
                        break;
                    }
                }
                lck
            };
            out.push_str(&format!("Size:       {} kB\n", size_kb));
            out.push_str(&format!("Rss:        {} kB\n", rss_pages * page_kb));
            out.push_str(&format!("Pss:        {} kB\n", rss_pages * page_kb));
            out.push_str("Shared_Clean:       0 kB\n");
            out.push_str("Shared_Dirty:       0 kB\n");
            out.push_str("Private_Clean:      0 kB\n");
            out.push_str("Private_Dirty:      0 kB\n");
            out.push_str("Referenced:         0 kB\n");
            out.push_str("Anonymous:          0 kB\n");
            out.push_str("LazyFree:           0 kB\n");
            out.push_str(&format!("AnonHugePages:      0 kB\n"));
            out.push_str("ShmemPmdMapped:     0 kB\n");
            out.push_str("FilePmdMapped:      0 kB\n");
            out.push_str("Shared_Hugetlb:     0 kB\n");
            out.push_str("Private_Hugetlb:    0 kB\n");
            out.push_str("Swap:               0 kB\n");
            out.push_str("SwapPss:            0 kB\n");
            out.push_str("KernelPageSize:     4 kB\n");
            out.push_str("MMUPageSize:        4 kB\n");
            out.push_str(&format!("Locked:             {} kB\n", locked_kb));
            out.push_str("THPeligible:        0\n");
            out.push_str("ProtectionKey:      0\n");
            out.push_str("VmFlags: rd ex mr mw me sd\n");
        }
    }
    out.into_bytes()
}

/// Parse "START-END ..." from a maps header line (hex, unpadded).
fn re_header() -> fn(&str) -> Option<(usize, usize)> {
    |line: &str| -> Option<(usize, usize)> {
        let dash = line.find('-')?;
        let sp = line[dash..].find(' ')? + dash;
        let start = usize::from_str_radix(&line[..dash], 16).ok()?;
        let end = usize::from_str_radix(&line[dash + 1..sp], 16).ok()?;
        Some((start, end))
    }
}

/// Generate /proc/[pid]/maps content
///
/// Format: start-end perms offset dev inode pathname
/// e.g.: 00010000-00020000 r-xp 00000000 00:00 0 [exe]
pub fn generate_maps(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};
    use crate::mm::vma::{VmaFlags, VmaType};

    let mut pinned;
    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        pinned = match PinnedTask::lookup(pid as u32) {
            Some(mut g) => g,
            None => return Vec::new(),
        };
        Some(pinned.get())
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let addr_space = match task.address_space_arc() {
        Some(a) => a,
        None => return Vec::new(),
    };

    let heap_start = addr_space.start_brk();

    let mut content = String::new();
    // leg-26 (maps chunking): vma_read() disables preemption for the
    // guard's whole life. Walking EVERY VMA (OH processes carry 500+,
    // each with dentry path resolution) under one hold produced the
    // multi-hundred-ms un-preemptible sections behind the leaked-pc
    // monopoly family (processdump reads /proc/<pid>/maps for every
    // process on every LIFECYCLE_TIMEOUT). Linux's seq_file discipline
    // drops mmap_lock between read chunks; do the same: at most
    // MAPS_CHUNK VMAs per lock hold, guard dropped (preemption
    // re-enabled) between chunks, walk resumed from the last VMA's
    // start via a range scan.
    const MAPS_CHUNK: usize = 32;
    let mut resume: Option<crate::mm::vma::VirtAddr> = None;
    'chunks: loop {
        let vma_mgr = addr_space.vma_read();
        let mut produced = 0usize;
        let iter: alloc::boxed::Box<dyn Iterator<Item = &crate::mm::vma::Vma>> = match resume {
            None => alloc::boxed::Box::new(vma_mgr.iter()),
            Some(k) => alloc::boxed::Box::new(vma_mgr.iter_after(k)),
        };
        for vma in iter {
            if produced >= MAPS_CHUNK {
                resume = Some(vma.start());
                continue 'chunks;
            }
            produced += 1;
            #[allow(unused_assignments)]
            {
        let start = vma.start().as_usize();
        let end = vma.end().as_usize();
        let flags = vma.flags();

        let r = if flags.is_readable() { 'r' } else { '-' };
        let w = if flags.is_writable() { 'w' } else { '-' };
        let x = if flags.is_executable() { 'x' } else { '-' };
        let s = if flags.is_shared() { 's' } else { 'p' };

        let offset = vma.offset();

        // Determine pathname and inode
        let (pathname, inode): (String, u64) = if flags.contains(VmaFlags::GROWSDOWN) {
            ("[stack]".into(), 0)
        } else if flags.contains(VmaFlags::EXECUTABLE) {
            ("[exe]".into(), 0)
        } else if start == heap_start {
            ("[heap]".into(), 0)
        } else if vma.vma_type() == VmaType::FileBacked {
            // Linux resolves the maps path through vm_file — the file
            // pinned on the VMA, which follows it across fd close, fork
            // and MAP_FIXED splits. Try the pin first (exec-time segment
            // VMAs carry fd=-1 with the identity on the pin; loader
            // mappings outlive their fd once ld.so closes it), then fall
            // back to the caller's fdtable for VMAs that only know the
            // fd number.
            let mut resolved: Option<(String, u64)> = None;
            if crate::trace::EVENT_SYSCALLTRACE.armed()
                && addr_space.get_vma_file(start).is_none()
            {
                crate::pr_info!(
                    "LVMA-DBG maps pin-miss start={:#x} fd={} off={:#x}",
                    start, vma.file_fd(), vma.offset()
                );
            }
            if let Some(file) = addr_space.get_vma_file(start) {
                // read-only dentry access on the pinned file.
                let dentry_opt = crate::fs::edges::cell_ref(&file.dentry);
                if let Some(dentry) = dentry_opt {
                    // d_path()-style: relative to the READING task's root.
                    let path = crate::fs::vfs::dentry_user_path(dentry);
                    let ino = dentry
                        .get_inode()
                        .map(|inode| inode.ino)
                        .unwrap_or(0);
                    resolved = Some((path, ino));
                }
            }
            if resolved.is_none() {
                let fd = vma.file_fd();
                if fd >= 0 {
                    // Look up file from fdtable to get path and inode
                    // A pinned-but-exiting task may have torn its fdtable
                    // down already; maps paths then show no path (Linux
                    // shows the empty path for such VMAs too).
                    let file = match task.try_fdtable() {
                        Some(ft) =>  ft.get_file(fd as usize) ,
                        None => None,
                    };
                    if let Some(file) = file {
                        // SAFETY: read-only dentry access on the fdtable file.
                        let dentry_opt = crate::fs::edges::cell_ref(&file.dentry);
                        if let Some(dentry) = dentry_opt {
                            // /proc/<pid>/maps paths are d_path()-style:
                            // relative to the READING task's root.
                            let path =
                                crate::fs::vfs::dentry_user_path(dentry);
                            let ino = dentry.get_inode()
                                .map(|inode| inode.ino)
                                .unwrap_or(0);
                            resolved = Some((path, ino));
                        }
                    }
                }
            }
            match resolved {
                Some(r) => r,
                None => (String::new(), 0),
            }
        } else {
            (String::new(), 0)
        };

        // Linux prints maps addresses UNPADDED (%lx, no zero fill) —
        // the zero-padded form broke scanf prefix matching in userspace
        // parsers (LTP mmap04 builds its pattern with PRIxPTR and got 0
        // conversions).
        if pathname.is_empty() {
            content.push_str(&format!(
                "{:x}-{:x} {}{}{}{} {:08x} 00:00 {} \n",
                start, end, r, w, x, s, offset, inode
            ));
        } else {
            content.push_str(&format!(
                "{:x}-{:x} {}{}{}{} {:08x} 00:00 {} {}\n",
                start, end, r, w, x, s, offset, inode, pathname
            ));
        }
            }
        }
        // Natural end of the walk (fewer than a full chunk produced).
        break 'chunks;
    }

    content.into_bytes()
}

/// Fetch the `File` backing a descriptor of a task.
///
/// Shared backend for the /proc/[pid]/fd magic-link machinery: readlink
/// content (generate_fd_link), fd-dir lookup existence checks, and the
/// VFS magic-link redirect (follow_symlink) all resolve through here so
/// they can never disagree about whether a descriptor exists.
pub fn get_fd_file(pid: u64, fd: u32) -> Option<alloc::sync::Arc<crate::fs::File>> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = task?;
    let fdtable = task.try_fdtable()?;
    fdtable.get_file(fd as usize)
}

/// List file descriptors for /proc/[pid]/fd/
///
/// Returns a list of (fd_number, path_string) tuples.
/// For each open fd, resolves the file path from dentry.
pub fn list_fds(pid: u64) -> Vec<(u32, alloc::string::String)> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let fdtable = match task.try_fdtable() {
        Some(ft) => ft,
        None => return Vec::new(),
    };

    let mut fds = Vec::new();
    for fd in 0..crate::fs::file::MAX_FDS {
        if let Some(file) = fdtable.get_file(fd) {
            let path = get_fd_path(&file);
            fds.push((fd as u32, path));
        }
    }

    fds
}

/// Get the path string for a file descriptor's File object
fn get_fd_path(file: &alloc::sync::Arc<crate::fs::File>) -> alloc::string::String {
    let dentry_opt = crate::fs::edges::cell_ref(&file.dentry);
    match dentry_opt {
        // /proc/<pid>/fd/N links are d_path()-style: relative to the
        // READING task's root (Linux readlink on these uses the reader's
        // fs->root), so a chrooted reader sees jail-relative names.
        Some(dentry) => crate::fs::vfs::dentry_user_path(dentry),
        None => {
            // No dentry (pipe, socket, epoll, etc.)
            // Try to get inode number for display
            let inode_opt = crate::fs::edges::file_inode(file);
            match inode_opt {
                Some(inode) => {
                    // Check if it looks like a pipe
                    let rdev = inode.rdev;
                    if rdev != 0 {
                        alloc::format!("anon_inode:[{}]", rdev)
                    } else {
                        alloc::format!("anon_inode:[{}]", inode.ino)
                    }
                }
                None => alloc::string::String::from("anon_inode"),
            }
        }
    }
}

/// Generate symlink target for /proc/[pid]/fd/N
///
/// Returns the path that the fd symlink points to.
pub fn generate_fd_link(pid: u64, fd: u32) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let fdtable = match task.try_fdtable() {
        Some(ft) => ft,
        None => return Vec::new(),
    };

    match fdtable.get_file(fd as usize) {
        Some(file) => {
            let path = get_fd_path(&file);
            path.into_bytes()
        }
        None => Vec::new(),
    }
}

/// Generate /proc/[pid]/oom_score content
///
/// Returns the OOM badness score for the process (read-only).
/// Score is computed dynamically: total_vm + oom_score_adj * totalpages / 1000
pub fn generate_oom_score(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};
    use crate::mm::pglist::first_online_node;
    use crate::mm::zone::ZoneType;

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = match task {
        Some(t) => t,
        None => return b"0\n".to_vec(),
    };

    // Get totalpages from zone — read-only zone statistics; the safe
    // accessor suffices (no mutation, so the INV-MM-12 mut arm is not
    // needed here).
    let totalpages = first_online_node()
        .and_then(|node| {
            for zt in [ZoneType::ZoneNormal, ZoneType::ZoneDma32, ZoneType::ZoneDma] {
                if let Some(zone) = node.zone(zt) {
                    if zone.is_initialized() {
                        return Some(zone.managed_pages() as u64);
                    }
                }
            }
            None
        })
        .unwrap_or(0);

    let score =  crate::mm::oom_kill::oom_badness(&*task, totalpages) ;
    format!("{}\n", score).into_bytes()
}

/// Generate /proc/[pid]/oom_score_adj content
///
/// Returns the OOM score adjustment for the process (read-only).
/// Range: -1000 (immune) to 1000 (always kill).
pub fn generate_oom_score_adj(pid: u64) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = match task {
        Some(t) => t,
        None => return b"0\n".to_vec(),
    };

    let adj =  (*task).oom_score_adj() ;
    format!("{}\n", adj).into_bytes()
}

// ============================================================================
// /proc/[pid]/attr/* — SELinux label files (OH Phase 2)
// ============================================================================

/// Per-process SELinux labels written through /proc/[pid]/attr/exec and
/// /proc/[pid]/attr/current. Rux has no SELinux enforcement, but OH's
/// init *writes* the service context through libselinux's setexeccon()
/// (open+write+close on /proc/self/attr/exec) before exec'ing every
/// service — ENOENT there made init abort the child with
/// INIT_EEXEC_CONTENT, so composer_host/render_service/bootanimation
/// never started. The stored strings are just kept readable back.
use alloc::collections::BTreeMap;
use crate::sync::spinlock::Spinlock;

/// Attr kind indices (match ATTR_FILE_INO_OFF layout in mod.rs).
pub const ATTR_EXEC: usize = 0;
pub const ATTR_CURRENT: usize = 1;
pub const ATTR_FSCREATE: usize = 2;
pub const ATTR_SOCKCREATE: usize = 3;
pub const ATTR_PREV: usize = 4;
pub const ATTR_KEYCREATE: usize = 5;

/// Labels per pid: exec/current/fscreate/sockcreate/keycreate slots
/// (prev is synthesized as empty — see attr_get).
static ATTR_LABELS: Spinlock<BTreeMap<u32, [Option<alloc::vec::Vec<u8>>; 6]>> =
    Spinlock::new(BTreeMap::new());

/// Trim NUL/newline separators libselinux appends.
fn trim_label(buf: &[u8]) -> alloc::vec::Vec<u8> {
    let end = buf
        .iter()
        .position(|&b| b == 0 || b == b'\n')
        .unwrap_or(buf.len());
    buf[..end].to_vec()
}

/// Read one label slot. Empty content is valid (Linux: unset → empty
/// read — this exact case is what libselinux probes for).
///
/// `ATTR_CURRENT` falls back to `ATTR_EXEC` when the user has not
/// written `current` directly. Linux's `selinux_bprm_set_creds()` does
/// this implicitly at exec time (copies the stored exec label into the
/// new task's current label); Rux has no LSM hook to do that, so the
/// read path has to remember instead. OH's first-stage init calls
/// setexeccon() then exec()'s them — without this fallback every
/// service child reads empty from /proc/self/attr/current,
/// libselinux's getcon() returns "" and the SA gate's `callingSid`
/// comes back empty, so `Unknown class samgr_class` + `deny_unknown`
/// still fail closed (the SAMGR side cannot recover a SID it never
/// sees). Explicit writes to current (Some(empty) after a clear) win
/// over the fallback — only the unset slot triggers it.
/// The label reported for a task that never stored one. An
/// SELinux-enabled Linux owns every task's label — reading
/// /proc/self/attr/current NEVER returns empty there. libselinux's
/// getprocattrcon_raw maps an empty read to `*context = NULL` while
/// still returning SUCCESS (procattr.c: `if (ret == 0) { *context =
/// NULL; goto out2; }`), and OH's HapDomainSetcontext (appspawn's
/// pre-exec SetSelinuxCon) passes that NULL straight into
/// context_new(), which segfaults — this took down every appspawn
/// child (systemui/launcher/settingsdata) right after the
/// "SetSelinuxCon IsDeveloperModeOn" log in sc49/sc55. appspawn's
/// forked children inherit no slot (their ATTR_EXEC fallback is unset
/// too), so they hit exactly this path. A well-formed unlabeled
/// context keeps the parser alive; HapDomainSetcontext then rewrites
/// the type from sehap_contexts and setcon()s it.
const DEFAULT_CURRENT_LABEL: &[u8] = b"u:r:unlabeled:s0";

pub fn attr_get(pid: u64, kind: usize) -> Vec<u8> {
    if kind == ATTR_PREV {
        return Vec::new();
    }
    let map = ATTR_LABELS.lock_irqsave();
    let slots = match map.get(&(pid as u32)) {
        Some(s) => s,
        None => {
            // Only `current` must never read empty; the other slots keep
            // the unset->empty semantics libselinux probes rely on
            // (getexeccon/getsockcreatecon treat an empty slot as "no
            // label set", a valid state).
            if kind == ATTR_CURRENT {
                return DEFAULT_CURRENT_LABEL.to_vec();
            }
            return Vec::new();
        }
    };
    let primary = slots.get(kind).cloned().flatten();
    if kind == ATTR_CURRENT {
        match primary {
            Some(v) => v, // explicit current write (incl. empty) wins
            None => {
                let exec = slots.get(ATTR_EXEC).cloned().flatten().unwrap_or_default();
                if exec.is_empty() {
                    DEFAULT_CURRENT_LABEL.to_vec()
                } else {
                    exec
                }
            }
        }
    } else {
        primary.unwrap_or_default()
    }
}

/// Write one label slot (procfs_file_write path).
pub fn attr_set(pid: u64, kind: usize, buf: &[u8]) {
    if kind >= 6 {
        return;
    }
    let label = trim_label(buf);
    let mut map = ATTR_LABELS.lock_irqsave();
    let entry = map.entry(pid as u32).or_insert([None, None, None, None, None, None]);
    entry[kind] = Some(label);
}

/// Legacy bool-flavored accessor (exec vs current) for existing callers.
pub fn attr_label_get(pid: u64, exec: bool) -> Vec<u8> {
    attr_get(pid, if exec { ATTR_EXEC } else { ATTR_CURRENT })
}

/// Write one label file (procfs_file_write path).
pub fn attr_label_set(pid: u64, exec: bool, buf: &[u8]) {
    attr_set(pid, if exec { ATTR_EXEC } else { ATTR_CURRENT }, buf);
}

/// Generate /proc/[pid]/fdinfo/<fd> content (fdinfo(5)).
///
/// Generic header (pos/flags/mnt_id) plus per-descriptor-type lines; the
/// inotify table carries one "inotify wd:..." record per watch — LTP
/// inotify12 parses the mask back out of it.
pub fn generate_fdinfo(pid: u64, fd: u32) -> Vec<u8> {
    use crate::process::{current_task, current_pid, find_task_by_pid};

    let task = if current_pid() as u64 == pid {
        current_task()
    } else {
        find_task_by_pid(pid as u32)
    };

    let task = match task {
        Some(t) => t,
        None => return Vec::new(),
    };

    let fdtable = match task.try_fdtable() {
        Some(ft) => ft,
        None => return Vec::new(),
    };

    let file = match fdtable.get_file(fd as usize) {
        Some(f) => f,
        None => return Vec::new(),
    };

    let mut out = alloc::string::String::new();
    out.push_str(&alloc::format!("pos:\t{}\n", file.get_pos()));
    out.push_str(&alloc::format!("flags:\t{:o}\n", file.flags_bits()));
    out.push_str("mnt_id:\t0\n");

    // epoll instances: one tfd/events/data triple per interest (the
    // reference's ep_show_fdinfo() output, fdinfo(5)).
    if let Some(rows) = crate::syscall::misc::epoll_fdinfo_rows(&file) {
        for (fd, events, data) in rows {
            out.push_str(&alloc::format!("tfd:\t{}\n", fd));
            out.push_str(&alloc::format!("events:\t{:x}\n", events));
            out.push_str(&alloc::format!("data:\t{:x}\n", data));
        }
    }

    // pidfd descriptors (fdinfo(5) + the reference's pidfd_show_fdinfo):
    // the Pid:/NSpid: lines are how userspace verifies a pidfd —
    // systemd's pidfd_get_pid() treats their absence as ENOTTY and
    // disowns the process the fd names (serial-getty@ttyS0 restart
    // loop, ub2404 2026-11-16).
    if let Some(pid) = crate::fs::pidfd::fdinfo_pid_of(&file) {
        out.push_str(&alloc::format!("Pid:\t{}\nNSpid:\t{}\n", pid, pid));
    }

    if let Some(watches) = crate::fs::inotify::fdinfo_watches(&file) {
        for (wd, sdev, ino, mask) in watches {
            out.push_str(&alloc::format!(
                "inotify wd:{:x} ino:{:x} sdev:{:x} mask:{:x} ignored_mask:0 \n",
                wd, ino, sdev, mask
            ));
        }
    }

    out.into_bytes()
}
