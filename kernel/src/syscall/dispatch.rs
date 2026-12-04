//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! System call dispatch module
//!
//! This module handles system call dispatch and common processing

use crate::arch::pt_regs::PtRegs;
use super::*;

/// System call argument array type
pub type SyscallArgs = [u64; 6];

/// Get system call number from PtRegs
#[inline]
fn syscall_get_nr(regs: &PtRegs) -> u64 {
    regs.syscall_nr() as u64
}

/// Get system call arguments from PtRegs
#[inline]
fn syscall_get_arguments(regs: &PtRegs) -> SyscallArgs {
    regs.syscall_args()
}

/// Get the system call return value from PtRegs — a0 on riscv64, rax
/// on x86_64 (the register `set_return_value` writes).
#[inline]
fn syscall_get_return(regs: &PtRegs) -> i64 {
    #[cfg(feature = "riscv64")]
    {
        regs.a0 as i64
    }
    #[cfg(feature = "x86_64")]
    {
        regs.rax as i64
    }
    #[cfg(feature = "aarch64")]
    {
        regs.regs[0] as i64
    }
}

// FORENSIC: global syscall ring — replayed at NOVMA crashes to reconstruct
// the victim's final syscall sequence.
pub struct SyscallEntry {
    pub pid: core::sync::atomic::AtomicU32,
    pub nr: core::sync::atomic::AtomicU32,
    pub a0: core::sync::atomic::AtomicU64,
    pub a1: core::sync::atomic::AtomicU64,
    pub ret: core::sync::atomic::AtomicU64,
}
impl SyscallEntry {
    const fn new() -> Self {
        Self {
            pid: core::sync::atomic::AtomicU32::new(0),
            nr: core::sync::atomic::AtomicU32::new(0),
            a0: core::sync::atomic::AtomicU64::new(0),
            a1: core::sync::atomic::AtomicU64::new(0),
            ret: core::sync::atomic::AtomicU64::new(0),
        }
    }
    fn record(&self, pid: u32, nr: u32, a0: u64, a1: u64, ret: u64) {
        use core::sync::atomic::Ordering::Relaxed;
        self.pid.store(pid, Relaxed);
        self.nr.store(nr, Relaxed);
        self.a0.store(a0, Relaxed);
        self.a1.store(a1, Relaxed);
        self.ret.store(ret, Relaxed);
    }
}
const SYSCALL_NEW: SyscallEntry = SyscallEntry::new();
pub static SYSCALL_RING: [SyscallEntry; 2048] = [SYSCALL_NEW; 2048];
pub static SYSCALL_CURSOR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Set system call return value
#[inline]
fn syscall_set_return_value(regs: &mut PtRegs, value: i64) {
    regs.set_return_value(value);
}

/// rux:strace1 (retired dfx=strace1): one console line per traced syscall.
///
/// Numbers are the DISPATCH-domain numbers — the values the match in
/// `syscall_handler` sees. On x86_64 the native numbers are translated
/// by `x86_compat::translate` first (asm-generic/riscv64 numbering:
/// mkdirat 34, statx 291, prlimit64 261, lgetxattr 9, ...), so a table
/// entry is written with the number its dispatch arm carries, never with
/// the x86_64 one. (34 as "rt_sigprocmask" and 9 as "mmap" once sat in
/// this table with the x86 numbers and shadowed the real entries.)
///
/// Who is traced is decided by the caller: PID 1 (every table entry),
/// every caller (the mount/namespace family), and PID 1's spawn child
/// (every table entry — the short-lived fork that assembles a service's
/// sandbox and either execs it or _exit()s with a 2xx status).
fn strace1_entry(nr: u32) -> Option<(&'static str, Option<usize>)> {
    // (name, pathname argument index or None)
    Some(match nr {
        // file family
        48 => ("faccessat", Some(1)),   // (dirfd, path, mode)
        56 => ("openat", Some(1)),      // (dirfd, path, flags, mode)
        57 => ("close", None),
        61 => ("getdents64", None),
        62 => ("lseek", None),
        63 => ("read", None),
        64 => ("write", None),
        67 => ("pread64", None),
        78 => ("readlinkat", Some(1)),
        79 => ("fstatat", Some(1)),
        80 => ("fstat", None),
        221 => ("execve", Some(0)),
        437 => ("openat2", Some(1)),
        25 => ("fcntl", None),
        29 => ("ioctl", None),
        // memory family
        214 => ("brk", None),
        215 => ("munmap", None),
        222 => ("mmap", None),          // fd/off shown numerically
        226 => ("mprotect", None),
        // event-loop family (118th ladder hunt: where the job engine diverges)
        19 => ("eventfd2", None),
        20 => ("epoll_create1", None),
        21 => ("epoll_ctl", None),
        22 => ("epoll_pwait", None),
        85 => ("timerfd_create", None),
        86 => ("timerfd_settime", None),
        115 => ("clock_nanosleep", None),
        132 => ("sigaltstack", None),
        134 => ("rt_sigaction", None),
        135 => ("rt_sigprocmask", None),
        435 => ("clone3", None),        // modern spawn path
        // xattr family
        5 => ("setxattr", Some(0)),
        6 => ("lsetxattr", Some(0)),
        7 => ("fsetxattr", None),
        8 => ("getxattr", Some(0)),
        9 => ("lgetxattr", Some(0)),
        10 => ("fgetxattr", None),
        11 => ("listxattr", Some(0)),
        13 => ("flistxattr", None),
        // mount / namespace family: systemd's per-service sandbox
        // (ProtectSystem=, StateDirectory=, PrivateDevices= ...) is assembled
        // by PID 1's forked child with these calls right before execve; a
        // refusal here is what the 226/NAMESPACE and 238/STATE_DIRECTORY
        // exits are made of, and none of them was traceable before.
        40 => ("mount", Some(1)),          // (source, TARGET, fstype, flags, data)
        39 => ("umount2", Some(0)),
        51 => ("chroot", Some(0)),
        41 => ("pivot_root", Some(0)),
        97 => ("unshare", None),
        268 => ("setns", None),
        428 => ("open_tree", Some(1)),
        429 => ("move_mount", Some(0)),
        430 => ("fsopen", Some(0)),
        431 => ("fsconfig", None),
        432 => ("fsmount", None),
        433 => ("fspick", Some(1)),
        442 => ("mount_setattr", None),
        436 => ("close_range", None),
        // directory-setup family (the sandbox child's StateDirectory= /
        // RuntimeDirectory= assembly): mkdirat, fchownat, fchmodat, statx,
        // readlinkat, getdents64 and the name-space edits around them.
        291 => ("statx", Some(1)),
        34 => ("mkdirat", Some(1)),
        33 => ("mknodat", Some(1)),
        35 => ("unlinkat", Some(1)),
        36 => ("symlinkat", None),      // two paths, formatted explicitly
        37 => ("linkat", None),
        38 => ("renameat", None),
        276 => ("renameat2", None),
        53 => ("fchmodat", Some(1)),
        452 => ("fchmodat2", Some(1)),
        52 => ("fchmod", None),
        54 => ("fchownat", Some(1)),
        55 => ("fchown", None),
        88 => ("utimensat", Some(1)),
        439 => ("faccessat2", Some(1)),
        17 => ("getcwd", None),
        49 => ("chdir", Some(0)),
        50 => ("fchdir", None),
        // exec-setup family: everything exec_child() does between its first
        // fd sweep and the mount namespace, so a 2xx exit names its syscall.
        157 => ("setsid", None),
        30 => ("ioprio_set", None),
        140 => ("setpriority", None),
        118 => ("sched_setparam", None),
        119 => ("sched_setscheduler", None),
        122 => ("sched_setaffinity", None),
        92 => ("personality", None),
        167 => ("prctl", None),
        277 => ("seccomp", None),
        147 => ("setresuid", None),
        149 => ("setresgid", None),
        159 => ("setgroups", None),
        146 => ("setuid", None),
        144 => ("setgid", None),
        151 => ("setfsuid", None),
        152 => ("setfsgid", None),
        164 => ("setrlimit", None),
        261 => ("prlimit64", None),
        // socket family (netlink-EFAULT hunt 2026-12-01: systemd's
        // earliest netlink ops report EFAULT — name the failing call).
        198 => ("socket", None),
        199 => ("socketpair", None),
        200 => ("bind", None),
        201 => ("listen", None),
        202 => ("accept", None),
        203 => ("connect", None),
        204 => ("getsockname", None),
        205 => ("getpeername", None),
        206 => ("sendto", None),
        // 207/211/212 (recvfrom/sendmsg/recvmsg) deliberately NOT traced:
        // the message-pump hot calls flooded the console at millions of
        // lines per boot (the dbus recvmsg pump alone was 5.5M S1 lines),
        // burning the UART budget that the boot itself needs. The cold
        // socket calls stay traced for the netlink-EFAULT class.
        208 => ("setsockopt", None),
        209 => ("getsockopt", None),
        210 => ("shutdown", None),
        _ => return None,
    })
}

/// A NUL-terminated user string, quoted for the line (`<NULL>` for a null
/// pointer, `<efault>` when it does not read back).
fn strace1_user_str(addr: u64, max: usize) -> alloc::string::String {
    if addr == 0 {
        return alloc::string::String::from("<NULL>");
    }
    let mut buf = [0u8; 128];
    let len = max.min(buf.len());
    let s: &mut [u8] = &mut buf[..len];
    match crate::arch::uaccess::strncpy_from_user(addr as *const u8, s.len(), s) {
        Ok(sv) => alloc::format!("{:?}", core::str::from_utf8(sv).unwrap_or("<non-utf8>")),
        Err(_) => alloc::string::String::from("<efault>"),
    }
}

