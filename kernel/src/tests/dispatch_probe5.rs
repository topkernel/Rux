//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Dispatch sweep, part 5 (tests/dispatch_probe5.rs).
//!
//! syscall/network.rs's socket-family validation arms (~2k dark) plus
//! the keyring syscalls. All rows answer at arg decode: bogus domain/
//! type combos, bogus fds (EBADF), bad sockaddr pointers (EFAULT),
//! bogus flag/level words. Nothing binds, connects, or sends.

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

pub fn test_dispatch_probe5() {
    crate::tests::test_group_start("syscall: network/keyring sweep");

    const BAD_FD: u64 = 9999;
    const BAD_PTR: u64 = 0x0000_0000_dead_0000;

    // ---- socket creation validation ---------------------------------------
    // bogus address family + bogus type: the decode arm answers before any
    // protocol lookup (EAFNOSUPPORT / ESOCKTNOSUPPORT / EINVAL family)
    crate::test_assert!(drive(198, 99, 99, 0) < 0, "socket: bogus family+type");
    // socketpair with a bogus family and a bad output pointer
    crate::test_assert!(drive(199, 99, 99, BAD_PTR) < 0, "socketpair: bogus family");

    // ---- fd-taking socket wrappers: EBADF at lookup -----------------------
    crate::test_assert!(drive(200, BAD_FD, BAD_PTR, 16) < 0, "bind: bogus fd");
    crate::test_assert!(drive(201, BAD_FD, 5, 0) < 0, "listen: bogus fd");
    crate::test_assert!(drive(202, BAD_FD, BAD_PTR, 0) < 0, "accept: bogus fd");
    crate::test_assert!(drive(242, BAD_FD, BAD_PTR, BAD_PTR) < 0, "accept4: bogus fd+flags");
    crate::test_assert!(drive(203, BAD_FD, BAD_PTR, 16) < 0, "connect: bogus fd");
    crate::test_assert!(drive(204, BAD_FD, BAD_PTR, BAD_PTR) < 0, "getsockname: bogus fd");
    crate::test_assert!(drive(205, BAD_FD, BAD_PTR, BAD_PTR) < 0, "getpeername: bogus fd");
    crate::test_assert!(drive(206, BAD_FD, BAD_PTR, 16) < 0, "sendto: bogus fd");
    crate::test_assert!(drive(207, BAD_FD, BAD_PTR, 16) < 0, "recvfrom: bogus fd");
    crate::test_assert!(drive(210, BAD_FD, 99, 0) < 0, "shutdown: bogus fd+how");
    crate::test_assert!(drive(211, BAD_FD, BAD_PTR, 0) < 0, "sendmsg: bogus fd");
    crate::test_assert!(drive(212, BAD_FD, BAD_PTR, 0) < 0, "recvmsg: bogus fd");
    crate::test_assert!(drive(243, BAD_FD, BAD_PTR, 0) < 0, "recvmmsg: bogus fd");
    crate::test_assert!(drive(269, BAD_FD, BAD_PTR, 0) < 0, "sendmmsg: bogus fd");

    // ---- sockopt validation arms ------------------------------------------
    // bogus level + option on a bogus fd (EBADF at the fd, or EINVAL at
    // the option decode — both dark arms)
    crate::test_assert!(drive(208, BAD_FD, 99, 99) < 0, "setsockopt: bogus fd+level");
    crate::test_assert!(drive(209, BAD_FD, 99, 99) < 0, "getsockopt: bogus fd+level");

    // ---- keyring syscalls (add_key 217 / request_key 218 / keyctl 219) ----
    // bad type pointers EFAULT at copy-in; keyctl with a bogus command
    // answers EINVAL before any keyring access
    crate::test_assert!(drive(217, BAD_PTR, BAD_PTR, 0) < 0, "add_key: bad type");
    crate::test_assert!(drive(218, BAD_PTR, BAD_PTR, 0) < 0, "request_key: bad type");
    crate::test_assert!(drive(219, 999, BAD_PTR, 0) < 0, "keyctl: bogus command");
}
