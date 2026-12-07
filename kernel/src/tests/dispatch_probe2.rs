//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Dispatch sweep, part 2 (tests/dispatch_probe2.rs).
//!
//! syscall/process.rs (12.7%) and syscall/sched.rs carry ~5.3k + ~4k dark
//! lines: the wrapper VALIDATION arms — bad option/resource/policy/which/
//! signal tables, bogus pids and fds — that userspace rows only hit by
//! accident. Same shape as syscall_dispatch_probe: stack-built PtRegs
//! through the real syscall_handler, deliberately invalid arguments so
//! every arg-decode/permission arm answers -errno. Everything here is
//! non-destructive (bogus pids answer ESRCH before any lookup mutation,
//! kill carries signal 0 = existence probe, prctl bogus option is a pure
//! decode reject); the denylist from part 1 stands (no exit/fork/exec/
//! reboot/no blocking waits with valid pointers).

use crate::arch::riscv64::pt_regs::PtRegs;
use crate::syscall::syscall_handler;

/// Drive one syscall through the real dispatch entry. Returns the raw
/// i64 the trap path would deliver in a0.
fn drive(nr: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let mut regs = PtRegs::new();
    regs.a7 = nr;
    regs.orig_a0 = a0;
    regs.a1 = a1;
    regs.a2 = a2;
    syscall_handler(&mut regs);
    regs.a0 as i64
}