fn strace1_line(nr: u32, args: &SyscallArgs, result: i64) {
    let (name, path_arg) = match strace1_entry(nr) {
        Some(e) => e,
        None => return,
    };

    let mut line: alloc::string::String = alloc::format!("S1 {}(", name);
    match name {
        "mount" | "move_mount" => {
            // The string arguments, decoded: mount's source and fstype,
            // move_mount's source path. A NULL pointer is legal
            // (mount(NULL, target, ...)) and printed as such.
            let pairs: &[(usize, &str)] = if name == "mount" { &[(0, "src"), (2, "type")] } else { &[(0, "src")] };
            for &(idx, label) in pairs {
                if args[idx] == 0 {
                    line.push_str(&alloc::format!(", {}=NULL", label));
                    continue;
                }
                line.push_str(&alloc::format!(", {}={}", label, strace1_user_str(args[idx], 64)));
            }
            let flags = if name == "mount" { args[3] } else { args[5] };
            line.push_str(&alloc::format!(", flags={:#x}", flags));
        }
        "fsconfig" => {
            // (fs_fd, cmd, key, value, aux)
            let k = if args[2] != 0 { strace1_user_str(args[2], 48) } else { alloc::string::String::from("NULL") };
            let v = if args[3] != 0 { strace1_user_str(args[3], 48) } else { alloc::string::String::from("0") };
            line.push_str(&alloc::format!("cmd={} key={} value={} aux={:#x}", args[1] as u32, k, v, args[4]));
        }
        "fsopen" => line.push_str(&alloc::format!("flags={:#x}", args[1])),
        "mount_setattr" | "unshare" | "setns" => line.push_str(&alloc::format!(
            "{:#x}, {:#x}, {:#x}, {:#x}",
            args[0], args[1], args[2], args[3]
        )),
        "umount2" | "chroot" | "pivot_root" => line.push_str(&alloc::format!(", flags={:#x}", args[1])),
        "mmap" => line.push_str(&alloc::format!(
            "addr={:#x} len={:#x} prot={:#x} flags={:#x} fd={} off={:#x}",
            args[0], args[1], args[2], args[3], args[4] as i64, args[5]
        )),
        "getsockopt" | "setsockopt" => line.push_str(&alloc::format!(
            "fd={} level={} optname={:#x}",
            args[0] as i64, args[1] as i64, args[2]
        )),
        "read" | "pread64" => line.push_str(&alloc::format!(
            "fd={} count={:#x}{}",
            args[0] as i64, args[2],
            if name == "pread64" { alloc::format!(", off={:#x}", args[3]) } else { alloc::string::String::new() }
        )),
        "symlinkat" => line.push_str(&alloc::format!(
            "{}, dirfd={}, as {}",
            strace1_user_str(args[0], 96), args[1] as i64, strace1_user_str(args[2], 96)
        )),
        "linkat" | "renameat" | "renameat2" => line.push_str(&alloc::format!(
            "{}, as {}, flags={:#x}",
            strace1_user_str(args[1], 96), strace1_user_str(args[3], 96), args[4]
        )),
        "getxattr" | "lgetxattr" => line.push_str(&alloc::format!(
            "{}, name {}, size={}",
            strace1_user_str(args[0], 96), strace1_user_str(args[1], 64), args[3]
        )),
        "setxattr" | "lsetxattr" => line.push_str(&alloc::format!(
            "{}, name {}, size={}, flags={:#x}",
            strace1_user_str(args[0], 96), strace1_user_str(args[1], 64), args[3], args[4]
        )),
        "fgetxattr" => line.push_str(&alloc::format!(
            "{}, name {}, size={}",
            args[0] as i64, strace1_user_str(args[1], 64), args[3]
        )),
        "fsetxattr" => line.push_str(&alloc::format!(
            "{}, name {}, size={}, flags={:#x}",
            args[0] as i64, strace1_user_str(args[1], 64), args[3], args[4]
        )),
        "listxattr" => line.push_str(&alloc::format!("{}, size={}", strace1_user_str(args[0], 96), args[2])),
        "flistxattr" => line.push_str(&alloc::format!("{}, size={}", args[0] as i64, args[2])),
        "close" | "fstat" | "lseek" => line.push_str(&alloc::format!("{}, {:#x}", args[0] as i64, args[1])),
        "fchownat" => line.push_str(&alloc::format!(
            "{}, uid={}, gid={}, flags={:#x}",
            strace1_user_str(args[1], 96), args[2] as i64, args[3] as i64, args[4]
        )),
        "fchmod" => line.push_str(&alloc::format!("{}, mode={:#o}", args[0] as i64, args[1])),
        "fchown" => line.push_str(&alloc::format!("{}, uid={}, gid={}", args[0] as i64, args[1] as i64, args[2] as i64)),
        "setsid" => {}
        "getcwd" => line.push_str(&alloc::format!("size={}", args[1])),
        "ioprio_set" | "setpriority" => line.push_str(&alloc::format!("which={}, who={}, {}", args[0] as i64, args[1] as i64, args[2] as i64)),
        "sched_setparam" => line.push_str(&alloc::format!("pid={}", args[0] as i64)),
        "sched_setscheduler" => line.push_str(&alloc::format!("pid={}, policy={}", args[0] as i64, args[1] as i64)),
        "sched_setaffinity" => line.push_str(&alloc::format!("pid={}, len={}", args[0] as i64, args[1])),
        "personality" => line.push_str(&alloc::format!("{:#x}", args[0])),
        "prctl" => line.push_str(&alloc::format!("option={}, arg2={:#x}, arg3={:#x}", args[0] as i64, args[1], args[2])),
        "seccomp" => line.push_str(&alloc::format!("op={}, flags={:#x}", args[0], args[1])),
        "setresuid" | "setresgid" => line.push_str(&alloc::format!("{}, {}, {}", args[0] as i64, args[1] as i64, args[2] as i64)),
        "setgroups" => line.push_str(&alloc::format!("size={}", args[0])),
        "setuid" | "setgid" | "setfsuid" | "setfsgid" | "fchdir" => line.push_str(&alloc::format!("{}", args[0] as i64)),
        "setrlimit" => line.push_str(&alloc::format!("resource={}", args[0])),
        "prlimit64" => line.push_str(&alloc::format!("pid={}, resource={}", args[0] as i64, args[1])),
        _ if path_arg.is_some() => {
            // single-path calls: (dirfd,) path, then the mode/flags word
            let i = path_arg.unwrap();
            let at_family = matches!(
                name,
                "openat" | "openat2" | "open_tree" | "fspick" | "faccessat" | "faccessat2" | "readlinkat"
                    | "fstatat" | "statx" | "mkdirat" | "mknodat" | "unlinkat" | "fchmodat" | "fchmodat2" | "utimensat"
            );
            line.push_str(&strace1_user_str(args[i], 128));
            if i > 0 && at_family {
                line.push_str(&alloc::format!(", dirfd={}", args[0] as i64));
            }
            match name {
                "openat" | "openat2" | "open_tree" => line.push_str(&alloc::format!(", flags={:#x}", args[2])),
                "mkdirat" | "mknodat" | "fchmodat" => line.push_str(&alloc::format!(", mode={:#o}", args[2])),
                "fchmodat2" => line.push_str(&alloc::format!(", mode={:#o}, flags={:#x}", args[2], args[3])),
                "faccessat" => line.push_str(&alloc::format!(", mode={:#o}", args[2])),
                "faccessat2" => line.push_str(&alloc::format!(", mode={:#o}, flags={:#x}", args[2], args[3])),
                "statx" => line.push_str(&alloc::format!(", flags={:#x}, mask={:#x}", args[2], args[3])),
                "fstatat" | "unlinkat" => line.push_str(&alloc::format!(", flags={:#x}", args[2])),
                "utimensat" => line.push_str(&alloc::format!(", flags={:#x}", args[3])),
                "fspick" => line.push_str(&alloc::format!(", flags={:#x}", args[2])),
                _ => {}
            }
        }
        _ => line.push_str(&alloc::format!("{}", args[0] as i64)),
    }
    line.push_str(&alloc::format!(") = {}", result));
    // Non-PID-1 callers carry their pid and comm so the line can be
    // attributed to the forked sandbox child.
    if crate::process::current_pid() != 1 {
        let comm = crate::sched::current()
            .map(|t| t.comm_str().into_owned())
            .unwrap_or_default();
        line.push_str(&alloc::format!(" [pid={} {}]", crate::process::current_pid(), comm));
    }
    crate::pr_warn!("{}", line);
}


/// System call entry function
///
/// Called by trap.rs, dispatches to specific system call handlers.
/// perf-audit wrapper: whole-syscall wall-time accounting
/// (debug/syscost.rs, cmdline `syscost=1`) around the real dispatcher.
/// Diverging paths (do_exit on exit_group / fatal signals) skip the
/// exit hook, so those calls are undercounted — acceptable for a
/// ranking probe.
/// Whether the per-task LASTSYS latch runs on every syscall (perf:
/// 1 per-CPU load + 3 stores; the reference carries this in
/// thread_info flags that are only set under ptrace/audit). Turned on
/// by taskdump / dfx when a dump is requested; off = zero cost.
static LASTSYS_LATCH_ON: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// 118th ladder-stall hunt: arm the LASTSYS latch from the first syscall
/// when schedtrace is armed (debug hunt boots only — the per-syscall cost
/// is 3 stores, acceptable under dfx) so EVERY parked task's true syscall
/// is visible at dump time. Without this, pid 1 parks BEFORE the first
/// taskdump runs and its row reads lastsys=? — and the ladder break is
/// exactly "which syscall is init's main thread parked in".
pub fn lastsys_latch_arm() {
    LASTSYS_LATCH_ON.store(true, core::sync::atomic::Ordering::Release);
}

