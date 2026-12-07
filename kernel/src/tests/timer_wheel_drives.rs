//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Timer-wheel wheel-map drives (tests/timer_wheel_drives.rs).
//!
//! timer.rs's wheel-map (add/del/snapshot) only ran through the
//! nanosleep/timerfd paths; the wheel's own bookkeeping — add a
//! jiffy-armed timer, observe it in snapshot_timers, delete it, confirm
//! the snapshot shrinks — is drivable kernel-side without any process
//! context (the wakeup action targets pid 0 = none, so nothing is
//! woken; the entry is deleted before expiry).

use crate::timer;

pub fn test_timer_wheel_drives() {
    crate::tests::test_group_start("timer: wheel drives");

    // The three reads are one non-preemptible, interrupts-off window
    // (the reference's local_lock_irqsave()). The table is shared: a
    // thread scheduled between two snapshots — the grace-period kthread
    // arms and deletes its wake timer in it — would be counted as this
    // drive's own effect (2026-12-06: with grace periods ending by
    // quiescent-state reports again, the count differed in 2 of 24
    // suite boots, the extra entry being that kthread's wake timer).
    // The verdicts are printed after the window.
    let (id, seen, deleted, gone, counts) = {
        let _pin = crate::percpu::pin_irqsave();
        let base = timer::snapshot_timers().len();

        // A jiffy-armed one-shot far enough out that nothing fires while
        // the test runs (expires = far future jiffies).
        let id = timer::add_timer_wakeup(u64::MAX / 2, 0);
        let after = timer::snapshot_timers();
        let seen = after.iter().any(|s| s.id == id);
        let deleted = timer::del_timer(id);
        let after_del = timer::snapshot_timers();
        let gone = !after_del.iter().any(|s| s.id == id);
        (id, seen, deleted, gone, (base, after.len(), after_del.len()))
    };

    crate::test_assert!(id != 0, "timer: add_timer_wakeup allocated");
    crate::test_assert!(seen, "timer: snapshot lists the armed timer");
    crate::test_assert!(deleted, "timer: del_timer on the live id");
    crate::test_assert!(gone, "timer: snapshot no longer lists it");
    crate::test_assert!(
        counts.2 == counts.0,
        "timer: count back to baseline",
        &alloc::format!(
            "base {} after arm {} after del {}",
            counts.0,
            counts.1,
            counts.2
        )
    );

    // deleting the same id again answers false (exactly-once removal)
    crate::test_assert!(!timer::del_timer(id), "timer: double delete answers false");
}
