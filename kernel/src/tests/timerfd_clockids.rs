//! timerfd_create clockid acceptance — the reference's set (fs/timerfd.c):
//! CLOCK_MONOTONIC, CLOCK_REALTIME, CLOCK_BOOTTIME and the two ALARM
//! variants; EPERM for an ALARM id without CAP_WAKE_ALARM, EINVAL for any
//! other clock or flag bit.
//!
//! Regression for CLOCK_BOOTTIME: sd-event opens its per-clock timerfd with
//! the caller's clock id as is, systemd-timesyncd arms its save-time event
//! on CLOCK_BOOTTIME, and the former 0/1-only gate answered EINVAL and
//! killed the daemon at startup.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use crate::syscall::misc::sys_timerfd_create;
use super::{test_pass, test_fail, test_group_start};

const EINVAL: i64 = 22;
const EPERM: i64 = 1;

fn create(clock: u64, flags: u64) -> i64 {
    sys_timerfd_create([clock, flags, 0, 0, 0, 0])
}

pub fn test_timerfd_clockids() {
    test_group_start("timerfd clockids");

    // TFD_NONBLOCK | TFD_CLOEXEC — the flag set every caller passes.
    let flags = 0x800 | 0x80000;

    // The three base clocks open; the descriptor is usable and closable.
    for (name, clock) in [
        ("CLOCK_REALTIME", 0),
        ("CLOCK_MONOTONIC", 1),
        ("CLOCK_BOOTTIME", 7),
    ] {
        let fd = create(clock, flags);
        if fd >= 0 {
            let _ = crate::fs::file_close(fd as usize);
            test_pass(&alloc::format!("timerfd_create {} opens", name));
        } else {
            test_fail(
                &alloc::format!("timerfd_create {} opens", name),
                &alloc::format!("returned {}", fd),
            );
        }
    }

    // The ALARM ids need CAP_WAKE_ALARM: the credential of the test
    // context decides between a descriptor and EPERM — anything else is
    // an ABI error.
    for (name, clock) in [("CLOCK_REALTIME_ALARM", 8), ("CLOCK_BOOTTIME_ALARM", 9)] {
        let fd = create(clock, flags);
        if fd >= 0 {
            let _ = crate::fs::file_close(fd as usize);
            test_pass(&alloc::format!("timerfd_create {} (CAP_WAKE_ALARM held)", name));
        } else if fd == -EPERM {
            test_pass(&alloc::format!("timerfd_create {} without CAP_WAKE_ALARM is EPERM", name));
        } else {
            test_fail(
                &alloc::format!("timerfd_create {}", name),
                &alloc::format!("returned {}, want a descriptor or EPERM", fd),
            );
        }
    }

    // Every other clock id is EINVAL (the reference's explicit list).
    for (name, clock) in [
        ("CLOCK_PROCESS_CPUTIME", 2),
        ("CLOCK_MONOTONIC_COARSE", 6),
        ("CLOCK_TAI", 11),
        ("unknown 99", 99),
    ] {
        let rc = create(clock, flags);
        if rc == -EINVAL {
            test_pass(&alloc::format!("timerfd_create {} is EINVAL", name));
        } else {
            test_fail(
                &alloc::format!("timerfd_create {} is EINVAL", name),
                &alloc::format!("returned {}", rc),
            );
        }
    }

    // An unknown flag bit is EINVAL for an otherwise valid clock.
    let rc = create(1, flags | 0x1000);
    if rc == -EINVAL {
        test_pass("timerfd_create rejects an unknown flag bit");
    } else {
        test_fail("timerfd_create rejects an unknown flag bit", &alloc::format!("returned {}", rc));
    }
}
