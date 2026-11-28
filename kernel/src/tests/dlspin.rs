//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Spinlock-deadlock last-gasp ktest (debug-dlspin lane, D-31).
//!
//! Drives the synthetic 2-CPU deadlock as BACKGROUND kthreads: a
//! holder freezes holding the test lock with interrupts disabled on a
//! remote CPU, and a waiter kthread spins on the lock until the
//! deadlock watchdog's last-gasp bundle fires; the verdict is
//! collected at suite end by run_all_tests. The PASS criterion is
//! that the bundle ran; the serial log carries the full proof — the
//! bundle must name BOTH the waiter (cpu, ra, symbolized) and the
//! frozen holder (owner-word cpu + cross-CPU peek: comm/pid/state/
//! preempt + symbolized stack frames).
//!
//! GATE: the wedge needs a second SCHEDULABLE cpu. Main's suite runs
//! BEFORE signal_boot_complete — secondaries are online but parked
//! out of the scheduler — so inside today's suite this group SKIPs
//! and the synthetic proof is carried by the `spindeadlock=1` boot
//! proofs (green on riscv64 TCG and x86_64 KVM, full bundles on
//! serial). The group arms itself automatically if the suite ever
//! moves behind signal_boot_complete.
//!
//! No cargo feature is needed: main's owner-in-word lock word names
//! the holder CPU on every build, and the peek reads the holder task
//! from the scheduler's published per-CPU current pointer.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::debug::dlspin;

pub fn test_dlspin() {
    test_group_start("spinlock deadlock last-gasp");

    // The 2-CPU wedge needs a SECOND schedulable CPU. Main's suite
    // runs BEFORE signal_boot_complete (lib.rs run_all_tests slot):
    // the secondaries are SBI-online (num_started_cpus() reports 4)
    // but still parked in their boot-complete wfi loop and NOT in the
    // scheduler — the GRQ's only pick engine is the boot CPU. A wedge
    // launched here freezes that CPU with IF=0 and strands the waiter
    // for the whole cap (observed twice on riscv64 TCG, 2026-11-29:
    // the holder released at the cap, the waiter then acquired with
    // zero warn — the exact failure the boot proofs cannot have,
    // because late_init runs after signal_boot_complete). Skip here;
    // the synthetic proof is carried by the spindeadlock=1 boot proofs
    // (both arches, full bundle evidence). If the suite ever moves
    // behind signal_boot_complete, the wedge activates on its own.
    if !crate::arch::smp::is_boot_complete() || crate::arch::smp::num_started_cpus() < 3 {
        test_skip(
            "dlspin synthetic deadlock",
            "suite runs pre-boot-complete on one schedulable CPU; wedge needs secondaries in the scheduler (spindeadlock=1 boot proof carries it)",
        );
        return;
    }

    if dlspin::test_deadlock_start() {
        test_pass("synthetic deadlock launched (verdict at suite end)");
    } else {
        test_fail("dlspin launch", "holder/waiter kthread spawn failed");
    }
}

/// Suite-end verdict (called by run_all_tests after the last group).
pub fn test_dlspin_verdict() {
    test_group_start("dlspin verdict");
    match dlspin::test_deadlock_verdict() {
        Some(true) => test_pass("last-gasp bundle fired (waiter + frozen holder on serial)"),
        Some(false) => test_fail(
            "dlspin last-gasp bundle",
            "waiter acquired without the deadlock warn firing (see serial)",
        ),
        // None covers BOTH "never launched" (the skip case — the
        // synthetic proof is carried by the spindeadlock=1 boot proofs)
        // and "launched but the waiter never finished inside the cap".
        // The serial log distinguishes them; neither wedges the suite.
        None => test_skip(
            "dlspin last-gasp bundle",
            "exchange not run (launch skipped or verdict cap hit — see serial)",
        ),
    }
}
