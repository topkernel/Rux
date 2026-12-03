//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! RCU grace-period tests (kernel/src/sync/rcu.rs).
//!
//! Kernel layer policy (docs/architecture/kernel-layers.md):
//! this module must stay Safe Rust.
#![forbid(unsafe_code)]

//! What these pin down is the one property a grace period exists for:
//! nothing call_rcu() frees is touched until every cpu has passed a
//! quiescent state that came after the queueing. The reader in the
//! exclusion test holds its section for 150 ms with interrupts off (the
//! smp_call_function IPI context), so the callback must not run inside it.
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::sync::rcu::{call_rcu, poll_state_synchronize_rcu, start_poll_synchronize_rcu, synchronize_rcu, RcuHead};

static HEAD: RcuHead = RcuHead::new();
static CB_RUNS: AtomicUsize = AtomicUsize::new(0);
static CB_JIFFIES: AtomicU64 = AtomicU64::new(0);

fn count_cb(_head: *mut RcuHead) {
    CB_JIFFIES.store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
    CB_RUNS.fetch_add(1, Ordering::Relaxed);
}

fn now() -> u64 {
    crate::drivers::timer::get_jiffies()
}

/// Wait up to `max_jiffies` for `f`; false on timeout.
fn wait_until(max_jiffies: u64, f: impl Fn() -> bool) -> bool {
    let deadline = now().wrapping_add(max_jiffies);
    while !f() {
        if (now() as i64).wrapping_sub(deadline as i64) >= 0 {
            return false;
        }
        // A quiescent point of this cpu between polls: the grace period
        // needs this cpu's report as much as any other's.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
    }
    true
}

// The reader side of the exclusion test: runs on a remote cpu, inside
// the smp_call_function IPI, with a read-side section held across a long
// preempt-disabled spin.
#[cfg(feature = "x86_64")]
static READER_STARTED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "x86_64")]
static READER_END_JIFFIES: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "x86_64")]
static READER_MAGIC_SEEN: AtomicU64 = AtomicU64::new(0);

#[cfg(feature = "x86_64")]
const MAGIC: u64 = 0x5243_5552_4341_4c4c; // "RCURCALL"

#[cfg(feature = "x86_64")]
fn remote_reader(_info: *mut core::ffi::c_void) {
    READER_STARTED.store(true, Ordering::Release);
    crate::sync::rcu::rcu_read_lock();
    // The "object": while the section is held its content must not be
    // reclaimed. The callback's run count is the object here — the
    // reader samples it before and after the spin.
    let before = CB_RUNS.load(Ordering::Relaxed);
    let t0 = crate::drivers::timer::monotonic_ns_since_boot();
    while crate::drivers::timer::monotonic_ns_since_boot().saturating_sub(t0) < 150_000_000 {
        core::hint::spin_loop();
    }
    let after = CB_RUNS.load(Ordering::Relaxed);
    // MAGIC in the upper half means "unchanged"; a callback that ran
    // inside the section leaves the lower half non-zero.
    let mut seen = MAGIC;
    if after != before {
        seen |= after as u64;
    }
    READER_MAGIC_SEEN.store(seen, Ordering::Relaxed);
    crate::sync::rcu::rcu_read_unlock();
    READER_END_JIFFIES.store(now(), Ordering::Release);
}

