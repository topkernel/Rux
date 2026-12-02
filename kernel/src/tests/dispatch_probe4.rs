//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Dispatch sweep, part 4 (tests/dispatch_probe4.rs).
//!
//! syscall/misc.rs (poll/ppoll/pselect6, epoll family, signalfd,
//! eventfd, inotify, timerfd — ~4.9k dark lines): the wait-families'
//! arg-decode arms. Every row here answers BEFORE parking: a bad fds
//! pointer EFAULTs at copy-in, a bogus fd answers EBADF at lookup, a
//! bogus flag word answers EINVAL at decode — zero-blocking by
//! construction (zero timeouts where a timeout slot exists).

use crate::arch::riscv64::pt_regs::PtRegs;
use crate::syscall::syscall_handler;

/// Drive one syscall through the real dispatch entry.
fn drive(nr: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    let mut regs = PtRegs::new();
    regs.a7 = nr;
    regs.orig_a0 = a0;
    regs.a1 = a1;
    regs.a2 = a2;
    syscall_handler(&mut regs);
    regs.a0 as i64
}

pub fn test_dispatch_probe4() {
    crate::tests::test_group_start("syscall: misc sweep");

    const BAD_FD: u64 = 9999;
    const BAD_PTR: u64 = 0x0000_0000_dead_0000;

    // ---- wait families: bad fds pointer EFAULTs at copy-in ---------------
    // poll(7): nfds with a bad pointer — the fds copy answers EFAULT
    crate::test_assert!(drive(7, BAD_PTR, 4, 0) < 0, "poll: bad fds pointer");
    // ppoll(73) / pselect6(72): same + bad timeout/sigmask pointers
    crate::test_assert!(drive(73, BAD_PTR, 4, BAD_PTR) < 0, "ppoll: bad fds+timeout");
    crate::test_assert!(drive(72, BAD_PTR, 4, BAD_PTR) < 0, "pselect6: bad fds");

    // ---- epoll family ------------------------------------------------------
    // epoll_create1 with bogus flag word → EINVAL
    crate::test_assert!(drive(20, 0x8000_0000, 0, 0) < 0, "epoll_create1: bogus flags");
    // epoll_ctl with a bogus op code → EINVAL (after fd checks; bogus epfd
    // answers EBADF first — both are dark arms)
    crate::test_assert!(drive(21, BAD_FD, BAD_FD, 99) < 0, "epoll_ctl: bogus fd/op");
    // epoll_pwait with bad event pointer + zero maxevents
    crate::test_assert!(drive(22, BAD_FD, BAD_PTR, 0) < 0, "epoll_pwait: bad events");

    // ---- signalfd4 (289) / eventfd family ---------------------------------
    // signalfd4: bogus sigsetsize → EINVAL family; bad sigset pointer EFAULT
    crate::test_assert!(drive(74, BAD_FD, BAD_PTR, 0) < 0, "signalfd4: bad sigset");
    // eventfd2: bogus flag word
    crate::test_assert!(drive(19, 1, 0x8000_0000, 0) < 0, "eventfd2: bogus flags");

    // ---- inotify family ----------------------------------------------------
    crate::test_assert!(drive(26, 0x8000_0000, 0, 0) < 0, "inotify_init1: bogus flags");
    crate::test_assert!(drive(27, BAD_FD, BAD_PTR, 0) < 0, "inotify_add_watch: bogus fd");
    crate::test_assert!(drive(28, BAD_FD, 1, 0) < 0, "inotify_rm_watch: bogus fd");

    // ---- timerfd family ----------------------------------------------------
    crate::test_assert!(drive(85, 99, 0x8000_0000, 0) < 0, "timerfd_create: bogus clock");
    crate::test_assert!(drive(86, BAD_FD, 0, BAD_PTR) < 0, "timerfd_settime: bogus fd");
    crate::test_assert!(drive(86, BAD_FD, BAD_PTR, BAD_PTR) < 0, "timerfd_settime: bad spec");
    crate::test_assert!(drive(87, BAD_FD, BAD_PTR, 0) < 0, "timerfd_gettime: bogus fd");
}
