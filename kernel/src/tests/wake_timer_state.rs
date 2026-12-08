//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The three answers of `timer::wake_timer_state` — the scheduler's
//! park-check view of a sleeper's wake timer (tests/wake_timer_state.rs).
//!
//! The sweep takes a due timer out of the wheel under the timer lock and
//! wakes its sleeper only after releasing that lock. The park check
//! used to ask only whether the entry was still in the wheel, so a wake
//! timer that a fire had just taken read as lost while its wake was on
//! its way; three boots panicked in NSLPARK-DEAD-TIMER on that
//! (2026-12-06 and 2026-12-07). The sweep now publishes a fired wake
//! timer's id in the critical section that removes the entry.
//!
//! Registered on x86_64 only — the reason is at the call site in
//! `run_all_tests` (tests/mod.rs).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use crate::process::task::TaskState;
use crate::timer::{self, WakeTimerState};

/// The sleeper the fired wake timer is aimed at. It parks once and
/// exits when something wakes it — the timer, or `kthread_stop`.
extern "C" fn sleeper_probe_fn(_arg: *mut core::ffi::c_void) -> i32 {
    if let Some(cur) = crate::sched::current() {
        cur.set_state(TaskState::new(TaskState::INTERRUPTIBLE));
    }
    crate::sched::schedule();
    0
}

/// Wait up to half a second (far more than one tick) for `cond`, without
/// calling the scheduler: the test runner is a pid-0 context, which a
/// voluntary `schedule()` parks for as long as another task stays
/// runnable. The timer work being waited for runs in interrupt context.
fn wait_until(cond: impl Fn() -> bool) -> bool {
    let t0 = crate::drivers::timer::read_time();
    while !cond() && crate::drivers::timer::read_time().saturating_sub(t0) < 5_000_000 {}
    cond()
}

pub fn test_wake_timer_state() {
    crate::tests::test_group_start("timer: wake timer state");

    // A wake timer carries a pid, and this kernel's test runner has pid 0
    // (an arm for pid 0 delivers nothing), so the fired timer needs a
    // real task to aim at.
    let Some(probe) = crate::process::kthread::kthread_run(
        sleeper_probe_fn,
        core::ptr::null_mut(),
        "wakeprobe",
    ) else {
        crate::tests::test_skip("timer: wake timer state", "kthread spawn failed");
        return;
    };

    // Armed and far in the future: pending. Deleted by its owner: gone
    // with no fire — the one case the park check panics on.
    let far_id = timer::add_timer_wakeup(u64::MAX / 2, 0);
    let far_pending = far_id != 0 && timer::wake_timer_state(far_id) == WakeTimerState::Pending;
    let far_deleted = timer::del_timer(far_id);
    let far_gone = timer::wake_timer_state(far_id) == WakeTimerState::Gone;

    // The sleeper parks; the wheel takes a precise wake timer whose
    // deadline has passed on its next pass (the timer interrupt's fast
    // path, or any CPU's tick) and the delivery wakes it.
    let parked = wait_until(|| probe.state().is_interruptible());
    let due_id = timer::add_timer_wakeup_hres(
        0,
        crate::drivers::timer::read_time(),
        probe.pid(),
    );
    let taken = due_id != 0 && wait_until(|| !timer::timer_pending(due_id));
    let due_fired = due_id != 0 && timer::wake_timer_state(due_id) == WakeTimerState::Fired;

    // An id no arm ever returned.
    let unknown_gone = timer::wake_timer_state(u64::MAX - 1) == WakeTimerState::Gone;

    // The sleeper exits on its own once woken; kthread_stop only collects
    // it (and wakes it, had the timer not).
    let _ = crate::process::kthread::kthread_stop(probe);

    crate::test_assert!(far_id != 0, "timer: a wake timer is armed");
    crate::test_assert!(far_pending, "timer: an armed wake timer is Pending");
    crate::test_assert!(far_deleted, "timer: its owner deletes it");
    crate::test_assert!(
        far_gone,
        "timer: a deleted wake timer is Gone (no fire took it — the park check panics on this one)"
    );
    crate::test_assert!(parked, "timer: the sleeper parks");
    crate::test_assert!(due_id != 0, "timer: a due precise wake timer is armed");
    crate::test_assert!(
        taken,
        "timer: the wheel takes a wake timer whose deadline has passed"
    );
    crate::test_assert!(
        due_fired,
        "timer: a wake timer the sweep took is Fired, not Gone (its wake is on its way)"
    );
    crate::test_assert!(unknown_gone, "timer: an id that was never armed is Gone");
}