pub extern "C" fn syscall_handler(regs: &mut PtRegs) {
    // resume-hunt CURRENT-LIE check (GATE-FREE form): the syscall entry
    // frame was pushed on TSS.rsp0 — the stack of the task the switch-in
    // installed (x86_update_rsp0). The per-CPU current identity was
    // published for the SAME task at the same switch. A divergence at
    // syscall entry = the identity names a FOREIGN task, and every
    // current()-derivation in this syscall (fdtable, pid, files, creds)
    // acts on the foreign task's state: the bench child's result write
    // lands in a foreign pipe (benchmp's write is unchecked) and its
    // parent waits forever — the silent-child-hang chain; the
    // W-EBADF-ROFLAGS face (first read foreign, recheck correct) is its
    // transient leg. The previous form gated on current_pid() — which is
    // the LYING pid itself — so a fully-foreign current() hid from its
    // own detector. The rsp0-task ledger is the truth source: written
    // only by x86_update_rsp0 (the abort branch never reaches it, so
    // aborted switches keep the pair consistent). Zero extra cost beyond
    // two atomic loads per syscall; the report is budget-gated.
    // D-38 (dualslot-elim): the identity is single-sourced in the sched
    // slot — the old arch-slot vs sched-slot legs of the three-way
    // capture are ONE storage now (arch_pid == sched_pid by
    // construction, the desync class unrepresentable). What remains is
    // the REAL check: identity-vs-rsp0-stack-owner, two storages with
    // different writers (the pick path vs the switch path).
    #[cfg(feature = "x86_64")]
    {
        let cpu = crate::arch::cpu_id() as usize;
        let slot_task = crate::arch::x86_64::smp::current_task_ptr_of(cpu);
        let rsp0_task = crate::arch::arch_floor::x86_64::trap::rsp0_task_of(cpu);
        // D-38 anti-torn-read: the identity-vs-rsp0 pair is TWO loads; a
        // preemption + context switch OF THIS CPU between them manufactured
        // a false firing on every kernel (seen on mainline and here: the
        // probe's second load observed the very switch that preempted it —
        // slot 310 at load-1, sched/rsp0 = the switch target at load-2).
        // Re-read the slot: a changed value means the probe straddled a
        // switch — discard the sample. Only a STABLE slot that still
        // disagrees with rsp0 is a reportable lie (steady state: the
        // switch chain completed, pick-time slot publish vs the rsp0
        // install disagree — the real divergence the heal machinery
        // exists to close).
        let slot_task2 = crate::arch::x86_64::smp::current_task_ptr_of(cpu);
        if slot_task2 != slot_task {
            // torn sample: preempted mid-probe, not a lie.
        } else if slot_task2 != rsp0_task && slot_task2 != 0 && rsp0_task != 0 {
            static LIE_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if LIE_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                use crate::console::putchar_no_lock as lieput;
                let mut s = alloc::string::String::new();
                use core::fmt::Write;
                let sp = crate::sched::edges::task_shared(slot_task2 as *mut crate::process::task::Task);
                let rp = crate::sched::edges::task_shared(rsp0_task as *mut crate::process::task::Task);
                // D-38: the identity legs (slot reads) are ONE storage —
                // the report keeps both prints (they are the same value
                // unless the storage moves under the report itself, which
                // is itself diagnostic) against the independent rsp0
                // stack owner (written only by x86_update_rsp0).
                let sched_cur = crate::sched::sched::cpu_state(cpu).current;
                let sched_pid = if sched_cur.is_null() {
                    0
                } else {
                    crate::sched::edges::task_shared(sched_cur).pid()
                };
                let _ = write!(
                    s,
                    "CURRENT-LIE cpu={} arch_pid={} comm='{}' sched_pid={} rsp0_pid={} rsp0_comm='{}' nr={} writer={} writer_task=0x{:x}\n",
                    cpu,
                    sp.pid(),
                    core::str::from_utf8(&*sp.comm()).unwrap_or("?"),
                    sched_pid,
                    rp.pid(),
                    core::str::from_utf8(&*rp.comm()).unwrap_or("?"),
                    syscall_get_nr(regs) as i64,
                    crate::sched::sched::SLOT_WRITER[cpu].load(core::sync::atomic::Ordering::Relaxed),
                    crate::sched::sched::SLOT_WRITER_TASK[cpu].load(core::sync::atomic::Ordering::Relaxed),
                );
                for &c in s.as_bytes() {
                    lieput(c);
                }
            }
        }
    }
    // childhang lane: 1 Hz per-pid ALL-syscall census for the bench-era
    // pids (rux:chbracket-gated) — distinguishes "spinning in kernel
    // round-trips" (deltas ~1M/s) from "pure user-mode spin" (deltas 0).
    {
        static SC_PID: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        static SC_N: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
        static SC_MARK: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
        static SC_LAST: core::sync::atomic::AtomicU64 =
            core::sync::atomic::AtomicU64::new(0);
        static SCP_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        let pid = crate::process::current_pid();
        if (306..320).contains(&pid) {
            if SC_PID.load(core::sync::atomic::Ordering::Relaxed) != pid {
                SC_PID.store(pid, core::sync::atomic::Ordering::Relaxed);
                SC_N.store(0, core::sync::atomic::Ordering::Relaxed);
                // resume-hunt fix: the slot churn between the bench pids
                // (parent select vs child write) left the previous pid's
                // SC_LAST in place; the next boundary printed
                // n - last with n reset to ~1 and last at the previous
                // pid's multi-million total — a u64 subtract overflow
                // that PANICKED the picking CPU mid-syscall (debug
                // build) and produced a synthetic strand of the exact
                // silent-child-hang shape (smoke1, j≈3259). Reset the
                // whole window with the pid.
                SC_LAST.store(0, core::sync::atomic::Ordering::Relaxed);
                SC_MARK.store(0, core::sync::atomic::Ordering::Relaxed);
            }
            let n = SC_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
            let j = crate::drivers::timer::get_jiffies();
            let mark = SC_MARK.load(core::sync::atomic::Ordering::Relaxed);
            if j >= mark + 100 {
                if SC_MARK.swap(j, core::sync::atomic::Ordering::Relaxed) != 0
                    && SCP_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40
                {
                    let last = SC_LAST.swap(n, core::sync::atomic::Ordering::Relaxed);
                    use crate::console::putchar_no_lock as scput;
                    let mut s = alloc::string::String::new();
                    use core::fmt::Write;
                    let _ = write!(
                        s,
                        "SC pid={} j={} total={} delta={} nr={}\n",
                        pid,
                        j,
                        n,
                        n.wrapping_sub(last),
                        syscall_get_nr(regs) as i64
                    );
                    for &c in s.as_bytes() {
                        scput(c);
                    }
                }
            }
        }
    }
    let sc_nr = syscall_get_nr(regs) as usize;
    let sc_t0 = crate::debug::syscost::enter();
    // The raw_syscalls:sys_enter / sys_exit tracepoints, recorded
    // through the generated typed call functions. (gap-net) The six-word
    // argument marshal is guarded by the armed check itself — the typed
    // call's internal check alone still paid the copy on every syscall
    // when tracing was off.
    if crate::trace::EVENT_SYS_ENTER.armed() {
        let trace_args = syscall_get_arguments(regs);
        crate::trace::trace_sys_enter(
            sc_nr as i64,
            trace_args[0],
            trace_args[1],
            trace_args[2],
            trace_args[3],
            trace_args[4],
            trace_args[5],
        );
    }
    syscall_handler_inner(regs);
    // The return value: a0 (riscv64) / rax (x86_64).
    if crate::trace::EVENT_SYS_EXIT.armed() {
        crate::trace::trace_sys_exit(sc_nr as i64, syscall_get_return(regs) as i64);
    }
    // 118th EIO hunt (rux:eiotrace (retired dfx=eiotrace) rides DfxSwitch::EpollTrace): name the
    // EXACT syscall returning -EIO ('init_hisysevent.c:140 Failed to write
    // event ret -5' — the write(2) path logger never fired, so the -5 rides
    // a different syscall). Budgeted direct-console line: nr, args head,
    // pid, comm. Reentrancy-guarded (this is every syscall's exit).
    {
        let rv = syscall_get_return(regs);
        if rv == -5
            && crate::trace::EVENT_EPOLL_DELIVERY.armed()
        {
            crate::syscall::io::syscall_eio_line(sc_nr, syscall_get_arguments(regs));
        }
        // launcher-errno lane: every failing syscall (EAGAIN excluded —
        // the idle-park storm would drown the signal) feeds the
        // per-(nr, errno) census. Two compares when syscost is off.
        if rv < 0 && rv != -11 {
            let sc_args = syscall_get_arguments(regs);
            crate::debug::syscost::note_errno(sc_nr, rv, sc_args[0], sc_args[1]);
        }
    }
    crate::debug::syscost::exit(sc_nr, sc_t0);
    // pa15 recv-family fd census (hilogd.server dual-drain evidence for
    // the ipc lane; fd/flags/ret profile per (comm, nr), zero cost when
    // syscost off). x86_64 native nrs 47=recvmsg 45=recvfrom.
    #[cfg(feature = "x86_64")]
    if sc_nr == 47 || sc_nr == 45 {
        let a = syscall_get_arguments(regs);
        // recvmsg(fd, msg, flags) -> flags at a[2]; recvfrom(fd, buf,
        // len, flags, ...) -> flags at a[3].
        let flags = if sc_nr == 47 { a[2] } else { a[3] } as i32;
        crate::debug::syscost::recv_census(sc_nr, a[0] as usize, flags, regs.rax as i64);
    }
}

