//! The report lock of `debug/oops.rs`: the owner is not preemptible
//! while it holds the lock.
//!
//! The lock's owner check keys on the CPU id, so it proves a nesting
//! only while the owner cannot be switched out. On 2026-12-18 a
//! multithreaded SIGSEGV storm lost a CPU: the owner was preempted,
//! `DIE_OWNER` stayed at that CPU, and the next task faulting there took
//! the nested branch, which parks a CPU for good. The reproducer is the
//! guest probe of the ltp-autoreap worktree; this test is the rule
//! itself, on any architecture.

/// The report lock's owner runs with preemption off for as long as it
/// holds the lock (the reference's `oops_begin`..`oops_end` pair keeps
/// local interrupts off). The owner check keys on the CPU, so a preempted
/// owner would send the next task faulting on that CPU down the nested
/// branch, which parks the CPU for good.
pub fn test_report_lock_holder_not_preemptible() {
    use crate::debug::oops::{die_lock_enter, die_lock_exit, die_lock_held};
    use crate::interrupt::preempt::preempt_count;
    use crate::tests::{test_fail, test_group_start};

    const NAME: &str = "debug: the report lock is held with preemption off";
    test_group_start(NAME);

    let before = preempt_count();
    if die_lock_enter() {
        test_fail(NAME, "a lone caller was taken for a nested report");
        return;
    }
    let held = preempt_count();
    let was_held = die_lock_held();
    die_lock_exit();
    if !was_held {
        test_fail(NAME, "the report lock was not taken");
        return;
    }
    if held == before {
        test_fail(NAME, "the report lock was held with preemption enabled");
        return;
    }
    if preempt_count() != before {
        test_fail(NAME, "the preemption count was not restored with the lock");
        return;
    }
    if die_lock_held() {
        test_fail(NAME, "report lock still held after die_lock_exit");
        return;
    }
    crate::tests::test_pass(NAME);
}
