//! MIT License
//!
//! Copyright 2026 Fei Wang
//!
//! The user SIGSEGV forensics and the report lock (tests/segv_forensics_lock.rs):
//! the forensics dump that follows a fatal user SIGSEGV prints under
//! the crash-report lock (`debug::oops::die_lock_enter` /
//! `die_lock_exit`, the reference `oops_begin` / `oops_end` protocol).
//! Every CPU that takes the lock must release it on every exit,
//! whichever way the dump left — the full report and the
//! budget-exhausted one-liner alike. A return with the lock held left
//! the next faulting CPU spinning for the rest of the boot (or parked,
//! when it was the owner CPU).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

#[cfg(target_arch = "x86_64")]
pub fn test_segv_forensics_lock_released() {
    use crate::arch::pt_regs::PtRegs;
    use crate::arch::x86_64::trap::user_segv_forensics;
    use crate::debug::oops::die_lock_held;
    use crate::tests::{test_fail, test_group_start};

    const NAME: &str = "x86_64: user SIGSEGV forensics releases the report lock on every exit";
    test_group_start(NAME);

    // Address 0 with a non-zero rip is the NULL-deref bucket (budget 2
    // full reports), so four calls cover the full report, the budget exit
    // and the call that used to find the lock still taken.
    let regs = PtRegs {
        rip: 0x1_0000,
        rsp: 0x7fff_0000,
        ..PtRegs::new()
    };
    for _ in 0..4 {
        user_segv_forensics(&regs, 0);
        if die_lock_held() {
            test_fail(
                NAME,
                "report lock still held after a forensics call returned",
            );
            return;
        }
    }
    crate::tests::test_pass(NAME);
}