fn syscall_handler_inner(regs: &mut PtRegs) {
    let syscall_no = syscall_get_nr(regs);
    let mut args = syscall_get_arguments(regs);

    // LASTSYS latch at the very top — BEFORE the x86_64 legacy early
    // returns (arch_prctl 158, poll 7, select 23, dup2 33, pause 34,
    // epoll_create 213, epoll_wait 232): glibc's epoll_wait() issues the
    // NATIVE 232, so a task parked in an event loop latched under the
    // later entry point showed its PREVIOUS syscall (a prctl!) instead
    // of the epoll_wait it is sleeping in. The raw native number is
    // stored; decode against the x86_64 table.
    // LASTSYS latch: serves taskdump lastsys attribution (parked tasks).
    // Gated by a static AtomicBool (set by taskdump when it runs; zero
    // cost on the fast path when no dump has been requested — saves a
    // per-CPU load + 3 stores per syscall).
    if LASTSYS_LATCH_ON.load(core::sync::atomic::Ordering::Relaxed) {
        let cur = crate::sched::current();
        if let Some(cur) = cur {
            use core::sync::atomic::Ordering::Relaxed;
            cur.last_syscall_nr.store(syscall_no as u32, Relaxed);
            cur.last_syscall_a0.store(args[0], Relaxed);
            cur.last_syscall_a1.store(args[1], Relaxed);
        }
    }

    // x86_64: translate the native number/ABI onto the generic table
    // (identity for same-numbered entries, argument remaps for the
    // legacy no-`at` ABI). Untranslatable numbers report as unknown.
    // x86_64-native syscalls with no asm-generic equivalent.
    #[cfg(feature = "x86_64")]
    if syscall_no == 158 {
        // arch_prctl(2): TLS base (glibc/musl startup requirement).
        let result = crate::arch::process::sys_arch_prctl(args);
        syscall_set_return_value(regs, result);
        return;
    }

    // x86_64 legacy syscalls that have NO asm-generic number — handled
    // BEFORE translate() so they can never collide with the same-numbered
    // generic entry (poll(7) vs lsetxattr(7), select(23) vs dup(23),
    // pause(34) vs mkdirat(34), epoll_create(213) vs readahead(213),
    // epoll_wait(232) vs nothing → ENOSYS). asm-generic libc builds
    // emulate these over ppoll/pselect6/sigsuspend, but x86_64 musl/glibc
    // issue the native numbers (LTP x86-r2 N2 collaterals: poll01 EBADF,
    // pause01 EFAULT-from-mkdirat, epoll_create01, epoll_wait01).
    #[cfg(feature = "x86_64")]
    match syscall_no {
        7 => {
            // poll(fds, nfds, timeout_ms) — handler exists, no generic slot.
            syscall_set_return_value(regs, misc::sys_poll(args));
            return;
        }
        23 => {
            // select(nfds, r, w, e, timeval*) — timeval timeout variant.
            syscall_set_return_value(regs, misc::sys_select(args));
            return;
        }
        33 => {
            // dup2(oldfd, newfd). musl/glibc on x86_64 issue the native
            // NR 33 (on asm-generic archs their libc emulates the equal-fd
            // case over fcntl+dup3 before reaching the kernel — musl
            // dup2.c). Linux dup2 semantics: oldfd == newfd returns newfd
            // if it is open, else EBADF; dup3() itself would EINVAL.
            let result = if args[0] == args[1] {
                let probe = io::sys_fcntl([args[0], 1 /* F_GETFD */, 0, 0, 0, 0]);
                if probe < 0 {
                    probe // -EBADF from the lookup itself
                } else {
                    args[0] as i64
                }
            } else {
                io::sys_dup3([args[0], args[1], 0, 0, 0, 0])
            };
            syscall_set_return_value(regs, result);
            return;
        }
        37 => {
            // alarm(seconds) — one-shot ITIMER_REAL, returns the previous
            // remaining seconds (rounded up). No asm-generic number;
            // untranslated, 37 fell through to generic 37 = linkat and
            // every glibc alarm() caller parsed a linkat errno as the
            // return value (LTP alarm02/03/05/06/07 family).
            syscall_set_return_value(regs, time::sys_alarm(args));
            return;
        }
        78 => {
            // getdents(fd, buf, count) — legacy record layout (name at
            // 18, d_type at 18+nlen+1). No asm-generic number (generic
            // libcs use getdents64); untranslated, 78 fell through to
            // generic 78 = readlinkat.
            syscall_set_return_value(regs, file::sys_getdents(args));
            return;
        }
        34 => {
            // pause(): sleep until a signal; always -EINTR.
            syscall_set_return_value(regs, signal::sys_pause(args));
            return;
        }
        131 => {
            // sigaltstack(ss, old_ss) — x86_64 native number. Unhandled,
            // it fell through to the generic table where 131 is tgkill
            // and the (ptr, ptr) arguments were parsed as a kill triple.
            syscall_set_return_value(regs, signal::sys_sigaltstack(args));
            return;
        }
        132 => {
            // utime(path, utimbuf*) — legacy x86_64 ABI (no asm-generic
            // number). Unhandled, 132 fell through to the generic table
            // where 132 is SIGALTSTACK, so every utime(2) caller silently
            // no-op'd (LTP utime01: stamps read back 0, not the set
            // values).
            syscall_set_return_value(regs, file::sys_utime(args));
            return;
        }
        139 => {
            // sysfs(2): query the registered filesystem list. No
            // asm-generic number (riscv64/aarch64 never issue it);
            // untranslated, 139 would hit the generic table's
            // rt_sigreturn and pop a garbage signal frame (LTP
            // sysfs01..05 "Test killed by SIGSEGV").
            syscall_set_return_value(regs, file::sys_sysfs(args));
            return;
        }
        213 => {
            // epoll_create(size): Linux rejects size <= 0 with EINVAL.
            let result = if (args[0] as i64) <= 0 {
                -(errno::EINVAL as i64)
            } else {
                misc::sys_epoll_create(args)
            };
            syscall_set_return_value(regs, result);
            return;
        }
        235 => {
            // utimes(path, timeval[2]) — microsecond utime(2), no
            // asm-generic number. Untranslated, 235 fell through to
            // generic 235 = mbind; glibc's utimes() on x86_64 issues
            // the native number (LTP utimes01 on x86).
            syscall_set_return_value(regs, file::sys_utimes(args));
            return;
        }
        261 => {
            // futimesat(dirfd, path, timeval[2]) — no asm-generic
            // number. Untranslated, 261 fell through to generic 261 =
            // prlimit64, whose EINVAL was read as the test outcome by
            // LTP futimesat01 on every x86 run.
            syscall_set_return_value(regs, file::sys_futimesat_native(args));
            return;
        }
        232 => {
            // epoll_wait(epfd, events, maxevents, timeout_ms) — handler
            // exists, no generic slot (generic uses epoll_pwait).
            syscall_set_return_value(regs, misc::sys_epoll_wait(args));
            return;
        }
        172 => {
            // iopl(2) — x86_64 native, no asm-generic number. Contract
            // surface (CAP_SYS_RAWIO + level 0..=3): user mode has no
            // IOPL to switch. Unhandled, 172 hit generic getpid and LTP
            // iopl01 read the pid as the return value — first a fake
            // PASS, then ENOSYS after the native-table sweep (a1dce23b7).
            syscall_set_return_value(regs, crate::arch::process::sys_iopl(args));
            return;
        }
        173 => {
            // ioperm(2) — x86_64 native, same story (generic 173 is
            // getppid). Contract surface: CAP_SYS_RAWIO gate + the
            // 0..0x10000 port-space range check.
            syscall_set_return_value(regs, crate::arch::process::sys_ioperm(args));
            return;
        }
        _ => {}
    }

    #[cfg(feature = "x86_64")]
    let syscall_no = match crate::syscall::x86_compat::translate(syscall_no as u64, &args) {
        Some((generic_nr, generic_args)) => {
            args = generic_args;
            generic_nr as i64
        }
        // A hole in the reference's own x86_64 table: ENOSYS, never the
        // same-numbered generic syscall (x86 156 _sysctl vs generic
        // getsid — LTP sysctl01/03/04 read ESRCH instead of ENOSYS).
        // Routed to the unmapped-number arm below, which answers ENOSYS.
        None if crate::syscall::x86_compat::native_enosys_hole(syscall_no as u64) => {
            u64::MAX as i64
        }
        None => syscall_no as i64,
    };

    // FORENSIC ring ENTRY record (ret sentinel = in-flight): a task
    // parked INSIDE a syscall (epoll_wait/binder ioctl/futex/read on a
    // slow fd) never reaches the exit-side record below, so the exit-only
    // ring showed its last COMPLETED call instead of the blocking one.
    // Also latched into the task itself (last_syscall_*) — the ring is
    // only 2048 entries, so a parked waiter's record is overwritten
    // within milliseconds under system-wide traffic; the taskdump's
    // lastsys= field reads the per-task latch.
    // (perf-syscall lane) Both the ring record and this SECOND latch
    // (post-translate numbers) are hunt instrumentation — 12 atomics
    // per syscall — and now sit behind rux:sysforensic (retired dfx=sysforensic). The
    // pre-translate latch above stays always-on: it is what makes a
    // parked task's taskdump show the syscall it is parked IN, and it
    // costs 3 stores.
    if crate::trace::EVENT_SYSFORENSIC.armed() {
        SYSCALL_RING[SYSCALL_CURSOR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % SYSCALL_RING.len()]
            .record(crate::process::current_pid(), syscall_no as u32, args[0], args[1], u64::MAX);
        if let Some(cur) = crate::sched::current() {
            use core::sync::atomic::Ordering::Relaxed;
            cur.last_syscall_nr.store(syscall_no as u32, Relaxed);
            cur.last_syscall_a0.store(args[0], Relaxed);
            cur.last_syscall_a1.store(args[1], Relaxed);
        }
    }

    // Dispatch based on system call number (sorted by number).
    // unknown_nr: set by the unmapped-number arm below so the
    // dispatch-tail ENOSYS-TRACE can exclude numbers that already
    // carry their own attribution (the keyctl budget lesson).
    let mut unknown_nr = false;
    let result: i64 = match syscall_no as u32 {
        // ==================== Linux AIO (NR 0-4) ====================
        0 => memory::sys_io_setup(args),       // io_setup
        1 => memory::sys_io_destroy(args),     // io_destroy
        2 => memory::sys_io_submit(args),      // io_submit
        3 => memory::sys_io_cancel(args),      // io_cancel
        4 => memory::sys_io_getevents(args),   // io_getevents

        // ==================== Extended Attributes (NR 5-16) ====================
        5 => file::sys_setxattr(args),         // setxattr
        6 => file::sys_lsetxattr(args),        // lsetxattr
        7 => file::sys_fsetxattr(args),        // fsetxattr
        8 => file::sys_getxattr(args),         // getxattr
        9 => file::sys_lgetxattr(args),        // lgetxattr
        10 => file::sys_fgetxattr(args),       // fgetxattr
        11 => file::sys_listxattr(args),       // listxattr
        12 => file::sys_llistxattr(args),      // llistxattr
        13 => file::sys_flistxattr(args),      // flistxattr
        14 => file::sys_removexattr(args),     // removexattr
        15 => file::sys_lremovexattr(args),    // lremovexattr
        16 => file::sys_fremovexattr(args),    // fremovexattr

        // ==================== File Operations ====================
        17 => file::sys_getcwd(args),
        18 => time::sys_lookup_dcookie(args),  // lookup_dcookie
        19 => misc::sys_eventfd2(args),        // eventfd2
        20 => misc::sys_epoll_create1(args),   // epoll_create1 (flags!
        // LTP round 3: NR 20 used to land on sys_epoll_create, silently
        // dropping EPOLL_CLOEXEC — epoll_create1_01's F_GETFD check failed)
        21 => misc::sys_epoll_ctl(args),       // epoll_ctl
        22 => misc::sys_epoll_pwait(args),     // epoll_pwait
        26 => misc::sys_inotify_init1(args),   // inotify_init1
        27 => misc::sys_inotify_add_watch(args), // inotify_add_watch
        28 => misc::sys_inotify_rm_watch(args),  // inotify_rm_watch
        23 => io::sys_dup(args),               // dup
        24 => io::sys_dup3(args),              // dup3
        25 => io::sys_fcntl(args),             // fcntl
        29 => io::sys_ioctl(args),             // ioctl
        30 => process::sys_ioprio_set(args),   // ioprio_set
        31 => process::sys_ioprio_get(args),   // ioprio_get
        32 => io::sys_flock(args),             // flock
        33 => file::sys_mknodat(args),         // mknodat
        34 => file::sys_mkdirat(args),         // mkdirat
        35 => file::sys_unlinkat(args),        // unlinkat
        36 => file::sys_symlinkat(args),       // symlinkat
        37 => file::sys_linkat(args),          // linkat
        38 => file::sys_renameat(args),        // renameat
        39 => file::sys_umount(args),          // umount2
        40 => file::sys_mount(args),           // mount
        41 => process::sys_pivot_root(args),   // pivot_root
        42 => time::sys_nfsservctl(args),      // nfsservctl
        43 => file::sys_statfs(args),          // statfs
        44 => file::sys_fstatfs(args),         // fstatfs
        45 => file::sys_truncate(args),        // truncate
        46 => file::sys_ftruncate(args),       // ftruncate
        47 => file::sys_fallocate(args),       // fallocate
        48 => file::sys_faccessat(args),       // faccessat
        49 => file::sys_chdir(args),           // chdir
        50 => file::sys_fchdir(args),          // fchdir
        51 => file::sys_chroot(args),          // chroot
        52 => file::sys_fchmod(args),          // fchmod
        53 => file::sys_fchmodat(args),        // fchmodat
        54 => file::sys_fchownat(args),        // fchownat
        55 => file::sys_fchown(args),          // fchown
        56 => file::sys_openat(args),          // openat
        57 => file::sys_close(args),           // close
        58 => file::sys_vhangup(args),         // vhangup
        59 => io::sys_pipe2(args),             // pipe2
        60 => process::sys_quotactl(args),     // quotactl
        61 => file::sys_getdents64(args),      // getdents64
        62 => file::sys_lseek(args),           // lseek
        63 => io::sys_read(args),              // read
        64 => io::sys_write(args),             // write
        65 => io::sys_readv(args),             // readv
        66 => io::sys_writev(args),            // writev
        67 => io::sys_pread64(args),           // pread64
        68 => io::sys_pwrite64(args),          // pwrite64
        69 => io::sys_preadv(args),            // preadv
        70 => io::sys_pwritev(args),           // pwritev
        71 => io::sys_sendfile(args),          // sendfile
        72 => misc::sys_pselect6(args),        // pselect6
        73 => misc::sys_ppoll(args),           // ppoll
        74 => signal::sys_signalfd4(args),     // signalfd4
        75 => io::sys_vmsplice(args),          // vmsplice
        76 => io::sys_splice(args),            // splice
        77 => io::sys_tee(args),               // tee
        78 => file::sys_readlinkat(args),      // readlinkat
        79 => file::sys_fstatat(args),         // fstatat
        80 => file::sys_fstat(args),           // fstat
        81 => file::sys_sync(args),            // sync
        82 => file::sys_fsync(args),           // fsync
        83 => file::sys_fdatasync(args),       // fdatasync
        84 => file::sys_sync_file_range(args), // sync_file_range
        85 => misc::sys_timerfd_create(args),  // timerfd_create
        86 => misc::sys_timerfd_settime(args), // timerfd_settime
        87 => misc::sys_timerfd_gettime(args), // timerfd_gettime
        88 => file::sys_futimesat(args),       // utimensat
        89 => file::sys_acct(args),            // acct

        // ==================== Process Operations ====================
        90 => process::sys_capget(args),       // capget
        91 => process::sys_capset(args),       // capset
        92 => process::sys_personality(args),  // personality
        93 => process::sys_exit(args),         // exit (calling thread only)
        94 => process::sys_exit_group(args),   // exit_group (whole thread group)
        95 => process::sys_waitid(args),       // waitid
        96 => process::sys_set_tid_address(args),
        97 => process::sys_unshare(args),      // unshare
        98 => sched::sys_futex(args),          // futex
        99 => process::sys_set_robust_list(args),
        100 => time::sys_get_robust_list(args), // get_robust_list
        101 => time::sys_nanosleep(args),      // nanosleep
        102 => time::sys_getitimer(args),      // getitimer
        103 => time::sys_setitimer(args),      // setitimer
        104 => process::sys_kexec_load(args),  // kexec_load
        105 => process::sys_init_module(args), // init_module
        106 => process::sys_delete_module(args), // delete_module
        107 => time::sys_timer_create(args),   // timer_create
        108 => time::sys_timer_gettime(args),  // timer_gettime
        109 => time::sys_timer_getoverrun(args), // timer_getoverrun
        110 => time::sys_timer_settime(args),  // timer_settime
        111 => time::sys_timer_delete(args),   // timer_delete
        112 => time::sys_clock_settime(args),  // clock_settime
        113 => time::sys_clock_gettime(args),  // clock_gettime
        114 => time::sys_clock_getres(args),   // clock_getres
        115 => time::sys_clock_nanosleep(args),// clock_nanosleep
        116 => crate::printk::sys_syslog(args),  // syslog
        117 => crate::process::ptrace::sys_ptrace(args), // ptrace
        118 => sched::sys_sched_setparam(args),// sched_setparam
        119 => sched::sys_sched_setscheduler(args), // sched_setscheduler
        120 => sched::sys_sched_getscheduler(args), // sched_getscheduler
        121 => sched::sys_sched_getparam(args),    // sched_getparam
        122 => sched::sys_sched_setaffinity(args), // sched_setaffinity
        123 => sched::sys_sched_getaffinity(args), // sched_getaffinity
        124 => sched::sys_sched_yield(args),   // sched_yield
        125 => sched::sys_sched_get_priority_max(args), // sched_get_priority_max
        126 => sched::sys_sched_get_priority_min(args), // sched_get_priority_min
        127 => sched::sys_sched_rr_get_interval(args), // sched_rr_get_interval
        128 => signal::sys_restart_syscall(args), // restart_syscall
        129 => process::sys_kill(args),        // kill
        130 => signal::sys_tkill(args),        // tkill
        131 => process::sys_tgkill(args),      // tgkill
        132 => signal::sys_sigaltstack(args),  // sigaltstack
        133 => signal::sys_rt_sigsuspend(args), // rt_sigsuspend (Linux NR 133)
        134 => signal::sys_rt_sigaction(args), // rt_sigaction (Linux NR 134)
        135 => signal::sys_rt_sigprocmask(args),// rt_sigprocmask
        136 => signal::sys_sigpending(args),   // rt_sigpending (Linux NR 136)
        137 => process::sys_rt_sigtimedwait(args), // rt_sigtimedwait
        138 => process::sys_rt_sigqueueinfo(args), // rt_sigqueueinfo
        139 => signal::sys_rt_sigreturn(regs), // rt_sigreturn
        140 => sched::sys_setpriority(args),   // setpriority (R7-4: was swapped)
        141 => sched::sys_getpriority(args),   // getpriority
        142 => process::sys_reboot(args),      // reboot
        143 => process::sys_setregid(args),    // setregid
        144 => process::sys_setgid(args),      // setgid
        145 => process::sys_setreuid(args),    // setreuid
        146 => process::sys_setuid(args),      // setuid
        147 => process::sys_setresuid(args),   // setresuid
        148 => process::sys_getresuid(args),   // getresuid
        149 => process::sys_setresgid(args),   // setresgid
        150 => process::sys_getresgid(args),   // getresgid
        151 => process::sys_setfsuid(args),    // setfsuid
        152 => process::sys_setfsgid(args),    // setfsgid
        153 => process::sys_times(args),       // times
        154 => process::sys_setpgid(args),     // setpgid
        155 => process::sys_getpgid(args),     // getpgid
        156 => process::sys_getsid(args),      // getsid
        157 => process::sys_setsid(args),      // setsid
        158 => process::sys_getgroups(args),   // getgroups
        159 => process::sys_setgroups(args),   // setgroups
        160 => process::sys_uname(args),       // newuname
        161 => process::sys_sethostname(args), // sethostname
        162 => process::sys_setdomainname(args), // setdomainname
        163 => process::sys_getrlimit(args),   // getrlimit
        164 => process::sys_setrlimit(args),   // setrlimit
        165 => process::sys_getrusage(args),   // getrusage
        166 => file::sys_umask(args),          // umask
        167 => process::sys_prctl(args),       // prctl
        168 => process::sys_getcpu(args),      // getcpu
        169 => time::sys_gettimeofday(args),   // gettimeofday
        // 1180: internal slot for time(2) — the asm-generic ABI has no
        // time(2) (riscv64 glibc derives it from clock_gettime); x86_64
        // glibc calls SYS_time directly when no vDSO is provided, so
        // x86_compat translates NR 201 here. Return value = seconds.
        1180 => time::sys_time(args),
        170 => time::sys_settimeofday(args),   // settimeofday
        171 => time::sys_adjtimex(args),       // adjtimex
        172 => process::sys_getpid(args),      // getpid
        173 => process::sys_getppid(args),     // getppid
        174 => process::sys_getuid(args),      // getuid
        175 => process::sys_geteuid(args),     // geteuid
        176 => process::sys_getgid(args),      // getgid
        177 => process::sys_getegid(args),     // getegid
        178 => process::sys_gettid(args),      // gettid
        179 => process::sys_sysinfo(args),     // sysinfo

        // ==================== IPC Operations ====================
        // NR 180-185: POSIX MQ
        180 => crate::ipc::posix_mq::sys_mq_open(args),       // mq_open
        181 => crate::ipc::posix_mq::sys_mq_unlink(args),     // mq_unlink
        182 => crate::ipc::posix_mq::sys_mq_timedsend(args),  // mq_timedsend
        183 => crate::ipc::posix_mq::sys_mq_timedreceive(args), // mq_timedreceive
        184 => crate::ipc::posix_mq::sys_mq_notify(args),     // mq_notify
        185 => crate::ipc::posix_mq::sys_mq_getsetattr(args), // mq_getsetattr
        // NR 186-189: System V msg
        186 => crate::ipc::sysv_msg::sys_msgget(args),       // msgget
        187 => crate::ipc::sysv_msg::sys_msgctl(args),       // msgctl
        188 => crate::ipc::sysv_msg::sys_msgrcv(args),       // msgrcv
        189 => crate::ipc::sysv_msg::sys_msgsnd(args),       // msgsnd
        // NR 190-193: System V sem
        190 => crate::ipc::sysv_sem::sys_semget(args),       // semget
        191 => crate::ipc::sysv_sem::sys_semctl(args),       // semctl
        192 => crate::ipc::sysv_sem::sys_semtimedop(args),   // semtimedop
        193 => crate::ipc::sysv_sem::sys_semop(args),        // semop
        // NR 194-197: System V shm
        194 => crate::ipc::sysv_shm::sys_shmget(args),       // shmget
        195 => crate::ipc::sysv_shm::sys_shmctl(args),       // shmctl
        196 => crate::ipc::sysv_shm::sys_shmat(args),        // shmat
        197 => crate::ipc::sysv_shm::sys_shmdt(args),        // shmdt

        // ==================== Network Operations ====================
        198 => network::sys_socket(args),      // socket
        199 => network::sys_socketpair(args),  // socketpair
        200 => network::sys_bind(args),        // bind
        201 => network::sys_listen(args),      // listen
        202 => network::sys_accept(args),      // accept
        203 => network::sys_connect(args),     // connect
        204 => network::sys_getsockname(args), // getsockname
        205 => network::sys_getpeername(args), // getpeername
        206 => network::sys_sendto(args),      // sendto
        207 => network::sys_recvfrom(args),    // recvfrom
        208 => network::sys_setsockopt(args),  // setsockopt
        209 => network::sys_getsockopt(args),  // getsockopt
        210 => network::sys_shutdown(args),    // shutdown
        211 => network::sys_sendmsg(args),     // sendmsg
        212 => network::sys_recvmsg(args),     // recvmsg
        243 => network::sys_recvmmsg(args),    // recvmmsg
        242 => network::sys_accept4(args),     // accept4

        // ==================== Memory Operations ====================
        213 => file::sys_readahead(args),      // readahead
        214 => memory::sys_brk(args),          // brk
        215 => memory::sys_munmap(args),       // munmap
        216 => memory::sys_mremap(args),       // mremap
        // ==================== Key retention (asm-generic 217-219) ====================
        // x86_64 natives 248/249/250 arrive translated in x86_compat.
        217 => crate::ipc::keys::sys_add_key(args),     // add_key
        218 => crate::ipc::keys::sys_request_key(args), // request_key
        219 => crate::ipc::keys::sys_keyctl(args),      // keyctl
        222 => memory::sys_mmap(args),         // mmap
        223 => memory::sys_fadvise64(args),    // fadvise64
        224 => file::sys_swapon(args),         // swapon
        225 => file::sys_swapoff(args),        // swapoff
        226 => memory::sys_mprotect(args),     // mprotect
        227 => memory::sys_msync(args),        // msync
        228 => memory::sys_mlock(args),        // mlock
        229 => memory::sys_munlock(args),      // munlock
        230 => memory::sys_mlockall(args),     // mlockall
        231 => memory::sys_munlockall(args),   // munlockall
        232 => memory::sys_mincore(args),      // mincore
        233 => memory::sys_madvise(args),      // madvise
        234 => memory::sys_remap_file_pages(args), // remap_file_pages
        235 => memory::sys_mbind(args),        // mbind
        236 => memory::sys_get_mempolicy(args), // get_mempolicy
        237 => memory::sys_set_mempolicy(args), // set_mempolicy
        238 => memory::sys_migrate_pages(args), // migrate_pages
        239 => memory::sys_move_pages(args),   // move_pages
        240 => process::sys_rt_tgsigqueueinfo(args), // rt_tgsigqueueinfo (asm-generic 240)
        241 => process::sys_perf_event_open(args),   // perf_event_open (asm-generic 241)

        // ==================== Process Operations (cont.) ====================
        220 => process::sys_clone(args),       // clone
        221 => process::sys_execve(args),      // execve
        260 => process::sys_wait4(args),       // wait4
        261 => process::sys_prlimit64(args),   // prlimit64
        268 => process::sys_setns(args),       // setns

        // ==================== RISC-V Specific ====================
        258 => process::sys_riscv_hwprobe(args), // riscv_hwprobe
        259 => process::sys_riscv_flush_icache(args), // riscv_flush_icache
        267 => process::sys_syncfs(args),      // syncfs

        // ==================== Scheduler Extended ====================
        274 => sched::sys_sched_setattr(args), // sched_setattr (Linux NR 274)
        275 => sched::sys_sched_getattr(args), // sched_getattr (Linux NR 275)

        // ==================== File Handle / Copy ====================
        264 => file::sys_name_to_handle_at(args), // name_to_handle_at
        265 => file::sys_open_by_handle_at(args), // open_by_handle_at
        266 => time::sys_clock_adjtime(args),  // clock_adjtime
        269 => network::sys_sendmmsg(args),    // sendmmsg
        270 => process::sys_process_vm_readv(args), // process_vm_readv
        271 => process::sys_process_vm_writev(args), // process_vm_writev
        272 => process::sys_kcmp(args),        // kcmp
        273 => process::sys_finit_module(args), // finit_module

        // ==================== Select/Poll/Epoll ====================
        276 => file::sys_renameat2(args),      // renameat2
        277 => process::sys_seccomp(args),     // seccomp
        278 => misc::sys_getrandom(args),      // getrandom
        279 => process::sys_memfd_create(args), // memfd_create
        280 => crate::bpf::sys_bpf(args),     // bpf
        281 => process::sys_execveat(args),    // execveat
        282 => process::sys_userfaultfd(args), // userfaultfd
        283 => process::sys_membarrier(args),  // membarrier
        284 => memory::sys_mlock2(args),       // mlock2
        285 => file::sys_copy_file_range(args), // copy_file_range
        286 => file::sys_preadv2(args),        // preadv2
        287 => file::sys_pwritev2(args),       // pwritev2
        288 => memory::sys_pkey_mprotect(args), // pkey_mprotect
        289 => memory::sys_pkey_alloc(args),   // pkey_alloc
        290 => memory::sys_pkey_free(args),    // pkey_free
        292 => memory::sys_io_pgetevents(args), // io_pgetevents
        293 => time::sys_rseq(args),           // rseq
        294 => process::sys_kexec_file_load(args), // kexec_file_load

        // ==================== Fanotify ====================
        262 => time::sys_fanotify_init(args),  // fanotify_init
        263 => time::sys_fanotify_mark(args),  // fanotify_mark

        // ==================== Others ====================
        291 => file::sys_statx(args),          // statx
        437 => file::sys_openat2(args),        // openat2

        // ==================== _time64 variants (NR 403-423) ====================
        403 => time::sys_clock_gettime64(args),    // clock_gettime64
        404 => time::sys_clock_settime64(args),    // clock_settime64
        405 => time::sys_clock_adjtime64(args),    // clock_adjtime64
        406 => time::sys_clock_getres_time64(args), // clock_getres_time64
        407 => time::sys_clock_nanosleep_time64(args), // clock_nanosleep_time64
        408 => time::sys_timer_gettime64(args),   // timer_gettime64
        409 => time::sys_timer_settime64(args),   // timer_settime64
        410 => time::sys_timerfd_gettime64(args), // timerfd_gettime64
        411 => time::sys_timerfd_settime64(args), // timerfd_settime64
        412 => time::sys_utimensat_time64(args),  // utimensat_time64
        413 => time::sys_pselect6_time64(args),  // pselect6_time64
        414 => time::sys_ppoll_time64(args),     // ppoll_time64
        416 => time::sys_io_pgetevents_time64(args), // io_pgetevents_time64
        417 => time::sys_recvmmsg_time64(args),  // recvmmsg_time64
        418 => crate::ipc::posix_mq::sys_mq_timedsend(args),  // mq_timedsend_time64
        419 => crate::ipc::posix_mq::sys_mq_timedreceive(args), // mq_timedreceive_time64
        420 => crate::ipc::sysv_sem::sys_semtimedop(args),  // semtimedop_time64
        421 => time::sys_rt_sigtimedwait_time64(args), // rt_sigtimedwait_time64
        422 => time::sys_futex_time64(args),    // futex_time64
        423 => time::sys_sched_rr_get_interval_time64(args), // sched_rr_get_interval_time64

        // ==================== Latest Kernel Features (NR 424-470) ====================
        424 => process::sys_pidfd_send_signal(args), // pidfd_send_signal
        425 => process::sys_io_uring_setup(args),   // io_uring_setup
        426 => process::sys_io_uring_enter(args),   // io_uring_enter
        427 => process::sys_io_uring_register(args), // io_uring_register
        428 => file::sys_open_tree(args),       // open_tree
        429 => file::sys_move_mount_tap(args),  // move_mount (ub2404 ns bring-up: failures on serial)
        430 => file::sys_fsopen(args),         // fsopen
        431 => file::sys_fsconfig(args),       // fsconfig
        432 => file::sys_fsmount(args),        // fsmount
        433 => file::sys_fspick(args),         // fspick
        434 => process::sys_pidfd_open(args),   // pidfd_open
        435 => process::sys_clone3(args),       // clone3
        436 => process::sys_close_range(args),  // close_range
        438 => process::sys_pidfd_getfd(args),  // pidfd_getfd
        439 => process::sys_faccessat2(args),  // faccessat2
        440 => process::sys_process_madvise(args), // process_madvise
        441 => file::sys_epoll_pwait2(args),   // epoll_pwait2
        442 => file::sys_mount_setattr_tap(args), // mount_setattr (ub2404 ns bring-up: failures on serial)
        443 => file::sys_quotactl_fd(args),   // quotactl_fd
        444 => file::sys_landlock_create_ruleset(args), // landlock_create_ruleset
        445 => file::sys_landlock_add_rule(args), // landlock_add_rule
        446 => file::sys_landlock_restrict_self(args), // landlock_restrict_self
        447 => process::sys_memfd_secret(args), // memfd_secret
        448 => process::sys_process_mrelease(args), // process_mrelease
        449 => file::sys_futex_waitv(args),     // futex_waitv
        450 => memory::sys_set_mempolicy_home_node(args), // set_mempolicy_home_node
        451 => file::sys_cachestat(args),       // cachestat
        452 => file::sys_fchmodat2(args),       // fchmodat2
        453 => file::sys_map_shadow_stack(args), // map_shadow_stack
        454 => file::sys_futex_wake(args),      // futex_wake
        455 => file::sys_futex_wait(args),      // futex_wait
        456 => file::sys_futex_requeue(args),   // futex_requeue
        457 => file::sys_statmount(args),       // statmount
        458 => file::sys_listmount(args),       // listmount
        459 => file::sys_lsm_get_self_attr(args), // lsm_get_self_attr
        460 => file::sys_lsm_set_self_attr(args), // lsm_set_self_attr
        461 => file::sys_lsm_list_modules(args), // lsm_list_modules
        462 => file::sys_mseal(args),          // mseal
        463 => file::sys_setxattrat(args),      // setxattrat
        464 => file::sys_getxattrat(args),      // getxattrat
        465 => file::sys_listxattrat(args),     // listxattrat
        466 => file::sys_removexattrat(args),   // removexattrat
        467 => file::sys_open_tree_attr(args),  // open_tree_attr
        468 => file::sys_file_getattr(args),    // file_getattr
        469 => file::sys_file_setattr(args),    // file_setattr
        470 => file::sys_listns(args),         // listns

        // ==================== Unimplemented System Calls ====================
        _ => {
            unknown_nr = true;
            // Budgeted PER-NR (8 lines each, 16 distinct numbers, 400
            // lines total), WITH the caller's pid+comm. The keyctl
            // lesson (ub2404-gaps): native 250 landed here 57x/boot
            // from systemd's per-service KeyringMode=private session
            // join — unbudgeted it flooded the console, and its volume
            // ate the dispatch-tail ENOSYS-TRACE budget before
            // journald's write-path ENOSYS ever printed; without the
            // comm the line could not be attributed to any caller.
            use core::sync::atomic::Ordering::Relaxed;
            static UNK_NR: [core::sync::atomic::AtomicU32; 16] =
                [const { core::sync::atomic::AtomicU32::new(0) }; 16];
            static UNK_N: [core::sync::atomic::AtomicUsize; 16] =
                [const { core::sync::atomic::AtomicUsize::new(0) }; 16];
            static UNK_TOTAL: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let mut slot = 16;
            for i in 0..16 {
                let s = UNK_NR[i].load(Relaxed);
                if s == syscall_no as u32 {
                    slot = i;
                    break;
                }
                if s == 0
                    && UNK_NR[i]
                        .compare_exchange(0, syscall_no as u32, Relaxed, Relaxed)
                        .is_ok()
                {
                    slot = i;
                    break;
                }
            }
            let budget_ok = slot < 16
                && UNK_N[slot].fetch_add(1, Relaxed) < 8
                && UNK_TOTAL.fetch_add(1, Relaxed) < 400;
            if budget_ok {
                let comm = match crate::sched::current() {
                    Some(t) => {
                        // SAFETY: sched::current() returns the running task;
                        // comm_str is the lossy NUL-aware decoder.
                        t.comm_str()
                    }
                    None => alloc::borrow::Cow::Borrowed("?"),
                };
                crate::println!(
                    "syscall: unknown syscall {} (args: {:#x}, {:#x}, {:#x}) pid={} comm={}",
                    syscall_no, args[0], args[1], args[2],
                    crate::process::current_pid(),
                    comm
                );
            }
            -(errno::ENOSYS as i64)
        }
    };


    // STRACE1 (loader hunts, rux:strace1 (retired dfx=strace1)): one line per
    // traced syscall of PID 1, with the pathname decoded for path-taking
    // calls. musl ld.so's "Error loading shared library" carries no errno —
    // this turns that into "which step failed" (search-open, fstat, mmap,
    // header read). The table and the line format live in strace1_entry /
    // strace1_line; this decides WHO is traced.
    //
    // The mount / namespace family is traced for EVERY caller: PID 1 forks
    // a child that assembles each service's sandbox (StateDirectory=,
    // ProtectSystem=, PrivateDevices= ...) with these calls and _exit()s
    // with 226/NAMESPACE or 238/STATE_DIRECTORY on the first refusal —
    // a non-PID-1 process whose last calls were invisible to the PID-1
    // filter. Cold path: a few dozen calls per service start.
    let ns_family = matches!(
        syscall_no,
        40 | 39 | 51 | 41 | 97 | 268 | 428 | 429 | 430 | 431 | 432 | 433 | 437 | 442 | 436
    );
    // Every table entry of PID 1's spawn child: the fork that assembles a
    // service's sandbox and either execs it or _exit()s with a 2xx status.
    // systemd names it: exec_child() renames the fork to "(<last 8 chars of
    // the executable's basename>)" (rename_process_from_path) before any
    // of the setup runs, and a successful execve replaces the name. So: a
    // thread-group leader, forked by PID 1, whose comm is a parenthesized
    // name of at most 10 chars. PID 1's own worker threads share the
    // "(sd-executor)"-style naming and are the hottest tasks in the
    // system; daemons fork long-lived helpers under their own pre-exec
    // name, which the ppid test drops. (The earlier comm test compared the
    // wrong slice and never matched, which hid the whole directory family.)
    let spawn_child = crate::sched::current()
        .map(|t| {
            let c = t.comm();
            let n = c.iter().position(|&b| b == 0).unwrap_or(c.len());
            t.ppid() == 1
                && t.tgid() == t.pid()
                && (2..=10).contains(&n)
                && c[0] == b'('
                && c[n - 1] == b')'
        })
        .unwrap_or(false);
    if crate::trace::EVENT_STRACE1.armed()
        && (crate::process::current_pid() == 1 || ns_family || spawn_child)
    {
        strace1_line(syscall_no as u32, &args, result);
    }

    syscall_set_return_value(regs, result);

    // STEPTRACE (rux:steptrace (retired dfx=steptrace)): one line per syscall return. Left
    // ungated this flooded the emulated UART (2.7GB per OH boot) and the
    // printing alone slowed services enough to lose races — see the
    // switch catalog note in debug/switches.rs.
    if crate::trace::EVENT_STEPTRACE.armed() {
        crate::pr_debug!("syscall: pid={}, nr={}, ret={:#x} ({})",
            crate::process::current_pid(), syscall_no, result,
            if result < 0 { "error" } else { "ok" });
    }

    // 50th (crash-storm hunt): latch first-execve (failed-spawn
    // forensics — see Task::did_exec and the do_exit printer). One
    // integer compare on the exec numbers only.
    if syscall_no == 59 || syscall_no == 322 {
        if let Some(cur) = crate::sched::current() {
            cur.did_exec.store(true, core::sync::atomic::Ordering::Relaxed);
        }
    }

    // 50th (crash-storm hunt): per-task ring of address-space edits for
    // the USEGV forensics (see Task::mm_ops for the encoding and the
    // mallocng hole-write family it adjudicates). mmap(9)/mprotect(10)/
    // munmap(11)/brk(12)/mremap(25)/madvise(28) — same numbers on every
    // 64-bit arch we ship (asm-generic table). madvise joined the ring
    // in the hp89 hunt (op 6): MADV_DONTNEED/FREE/REMOVE zap live PTEs
    // by design, so a covering DONTNEED is the userspace-owned face of
    // the zeroed-mallocng-metadata signature and must be visible at #GP
    // time. Also ungated by design: a handful of Relaxed atomics on six
    // syscalls; the fault printer must see these on quiet boots.
    match syscall_no {
        9 | 10 | 11 | 12 | 25 | 28 => {
            if let Some(cur) = crate::sched::current() {
                use core::sync::atomic::Ordering::Relaxed;
                let op: u64 = match syscall_no {
                    9 => 1,
                    10 => 2,
                    11 => 3,
                    12 => 4,
                    28 => 6,
                    _ => 5,
                };
                let rc: u64 = if result < 0 && result > -4096 {
                    ((-(result)) as u64) & 0xff
                } else {
                    0
                };
                // User addresses are < 2^48; hints above that are ignored
                // by the kernel anyway, so truncation only loses evidence
                // of an already-rejected request.
                let w0 = ((args[0] & 0x0000_ffff_ffff_ffff) << 16) | (rc << 8) | op;
                let prot: u64 = if syscall_no == 9 || syscall_no == 10 {
                    args[2] & 0xff
                } else if syscall_no == 28 {
                    // madvise: pack the advice into the prot field slot.
                    args[2] & 0xff
                } else {
                    0
                };
                let w1 = (args[1] & 0x0000_ffff_ffff_ffff) | (prot << 48);
                let idx = (*cur).mm_ops_cur.fetch_add(1, Relaxed) % 16;
                (*cur).mm_ops[idx * 2].store(w0, Relaxed);
                (*cur).mm_ops[idx * 2 + 1].store(w1, Relaxed);
            }
        }
        _ => {}
    }

    // (perf-syscall lane) Everything from here to the end of the
    // function — the FORENSIC ring exit record, the per-task
    // last_calls/init_calls/birth rings, the fail-tail ring and the
    // sc-series comm-gated hooks (appioctl/applog/appconn/prctl-einval/
    // missstat/openmiss) — is hunt instrumentation costing ~15 atomics
    // plus comm scans on EVERY syscall. Gated behind rux:sysforensic (retired dfx=sysforensic);
    // quiet boots pay one atomic load.
    if !crate::trace::EVENT_SYSFORENSIC.armed() {
        return;
    }

    // FORENSIC ring: last N syscalls per boot (pid, nr, a0, a1, ret).
    // Same rux:sysring (retired dfx=sysring) gate as the entry-side record — see above.
    if crate::trace::EVENT_SYSRING.armed() {
        SYSCALL_RING[SYSCALL_CURSOR.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % SYSCALL_RING.len()]
            .record(crate::process::current_pid(), syscall_no as u32, args[0], args[1], result as u64);
    }

    // sc128 (Session P): per-task nr-only ring of the last syscalls
    // (successes included) — read at APP-PARK to see the child's final
    // action sequence, not just its failures. sc135 (Session Q): ring
    // deepened 12 -> LAST_CALLS_LEN (96) — sc129's 12-deep ring saw only
    // the clock_gettime retry loop masking the real pre-park sequence.
    if let Some(cur) = crate::sched::current() {
        use core::sync::atomic::Ordering::Relaxed;
        let idx = cur.last_calls_cur.fetch_add(1, Relaxed)
            % crate::process::task::LAST_CALLS_LEN;
        cur.last_calls[idx].store((syscall_no as u32) & 0xffff, Relaxed);
    }

    // sc138 (Session Q): FILTERED init ring — skips the parked child's
    // retry-loop noise ({113 clock_gettime, 66 writev, 203 connect} and
    // main-stack-top futex waits) so APP-PARK / APP-THR dumps carry the
    // init sequence itself (loader/prctl/mprotect/clone cascade) instead
    // of a clock_gettime wall. This is the working-vs-parked byte-diff
    // substrate: park dumps show the aborted init; APP-THR dumps show a
    // full one that reached pthread_create.
    {
        let skip = match syscall_no {
            113 | 66 | 203 => true,
            // futex: sc138 showed the park loop also spins FUTEX WAITS on
            // the runtime-arena words (0x7ff00002aec0 family, short
            // timeouts) — those flooded the init ring as badly as the
            // clocks. sc139: skip ALL futex WAITs (op FUTEX_WAIT(0) /
            // FUTEX_WAIT_BITSET(9), with or without PRIVATE(0x80)) in the
            // init ring; WAKEs and requeues stay recorded — a wake is a
            // worker-handshake event, exactly what the diff needs. The
            // final park wait is named by the APP-PARK header itself.
            98 => {
                let op = (args[1] & 0x7f) as u32;
                op == 0 /* FUTEX_WAIT */ || op == 9 /* FUTEX_WAIT_BITSET */
                    || args[0] >= 0x7ffffffd0000 && args[0] < 0x7ffffffff000
            }
            _ => false,
        };
        if !skip {
            if let Some(cur) = crate::sched::current() {
                use core::sync::atomic::Ordering::Relaxed;
                let n = cur.init_calls_cur.fetch_add(1, Relaxed);
                let idx = n % crate::process::task::INIT_CALLS_LEN;
                cur.init_calls[idx].store((syscall_no as u32) & 0xffff, Relaxed);
                cur.init_a0[idx].store(args[0], Relaxed);
                // sc143: latch the birth window once (first 64 filtered
                // calls of this task's life) — the deep ring's tail gets
                // churned by retry loops, the birth window cannot.
                if n < crate::process::task::BIRTH_CALLS_LEN as usize {
                    cur.birth_calls[n].store((syscall_no as u32) & 0xffff, Relaxed);
                    cur.birth_a0[n].store(args[0], Relaxed);
                }
            }
        }
    }

    // sc125 (Session P): per-task ring of the last 8 FAILING syscalls —
    // the park decode needs the pre-park failure tail (musl pthread_create
    // mmaps the thread stack BEFORE clone; a failed mmap means no clone
    // ever reaches the kernel census and nothing else records it).
    // sc135 (Session Q): a0/a1 stored alongside — the nr167=-22 entries
    // need the prctl OPTION named.
    if result < 0 && result > -4096 {
        if let Some(cur) = crate::sched::current() {
            let packed = ((-(result) as u32) << 16) | ((syscall_no as u32) & 0xffff);
            let idx = cur.last_fails_cur.fetch_add(1, core::sync::atomic::Ordering::Relaxed) % 8;
            cur.last_fails[idx].store(packed, core::sync::atomic::Ordering::Relaxed);
            cur.last_fails_a0[idx].store(args[0], core::sync::atomic::Ordering::Relaxed);
            cur.last_fails_a1[idx].store(args[1], core::sync::atomic::Ordering::Relaxed);
        }
    }

    // 50th (crash-storm hunt): latch first-execve — do_exit prints the
    // birth syscall window of process leaders that die WITHOUT exec'ing
    // (the failed-spawn family; see Task::did_exec). NOTE: this and the
    // mm_ops ring below were moved BEFORE the sysforensic early-return
    // (see the "(perf-syscall lane)" block further down): the fault
    // printer and the exit printer must see them on QUIET boots too.
    // sc140 (Session Q): the parked child's retry loop runs ioctl x3-5
    // between dlopen attempts — name the FD and COMMAND (binder
    // BINDER_WRITE_READ? /dev/xpm? a param-area ioctl?). The fd set at
    // park time has no xpm/dec fd, so the loop polls an open service fd.
    if syscall_no == 29 {
        let comm = crate::sched::current()
            .map(|t| t.comm())
            .map(|c| core::str::from_utf8(c).unwrap_or(""))
            .unwrap_or("")
            .trim_end_matches('\0');
        let family = comm.contains("launcher")
            || comm.contains("settingsdata")
            || comm.contains("systemui")
            || comm.contains("dataability")
            || comm == "appspawn";
        if family {
            static IO_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if IO_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 80 {
                crate::pr_warn!(
                    "appioctl: pid={} comm='{}' fd={} cmd={:#x} ret={}",
                    crate::process::current_pid(),
                    comm,
                    args[0],
                    args[1],
                    result
                );
            }
        }
    }

    // sc144-149: the parked children's OWN hilog lines never reach
    // hilogd (socket EAGAIN backpressure) — yet they are the narration
    // of exactly where the runtime init stalls. Dump the first 3 iovecs
    // of every writev to fd 3 from the app family (daemon excluded):
    // sc149 showed the child's sandbox-phase narration; the post-sandbox
    // runtime phase writes SUCCEED and need printing too (print every
    // result, budget 700).
    if syscall_no == 66 && args[0] == 3 {
        let comm = crate::sched::current()
            .map(|t| t.comm())
            .map(|c| core::str::from_utf8(c).unwrap_or(""))
            .unwrap_or("")
            .trim_end_matches('\0');
        let family = comm.contains("launcher")
            || comm.contains("settingsdata")
            || comm.contains("systemui")
            || comm.contains("dataability")
            || comm == "appspawn"
            || comm.contains("foundation")
            || comm.contains("sa_main");
        // rux:writetrace (retired dfx=writetrace): the fd3 hilog writev capture settled the
        // chain questions (sandbox narration, SA-501 attempts); in
        // milestone boots it only adds ~2.4k kernel lines for
        // hilogd.rd_kmsg to copy (the b128/b129 vCPU lesson).
        if family
            && crate::trace::EVENT_WRITETRACE.armed()
        {
            // sc157: comm-based gating. The sc155/156 pid latch (first
            // family task to write fd3 = "the daemon") was fragile — in
            // sc156 an earlier appspawn-family writer latched a
            // non-daemon pid and the daemon's preload storm (ImplClass/
            // APPSPAWN/MMG/...) printed UNFILTERED, eating 1062 of the
            // 1200 budget before the launcher phase. Gate by comm
            // instead: 'appspawn' (daemon AND pre-rename children — the
            // sandbox-phase narration was decoded in Session Q already),
            // foundation and sa_main are keyword-gated; renamed children
            // print everything.
            let keyword_daemon = comm == "appspawn"
                || comm.contains("foundation")
                || comm.contains("sa_main");
            // sc152 (Session Q): for the DAEMON itself, print only the
            // SA-registration lines — the SA 501 (AppMgrService,
            // libappms loaded into the daemon) never registers with
            // samgr, and the daemon's own narration says whether the
            // registration was attempted and how it failed.
            // sc155 (Session R): BUDGET FIX — only lines that PASS the
            // print filter consume budget.
            static HI_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if HI_N.load(core::sync::atomic::Ordering::Relaxed) < 2400 {
                // iovec { void* base; size_t len }
                let base = args[1];
                if base != 0 {
                    // sc145: OH's hilog writev carries [header(bin), tag,
                    // text] as SEPARATE iovecs — walk the first 3.
                    let mut parts: alloc::vec::Vec<alloc::string::String> =
                        alloc::vec::Vec::new();
                    for vi in 0..3u64 {
                        let vp = base + vi * 16;
                        let vp_h = crate::arch::uaccess_safe::UserSlice::new(vp as usize, 16);
                        let iobase = vp_h.read_at::<u64>(0);
                        let iolen = vp_h.read_at::<u64>(8);
                        if let (Some(b), Some(l)) = (iobase, iolen) {
                            if l > 0 && l < 0x10000 {
                                let n = (l as usize).min(110);
                                let mut buf = [0u8; 110];
                                let ok = crate::arch::uaccess_safe::UserSlice::new(
                                    b as usize, n)
                                    .copy_in(&mut buf[..n]) == 0;
                                if ok {
                                    let text: alloc::string::String = buf[..n]
                                        .iter()
                                        .map(|c| {
                                            if (0x20..=0x7f).contains(c) || *c == b'\n' {
                                                *c as char
                                            } else {
                                                '.'
                                            }
                                        })
                                        .collect();
                                    parts.push(text);
                                }
                            }
                        }
                    }
                    if !parts.is_empty() {
                        let joined = parts.join("|");
                        // sc156: the forked children's ArkCompiler GC
                        // chatter ("[gc] AddRegion/RemoveRegion/...")
                        // burned ~700 of the 1200 budget lines in sc155
                        // before the launcher phase — engine noise, drop.
                        let gc_noise = joined.contains("ArkCompiler.|[gc]");
                        // sc155: the print filter decides FIRST; only
                        // passing lines consume the budget (children
                        // always pass; daemon/foundation/sa_main need a
                        // registration keyword).
                        let daemon_regn = keyword_daemon
                            && (joined.contains("SystemAbility")
                                || joined.contains("501")
                                || joined.contains("amgr")
                                || joined.contains("SAM"));
                        if !gc_noise && (!keyword_daemon || daemon_regn) {
                            if HI_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 2400 {
                                crate::pr_warn!(
                                    "applog pid={} comm='{}' ret={} |{}",
                                    crate::process::current_pid(),
                                    comm,
                                    result,
                                    joined
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    // sc136 (Session Q): the parked children's pre-park loop is
    // {clock_gettime xN, writev, connect, writev} — the connect TARGET
    // names the service the child talks to right before parking (hilog?
    // samgr? the appspawn engine?). sc136 run 1: the appspawn PARENT's
    // own connect storm ate the whole budget before the first child
    // forked, and fd 3's sockaddr is an ABSTRACT unix socket (sun_path
    // starts NUL — the empty-string parse printed nothing). Fix: skip
    // the boot's original appspawn pid (first comm='appspawn' task seen;
    // forked children carry the same comm but a different pid), and
    // hex-dump the first 16 sockaddr bytes for abstract sockets.
    if syscall_no == 203 {
        let cur_task = crate::sched::current();
        let comm = cur_task
            .map(|t| t.comm())
            .map(|c| core::str::from_utf8(c).unwrap_or(""))
            .unwrap_or("")
            .trim_end_matches('\0');
        let is_app = comm.contains("launcher")
            || comm.contains("settingsdata")
            || comm.contains("systemui")
            || comm.contains("dataability")
            || comm == "appspawn";
        if is_app {
            static APPSPAWN_MAIN_PID: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            let my_pid = crate::process::current_pid() as u32;
            let parent_pid = APPSPAWN_MAIN_PID.load(core::sync::atomic::Ordering::Relaxed);
            let skip = if comm == "appspawn" {
                if parent_pid == 0 {
                    APPSPAWN_MAIN_PID.store(my_pid, core::sync::atomic::Ordering::Relaxed);
                    true // this first one IS the parent — skip but remember it
                } else {
                    parent_pid == my_pid
                }
            } else {
                false
            };
            if !skip {
                static CONN_N: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if CONN_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 60 {
                    let mut sa = [0u8; 48];
                    use core::fmt::Write;
                    let mut desc = alloc::string::String::new();
                    if args[1] != 0 {
                        // sc141: RAW copy — strncpy_from_user stops at the
                        // first NUL, so an abstract sockaddr printed as
                        // "all zeros" when its real name started later.
                        let raw_ok = crate::arch::uaccess_safe::copy_in(
                            &mut sa, args[1] as usize) == 0;
                        if raw_ok {
                            let fam = u16::from_ne_bytes([sa[0], sa[1]]);
                            if fam == 1 {
                                let p = &sa[2..];
                                let end = p.iter().position(|c| *c == 0).unwrap_or(p.len());
                                if end == 0 {
                                    // abstract socket: the name is the
                                    // raw bytes after the leading NUL
                                    let _ = write!(desc, "abstract:");
                                    // sc140: 40 bytes + the caller's
                                    // addrlen — the name may be longer
                                    // than the old 18-byte window and
                                    // NUL bytes are legal in abstract
                                    // names (length IS the name).
                                    for b in sa.iter().take(40) {
                                        let _ = write!(desc, "{:02x}", b);
                                    }
                                } else {
                                    let _ = write!(
                                        desc,
                                        "{}",
                                        core::str::from_utf8(&p[..end]).unwrap_or("<utf8>")
                                    );
                                }
                            } else {
                                let _ = write!(desc, "fam{}", fam);
                            }
                        } else {
                            let _ = write!(desc, "<efault>");
                        }
                    } else {
                        let _ = write!(desc, "<null>");
                    }
                    crate::pr_warn!(
                        "appconn: pid {} comm='{}' fd={} -> {} addrlen={} ret={}",
                        my_pid,
                        comm,
                        args[0],
                        desc,
                        args[2],
                        result
                    );
                }
            }
        }
    }

    // sc135 (Session Q): name the prctl OPTION behind the parked app
    // children's nr167=-22 fail-tail entries (1-2 per child). The
    // unimplemented-option warning inside sys_prctl has a 32-line budget
    // that hdf_devhost retry loops eat long before the app window, and
    // EINVAL also leaves IMPLEMENTED arms (PR_SET_VMA sub-op, securebits
    // mask > 0xff, capbset > CAP_LAST_CAP, PR_CAP_AMBIENT sub-op) which
    // print nothing. Catch every prctl-EINVAL at dispatch exit with all
    // five args, scoped to the app family, budget 40.
    if syscall_no == 167 && result == -22 {
        let comm = crate::sched::current()
            .map(|t| t.comm())
            .map(|c| core::str::from_utf8(c).unwrap_or(""))
            .unwrap_or("")
            .trim_end_matches('\0');
        let is_app = comm.contains("launcher")
            || comm.contains("settingsdata")
            || comm.contains("systemui")
            || comm.contains("dataability")
            || comm == "appspawn";
        if is_app {
            static PRCTL_EI_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if PRCTL_EI_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40 {
                crate::pr_warn!(
                    "prctl-einval: pid {} comm='{}' option={} a1={:#x} a2={:#x} a3={:#x} a4={:#x}",
                    crate::process::current_pid(),
                    comm,
                    args[0],
                    args[1],
                    args[2],
                    args[3],
                    args[4]
                );
            }
        }
    }

    // OH bring-up: name the call behind any ENOTDIR — the hilogd
    // service-socket chmod fails with errno 20 and no in-handler trace
    // sees it, so decode it here (pathname arg for the *at family).
    // NOTE the label: this hook fires for BOTH shapes — real ENOTDIR
    // (result -20) and ENOENT (result -2) on stat-family numbers
    // [53,79,90] — and prints "missstat:" with the actual return value.
    // The old constant "ENOTDIR:" label made correct ENOENT returns on
    // missing musl-namespace paths ("/vendor/lib64/chipset-sdk-sp",
    // "/dev/watchdog" before the node existed) read as an errno-20 bug
    // across three independent investigations (b151/wdg1-wdg4; resolved
    // by shimming the nr-79 arm — zero hits while the hook printed).
    if (result == -20 || (result == -2
            && [53u64, 79, 90].contains(&(syscall_no as u64))))
        && crate::process::current_pid() >= 300
    {
        static ENOTDIR_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if ENOTDIR_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40 {
            let mut pb = [0u8; 96];
            let path = if [257u64, 48, 79, 263, 264, 53, 54].contains(&(syscall_no as u64)) && args[1] != 0 {
                crate::arch::uaccess::strncpy_from_user(
                    args[1] as *const u8, pb.len(), &mut pb)
                    .map(|s| core::str::from_utf8(s).unwrap_or("?"))
                    .unwrap_or("<efault>")
            } else { "-" };
            crate::pr_info!(
                "missstat: ret={} nr={} a0={:#x} path='{}' a2={:#x} pid={}",
                result,
                syscall_no,
                args[0],
                path,
                args[2],
                crate::process::current_pid()
            );
        }
    }

    // b26: open/openat ENOENT with its own budget — the missstat hook's
    // 40 lines are gone long before the appspawn children pivot, and the
    // sandbox-side "/dev/null" ENOENT (appspawn_common.c:350 'open
    // dev_null error: 2') needs the failing path + the task's root
    // context to diagnose the in-sandbox walk.
    // sc126 (Session P): THREE fixes — (1) the nr test checked the RAW
    // x86_64 257, but this exit-side hook sees the TRANSLATED generic
    // number (openat=56), so openat misses never printed; (2) pr_info
    // was filtered at boot loglevel=4 — now pr_warn; (3) scoped to
    // app/appspawn comms with a 120 budget — the children's pre-park
    // fail tail (APP-PARK fails:) is 6x openat ENOENT, and the paths
    // name exactly which sandbox files the runtime needs and misses.
    if result == -2
        && (syscall_no as u64 == 2 || syscall_no as u64 == 56 || syscall_no as u64 == 257)
    {
        let comm_ok = crate::sched::current()
            .map(|t| t.comm())
            .map(|c| {
                let s = core::str::from_utf8(&c[..]).unwrap_or("").trim_end_matches('\0');
                s.contains("launcher")
                    || s.contains("settingsdata")
                    || s.contains("systemui")
                    || s.contains("dataability")
            })
            .unwrap_or(false);
        if comm_ok {
            static OPEN_ENOENT_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if OPEN_ENOENT_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
                let mut pb = [0u8; 96];
                let parg = if syscall_no as u64 != 2 { args[1] } else { args[0] };
                let path = if parg != 0 {
                    crate::arch::uaccess::strncpy_from_user(
                        parg as *const u8, pb.len(), &mut pb)
                        .map(|s| core::str::from_utf8(s).unwrap_or("?"))
                        .unwrap_or("<efault>")
                } else { "-" };
                // Root context: a pivoted child resolves against its jail.
                let root = crate::sched::current()
                    .and_then(|t| t.fs_arc())
                    .map(|fs| fs.get_root())
                    .unwrap_or_default();
                let root_str = core::str::from_utf8(&root).unwrap_or("?");
                crate::pr_warn!(
                    "openmiss: path='{}' root='{}' pid={}",
                    path,
                    root_str,
                    crate::process::current_pid()
                );
            }
        }
    }
}
