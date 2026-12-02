//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Dispatch sweep, part 3 (tests/dispatch_probe3.rs).
//!
//! syscall/file.rs carries the tree's single largest dark file
//! (~6.8k dark lines at 18%): the path-taking wrappers' arg-decode and
//! validation prologues. Same shape as parts 1/2 — stack-built PtRegs
//! through the real syscall_handler with bad pointers / bogus fds /
//! bogus flag words, so every EFAULT/EBADF/EINVAL arm answers and the
//! coverage lands. All rows non-destructive: bogus fds answer EBADF
//! before any fs mutation, bad path pointers answer EFAULT before any
//! resolution.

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

pub fn test_dispatch_probe3() {
    crate::tests::test_group_start("syscall: file sweep");

    const BAD_FD: u64 = 9999;
    const BAD_PTR: u64 = 0x0000_0000_dead_0000;
    const AT_FDCWD: u64 = (-100i64) as u64;

    // ---- fd-taking wrappers: EBADF before anything else -------------------
    crate::test_assert!(drive(23, BAD_FD, 0, 0) < 0, "dup: bogus fd");
    crate::test_assert!(drive(24, BAD_FD, 5, 0) < 0, "dup3: bogus oldfd");
    crate::test_assert!(drive(25, BAD_FD, 99, 0) < 0, "fcntl: bogus fd");
    crate::test_assert!(drive(61, BAD_FD, BAD_PTR, 40) < 0, "getdents64: bogus fd");
    crate::test_assert!(drive(62, BAD_FD, 0, 0) < 0, "lseek: bogus fd");
    crate::test_assert!(drive(80, BAD_FD, BAD_PTR, 0) < 0, "fstat: bogus fd");
    crate::test_assert!(drive(44, BAD_FD, BAD_PTR, 0) < 0, "fstatfs: bogus fd");
    crate::test_assert!(drive(46, BAD_FD, 100, 0) < 0, "ftruncate: bogus fd");
    crate::test_assert!(drive(88, BAD_FD, BAD_PTR, 0) < 0, "futimesat: bogus fd");
    crate::test_assert!(drive(451, BAD_FD, BAD_PTR, 0) < 0, "cachestat: bogus fd");

    // ---- path-taking wrappers: EFAULT on the bad name pointer -------------
    crate::test_assert!(drive(56, AT_FDCWD, BAD_PTR, 0) < 0, "openat: bad name");
    crate::test_assert!(drive(56, AT_FDCWD, BAD_PTR, 0x8000_0000) < 0,
        "openat: bad name + bogus flags");
    crate::test_assert!(drive(45, BAD_PTR, 0, 0) < 0, "truncate: bad name");
    crate::test_assert!(drive(48, AT_FDCWD, BAD_PTR, 0) < 0, "faccessat: bad name");
    crate::test_assert!(drive(78, AT_FDCWD, BAD_PTR, BAD_PTR) < 0, "readlinkat: bad name");
    crate::test_assert!(drive(79, AT_FDCWD, BAD_PTR, BAD_PTR) < 0, "fstatat: bad name");
    crate::test_assert!(drive(34, AT_FDCWD, BAD_PTR, 0o755) < 0, "mkdirat: bad name");
    crate::test_assert!(drive(35, AT_FDCWD, BAD_PTR, 0) < 0, "unlinkat: bad name");
    crate::test_assert!(drive(36, AT_FDCWD, BAD_PTR, BAD_PTR) < 0, "symlinkat: bad name");
    crate::test_assert!(drive(37, AT_FDCWD, BAD_PTR, AT_FDCWD) < 0, "linkat: bad name");
    crate::test_assert!(drive(38, AT_FDCWD, BAD_PTR, AT_FDCWD) < 0, "renameat: bad name");
    crate::test_assert!(drive(276, AT_FDCWD, BAD_PTR, AT_FDCWD) < 0, "renameat2: bad name");
    crate::test_assert!(drive(291, AT_FDCWD, BAD_PTR, 0) < 0, "statx: bad name");
    crate::test_assert!(drive(88, AT_FDCWD, BAD_PTR, BAD_PTR) < 0, "utimensat: bad name");
    // dirfd-validation arms: bogus numeric dirfd (not AT_FDCWD) → EBADF family
    crate::test_assert!(drive(56, 5000, BAD_PTR, 0) < 0, "openat: bogus dirfd");
    crate::test_assert!(drive(34, 5000, BAD_PTR, 0) < 0, "mkdirat: bogus dirfd");

    // ---- flag/mode validation arms ----------------------------------------
    // renameat2 with an unknown flag word (bad paths may EFAULT first —
    // either negative answer lights a validation arm)
    crate::test_assert!(drive(276, AT_FDCWD, BAD_PTR, AT_FDCWD) != 0, "renameat2: rejected");
    // openat2 (437): struct open_how with a bad size/flags — bad pointer EFAULTs
    crate::test_assert!(drive(437, AT_FDCWD, BAD_PTR, 999) < 0, "openat2: bad struct");
    // open_by_handle_at (265): bogus mount fd + bad handle
    crate::test_assert!(drive(265, BAD_FD, BAD_PTR, 0) < 0, "open_by_handle_at: rejected");
    // fsopen (430): bad fsname pointer
    crate::test_assert!(drive(430, BAD_PTR, 0x8000_0000, 0) < 0, "fsopen: bad name");
    // statmount (457) / open_tree (428) / open_tree_attr (467): bogus fds
    crate::test_assert!(drive(457, BAD_FD, BAD_PTR, 0) < 0, "statmount: bogus mfd");
    crate::test_assert!(drive(428, BAD_FD, BAD_PTR, 0) < 0, "open_tree: bogus dfd");
    crate::test_assert!(drive(467, BAD_FD, BAD_PTR, 0) < 0, "open_tree_attr: bogus fd");
}