pub fn test_dispatch_probe2() {
    crate::tests::test_group_start("syscall: process/sched sweep");

    const BAD_PID: u64 = 999_999;
    const BAD_PTR: u64 = 0x0000_0000_dead_0000; // canonical unmapped user va

    // ---- prctl option matrix (167) ---------------------------------------
    // bogus option: pure decode reject
    crate::test_assert!(drive(167, 100, 0, 0) < 0, "prctl: bogus option rejected");
    crate::test_assert!(drive(167, -1i64 as u64, 0, 0) < 0, "prctl: negative option rejected");
    // PR_GET_NAME (16) with a bad buffer → EFAULT
    crate::test_assert!(
        drive(167, 16, BAD_PTR, 0) == -crate::errno::constants::EFAULT as i64,
        "prctl: GET_NAME bad buffer EFAULT"
    );
    // PR_GET_DUMPABLE (3) answers the reference SUID_DUMP_* value (0/1/2)
    let d = drive(167, 3, 0, 0);
    crate::test_assert!((0..=2).contains(&d), "prctl: GET_DUMPABLE answers a dump class");

    // ---- rlimit family (163/164/261) --------------------------------------
    // bogus resource index
    crate::test_assert!(drive(163, 99, BAD_PTR, 0) < 0, "getrlimit: bogus resource");
    crate::test_assert!(drive(164, 99, BAD_PTR, 0) < 0, "setrlimit: bogus resource");
    crate::test_assert!(drive(261, BAD_PID, 99, 0) < 0, "prlimit64: bogus resource");
    // valid resource, bad buffer → EFAULT
    crate::test_assert!(
        drive(163, 0 /*CPU*/, BAD_PTR, 0) == -crate::errno::constants::EFAULT as i64,
        "getrlimit: bad buffer EFAULT"
    );

    // ---- scheduler family (118-127, 274/275) ------------------------------
    // bad policy classes
    crate::test_assert!(drive(119, BAD_PID, 77, BAD_PTR) < 0, "sched_setscheduler: bad policy");
    crate::test_assert!(drive(125, 99, 0, 0) < 0, "sched_get_priority_max: bad policy");
    crate::test_assert!(drive(126, 99, 0, 0) < 0, "sched_get_priority_min: bad policy");
    // real policy classes answer a priority bound
    let mx = drive(125, 0 /*OTHER*/, 0, 0);
    crate::test_assert!(mx >= 0, "sched_get_priority_max: OTHER answers");
    // bogus pid → ESRCH family
    crate::test_assert!(drive(120, BAD_PID, 0, 0) < 0, "sched_getscheduler: bogus pid");
    crate::test_assert!(drive(121, BAD_PID, BAD_PTR, 0) < 0, "sched_getparam: bogus pid");
    crate::test_assert!(drive(118, BAD_PID, BAD_PTR, 0) < 0, "sched_setparam: bogus pid");
    crate::test_assert!(drive(127, BAD_PID, BAD_PTR, 0) < 0, "sched_rr_get_interval: bogus pid");
    // affinity: bad pid or bad mask length
    crate::test_assert!(drive(122, BAD_PID, 8, BAD_PTR) < 0, "sched_setaffinity: bogus pid");
    crate::test_assert!(drive(123, BAD_PID, 8, BAD_PTR) < 0, "sched_getaffinity: bogus pid");
    // sched_yield answers 0
    crate::test_assert!(drive(124, 0, 0, 0) == 0, "sched_yield: answers 0");
    // sched_setattr/getattr: bad size / bogus pid
    crate::test_assert!(drive(274, BAD_PID, BAD_PTR, 0) < 0, "sched_setattr: bogus pid");
    crate::test_assert!(drive(275, BAD_PID, BAD_PTR, 0) < 0, "sched_getattr: bogus pid");

    // ---- priority family (140/141) ----------------------------------------
    // bogus which class → EINVAL family
    crate::test_assert!(drive(140, 99, 0, 0) < 0, "setpriority: bogus which");
    crate::test_assert!(drive(141, 99, 0, 0) < 0, "getpriority: bogus which");
    // PRIO_PROCESS on self answers the Linux ABI encoding 20-nice
    // (nice 0 -> 20; the whole band is 1..=40, review M-12 encoding)
    let n = drive(141, 0, 0, 0);
    crate::test_assert!((1..=40).contains(&n), "getpriority: self answers 20-nice");

    // ---- signals (129/131/137) --------------------------------------------
    // kill with signal 0 = existence probe: bogus pid → ESRCH, no delivery
    crate::test_assert!(drive(129, BAD_PID, 0, 0) < 0, "kill: bogus pid ESRCH");
    // kill with a bogus signal number on a bogus pid still rejects the
    // pid first (either ESRCH or EINVAL is the reference order here — the
    // in-tree wrapper validates the pid)
    crate::test_assert!(drive(129, BAD_PID, 999, 0) < 0, "kill: bogus pid+signal");
    // tgkill with bad tgid/tid
    crate::test_assert!(drive(131, BAD_PID, BAD_PID, 0) < 0, "tgkill: bogus ids");
    // rt_sigtimedwait with bad pointers → EFAULT/EINVAL, no park
    crate::test_assert!(drive(137, BAD_PTR, BAD_PTR, 0) < 0, "sigtimedwait: bad ptrs");

    // ---- wait family (95/260) ---------------------------------------------
    // wait4 with bogus option bits → EINVAL
    crate::test_assert!(drive(260, u64::MAX /*-1 any*/, BAD_PTR, 0x8000_0000) < 0,
        "wait4: bogus options");
    // waitid with bad flag set → EINVAL
    crate::test_assert!(drive(95, 0, BAD_PID, 0) < 0, "waitid: zero flags rejected");

    // ---- identity helpers --------------------------------------------------
    // set_tid_address (96): stores the clear-child-tid pointer and
    // answers the caller's tid. The in-tree wrapper access_ok-validates
    // the pointer (the reference never does — divergence); BAD_PTR sits
    // inside the access_ok window so the store arm runs. In the
    // kernel-suite boot context current is the pid-0 boot task, so the
    // answer is 0 — pin "answers, no error".
    let tid = drive(96, BAD_PTR, 0, 0);
    crate::test_assert!(tid >= 0, "set_tid_address: answers tid");
    // uname with a bad buffer → EFAULT (checked copy)
    crate::test_assert!(drive(160, BAD_PTR, 0, 0) < 0, "uname: bad buffer");
    // sysinfo: FINDING (ABI divergence, process lane) — the reference
    // sysinfo EFAULTs when the buffer is unwritable, but the in-tree
    // wrapper's field writes are best-effort `let _ = write_user(...)`:
    // a bad-but-access_ok-passing buffer answers 0 with the data
    // silently dropped. Pin the current shape (>= 0) until the lane
    // adds the copy-result check.
    crate::test_assert!(drive(179, BAD_PTR, 0, 0) >= 0, "sysinfo: answers (silent-drop divergence, process lane)");
    // getrusage SELF with bad buffer → EFAULT
    crate::test_assert!(drive(165, 0, BAD_PTR, 0) < 0, "getrusage: bad buffer");

    // ---- misc validation arms (19/20/21/85-87/278) -------------------------
    crate::test_assert!(drive(19, 1, 0x8000_0000, 0) < 0, "eventfd2: bogus flags");
    crate::test_assert!(drive(20, 0x8000_0000, 0, 0) < 0, "epoll_create1: bogus flags");
    crate::test_assert!(drive(21, 9999, 0, 0) < 0, "epoll_ctl: bogus epfd");
    crate::test_assert!(drive(85, 99, 0x8000_0000, 0) < 0, "timerfd_create: bogus clock");
    crate::test_assert!(drive(87, 9999, BAD_PTR, 0) < 0, "timerfd_gettime: bogus fd");
    crate::test_assert!(drive(278, BAD_PTR, 8, 0x8000_0000) < 0, "getrandom: bogus flags");
    // getrandom with a valid small ask and NO flags answers for real even
    // against a kernel-side scratch buffer? No — user buffer required; bad
    // pointer with len>0 → EFAULT
    crate::test_assert!(drive(278, BAD_PTR, 8, 0) < 0, "getrandom: bad buffer EFAULT");
}