pub fn test_rcu() {
    test_group_start("rcu");

    // The suite runs with the boot cpu's scheduler tick switched off
    // (kernel.rs: "disable interrupts to avoid interference"). A grace
    // period is driven by the tick — rcu_sched_clock_irq() is what raises
    // the RCU softirq and reports this cpu's quiescent state — so the test
    // runs with the tick on and puts it back off on every exit.
    struct TickGuard;
    impl Drop for TickGuard {
        fn drop(&mut self) {
            crate::arch::trap::disable_timer_interrupt();
        }
    }
    let _tick = TickGuard;
    crate::arch::trap::enable_timer_interrupt();

    let me = crate::arch::cpu_id() as usize;
    let cpus = crate::config::MAX_CPUS;

    // ---- 1. synchronize_rcu(): a grace period completes and the
    // polled cookie that was taken before it is satisfied afterwards.
    let before = start_poll_synchronize_rcu();
    if poll_state_synchronize_rcu(before) {
        // A grace period may have completed between the snapshot and the
        // poll only if one was already in flight; either way the wait
        // below is what counts.
    }
    let t0 = now();
    synchronize_rcu();
    let dt = now().wrapping_sub(t0);
    if poll_state_synchronize_rcu(before) {
        test_pass(&alloc::format!("synchronize_rcu: grace period completed in {} jiffies", dt));
    } else {
        test_fail(
            "synchronize_rcu: grace period recorded as done afterwards",
            &alloc::format!("returned in {} jiffies but the grace period it waited for is not done", dt),
        );
    }

    // ---- 2. call_rcu(): the callback runs, once, after a grace period.
    CB_RUNS.store(0, Ordering::Relaxed);
    let qj = now();
    call_rcu(&raw const HEAD, count_cb);
    if wait_until(600, || CB_RUNS.load(Ordering::Relaxed) == 1) {
        let cb_at = CB_JIFFIES.load(Ordering::Relaxed);
        if cb_at >= qj && CB_RUNS.load(Ordering::Relaxed) == 1 {
            test_pass(&alloc::format!(
                "call_rcu: callback invoked once, {} jiffies after queueing",
                cb_at.wrapping_sub(qj)
            ));
        } else {
            test_fail("call_rcu: callback invoked once", "callback accounting inconsistent");
        }
    } else {
        test_fail(
            "call_rcu: callback invoked once",
            &alloc::format!("not invoked within 600 jiffies (runs={})", CB_RUNS.load(Ordering::Relaxed)),
        );
    }

    // ---- 3. The exclusion: a remote cpu holding a read-side section
    // across a 30 ms preempt-disabled spin keeps the callback from
    // running until the section is over.
    // The asynchronous remote call the test needs exists on x86_64 only
    // (smp_call_function_timeout); the other arches' smp_call_function
    // waits for completion, which would end the reader before the queue.
    #[cfg(not(feature = "x86_64"))]
    {
        test_skip("rcu reader exclusion", "needs smp_call_function_timeout");
        let _ = (me, cpus);
    }
    #[cfg(feature = "x86_64")]
    {
    let other = (0..cpus).find(|&c| c != me && crate::sched::sched::cpu_online(c));
    let other = match other {
        Some(c) => c,
        None => {
            test_skip("rcu reader exclusion", "no second online cpu");
            return;
        }
    };
    READER_STARTED.store(false, Ordering::Relaxed);
    READER_END_JIFFIES.store(0, Ordering::Relaxed);
    CB_RUNS.store(0, Ordering::Relaxed);
    // The IPI waits for completion; the short timeout hands the reader
    // back to its own cpu while the section is still held.
    let _ = crate::arch::ipi::smp_call_function_timeout(other, remote_reader, core::ptr::null_mut(), 1);
    // The call returns on its short timeout while the reader is still
    // held; make sure it actually began before queueing the callback.
    if !wait_until(50, || READER_STARTED.load(Ordering::Acquire) && READER_END_JIFFIES.load(Ordering::Acquire) == 0) {
        test_skip("rcu reader exclusion", "remote cpu did not take the IPI in time");
        return;
    }
    call_rcu(&raw const HEAD, count_cb);
    if wait_until(600, || CB_RUNS.load(Ordering::Relaxed) == 1) {
        let cb_at = CB_JIFFIES.load(Ordering::Relaxed);
        let r_end = READER_END_JIFFIES.load(Ordering::Acquire);
        let seen = READER_MAGIC_SEEN.load(Ordering::Relaxed);
        if seen != MAGIC {
            test_fail(
                "rcu reader exclusion",
                "the callback ran inside a preempt-disabled RCU read-side section",
            );
        } else if cb_at < r_end {
            test_fail(
                "rcu reader exclusion",
                &alloc::format!("callback at {} preceded the reader's unlock at {}", cb_at, r_end),
            );
        } else {
            test_pass(&alloc::format!(
                "rcu reader exclusion: callback ran {} jiffies after the remote reader's unlock",
                cb_at.wrapping_sub(r_end)
            ));
        }
    } else {
        test_fail("rcu reader exclusion", "callback never ran");
    }
    }
}
