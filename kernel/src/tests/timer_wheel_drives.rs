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

    // baseline snapshot count
    let base = timer::snapshot_timers().len();

    // add a jiffy-armed one-shot far enough out that nothing fires while
    // the test runs (expires = far future jiffies)
    let id = timer::add_timer_wakeup(u64::MAX / 2, 0);
    crate::test_assert!(id != 0, "timer: add_timer_wakeup allocated");

    // snapshot sees it
    let after = timer::snapshot_timers();
    crate::test_assert!(
        after.iter().any(|s| s.id == id),
        "timer: snapshot lists the armed timer"
    );

    // delete it, snapshot shrinks back
    let deleted = timer::del_timer(id);
    crate::test_assert!(deleted, "timer: del_timer on the live id");
    let after_del = timer::snapshot_timers();
    crate::test_assert!(
        !after_del.iter().any(|s| s.id == id),
        "timer: snapshot no longer lists it"
    );
    crate::test_assert!(after_del.len() == base, "timer: count back to baseline");

    // deleting the same id again answers false (exactly-once removal)
    crate::test_assert!(!timer::del_timer(id), "timer: double delete answers false");
}
