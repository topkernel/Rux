//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Wait-queue preemption test (kernel/src/sched/sched.rs `__schedule`,
//! kernel/src/process/wait.rs `prepare_to_wait`).
//!
//! Kernel layer policy (docs/architecture/kernel-layers.md):
//! this module must stay Safe Rust.
#![forbid(unsafe_code)]

//! A task must stay runnable across a preemption that lands between its
//! prepare_to_wait() (it writes the sleeping state and queues the wait
//! entry) and its condition check. The reference's __schedule()
//! deactivates prev only for a voluntary schedule():
//!
//!     if (!(sched_mode & SM_MASK_PREEMPT) && prev_state)
//!             deactivate_task(rq, prev, DEQUEUE_SLEEP | DEQUEUE_NOCLOCK);
//!
//! A waiter dequeued there is lost for good whenever its condition
//! became true BEFORE it queued itself: the condition setter found a
//! running task and skipped the wake, so no wake is pending and none
//! follows. The grace-period kthread is this shape (sync/rcu.rs
//! gp_wait: rcu_gp_cleanup() sets RCU_GP_FLAG_INIT itself and loops
//! straight into the wait); with the kthread parked that way no grace
//! period ever starts again and every exiting task leaks its Task.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::process::wait::WaitQueueHead;

use super::{test_fail, test_group_start, test_pass, test_skip};

static WQ: WaitQueueHead = WaitQueueHead::new();
/// The condition the waiter checks after preparing: already true
/// before every prepare, and nobody wakes after setting it.
static CONDITION: AtomicBool = AtomicBool::new(false);
/// prepare -> preempt -> check rounds the waiter got through.
static ROUNDS: AtomicUsize = AtomicUsize::new(0);
static DONE: AtomicBool = AtomicBool::new(false);

const WANT_ROUNDS: usize = 200;

extern "C" fn preempted_waiter(_arg: *mut core::ffi::c_void) -> i32 {
    let task = match crate::sched::current() {
        Some(t) => t as *mut crate::process::Task,
        None => return 1,
    };
    // The condition setter ran while this task was running: no wake
    // follows it.
    CONDITION.store(true, Ordering::Release);
    for _ in 0..WANT_ROUNDS {
        WQ.prepare_to_wait(task, true, true);
        // A preemption lands here: need_resched is set for this CPU and
        // the preemption point enters the scheduler, with the test
        // thread runnable as the alternative.
        crate::sched::set_need_resched();
        crate::sched::cond_resched();
        // The condition check that prepare_to_wait's contract protects.
        if !CONDITION.load(Ordering::Acquire) {
            WQ.finish_wait(task);
            return 1;
        }
        WQ.finish_wait(task);
        ROUNDS.fetch_add(1, Ordering::Relaxed);
    }
    DONE.store(true, Ordering::Release);
    0
}

pub fn test_wait_preempt() {
    test_group_start("wait-queue preemption");

    // The suite runs with the boot cpu's scheduler tick switched off
    // (kernel.rs: "disable interrupts to avoid interference"); the
    // timeout below is jiffy-based, so run with the tick on and put it
    // back off on every exit (the rcu test's TickGuard shape).
    struct TickGuard;
    impl Drop for TickGuard {
        fn drop(&mut self) {
            crate::arch::trap::disable_timer_interrupt();
        }
    }
    let _tick = TickGuard;
    crate::arch::trap::enable_timer_interrupt();

    CONDITION.store(false, Ordering::Release);
    ROUNDS.store(0, Ordering::Release);
    DONE.store(false, Ordering::Release);
    if crate::process::kthread::kthread_run(
        preempted_waiter,
        core::ptr::null_mut(),
        "wq-preempt-waiter",
    )
    .is_none()
    {
        test_skip("waiter survives preemption between prepare_to_wait and the condition check", "kthread spawn failed (early boot)");
        return;
    }
    // Yield to the waiter until it is done. The waiter re-runs on every
    // yield only while it is still runnable after its preemption.
    let t0 = crate::drivers::timer::get_jiffies();
    let timeout = 10 * crate::drivers::timer::HZ as u64;
    while !DONE.load(Ordering::Acquire) {
        if crate::drivers::timer::get_jiffies().wrapping_sub(t0) > timeout {
            // Parked with no wake pending — the lost wake itself. Clear
            // the condition and wake it so the waiter exits instead of
            // staying parked on the static queue.
            let rounds = ROUNDS.load(Ordering::Relaxed);
            CONDITION.store(false, Ordering::Release);
            let woken = WQ.wake_up_one();
            test_fail(
                "waiter survives preemption between prepare_to_wait and the condition check",
                &alloc::format!(
                    "waiter parked after {} of {} rounds ({} jiffies); a wake_up_one afterwards returned {}",
                    rounds,
                    WANT_ROUNDS,
                    crate::drivers::timer::get_jiffies().wrapping_sub(t0),
                    woken
                ),
            );
            return;
        }
        crate::sched::yield_cpu();
    }
    let rounds = ROUNDS.load(Ordering::Relaxed);
    test_pass(&alloc::format!(
        "waiter survives preemption between prepare_to_wait and the condition check ({} rounds)",
        rounds
    ));
}
