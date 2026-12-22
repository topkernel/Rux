//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! loom interleaving harness over the extracted sleeping-mutex protocol
//! (mutex_model.rs).
//!
//! # Run
//!
//! ```sh
//! cd kernel/verify
//! RUSTFLAGS="--cfg loom" cargo test --features loom --lib sync::mutex_loom
//! ```
//!
//! Compiled ONLY with `--cfg loom` (see sync/mod.rs); the plain cargo
//! test / cargo kani / cargo miri paths never build this file.
//!
//! # Model (what is faithful, what is elided)
//!
//! The driver re-implements the control flow of `SleepMutex::lock_inner`,
//! `release`, `unlock_slowpath`, `handoff` and `release_if_owner`
//! around the SHARED, sync-checked steps (`MutexState::try_step`,
//! `unlock_step`, `handoff_step`, `owns`), checked with the shared
//! invariant checker at every step. Environment mapping:
//!
//! - `owner: AtomicUsize` -> `loom::sync::atomic::AtomicUsize`. Every
//!   exchange is a scheduling point.
//! - `wait_lock: Spinlock<WaitList>` -> `loom::sync::Mutex<VecDeque<u32>>`
//!   (loom explores interleavings at lock granularity; the spinlock
//!   itself is covered by spinlock_test.rs). The queue bits of the owner
//!   word follow the list as in the kernel: set by the waiter that makes
//!   the list non-empty, cleared by the one that empties it.
//! - The task's sleep state, `set_state_mb`, `schedule()` and
//!   `wake_up_process()` -> one state word and one condvar per task
//!   (`Park`). `set_state_mb(sleeping)` writes sleeping; `schedule()`
//!   blocks until the state is running; `wake_up_process` makes a
//!   SLEEPING task running and leaves a running one alone (the kernel's
//!   wake path refuses RUNNING targets). A wake that lands between a
//!   sleeper's `set_state_mb` and its `schedule()` makes that
//!   `schedule()` return at once, which is what the kernel's wake path
//!   does for a target still linked on its run queue (the R42 arm of
//!   wake_up_enqueue_opt).
//! - The optimistic spin is elided: it retries the same try without
//!   touching protocol state, and when it gives up the loop goes where
//!   it goes here.
//! - RT mode is elided (it changes WHICH waiter an unlock hands the lock
//!   to; the hand-off itself is the same step).
//! - No timer of any kind. A waiter is woken by an unlock or takes the
//!   lock itself; loom fails the run when every thread is blocked, so a
//!   free lock with a parked waiter is a failure here, not a bounded
//!   stall.
//!
//! # Checked properties
//!
//! - INV-M0..M4 at every step (`step_violation`).
//! - INV-M6 (liveness): no interleaving ends with the lock free and a
//!   waiter parked: loom reports a deadlock, the scenarios end with
//!   `assert_released` (owner word 0, no nesting level, empty list, no
//!   sleeping task).
//! - Mutual exclusion at the scenario level (a shared in-section counter
//!   asserted to be exactly 1 between lock and unlock).
//!
//! # The planted bug
//!
//! `LegacyMutex` is the protocol the kernel had until 2026-12-19
//! (`mutex_model::legacy`). The last scenario runs the shape that
//! stranded the file system's big lock (an owner in a nested section and
//! two contenders) on it and must end in the deadlock; the same shape
//! on `LoomMutex` is the scenario before it and must be clean.

#![cfg(loom)]

use loom::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use loom::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::collections::VecDeque;

use super::mutex_model::{
    legacy, representable, step_violation, word, MutexState, Step, Unlock, FLAG_HANDOFF, FLAG_WAITERS, QUEUE_FLAGS,
};

/// One task's sleep state and its park: the scheduler's part.
struct Park {
    /// True while the task's state is a sleeping one.
    sleeping: Mutex<bool>,
    cv: Condvar,
}

impl Park {
    fn new() -> Self {
        Self {
            sleeping: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    /// `Task::set_state_mb` with a sleeping state.
    fn set_sleeping(&self) {
        *self.sleeping.lock().unwrap() = true;
    }

    /// `Task::set_state` with RUNNING, by the task itself.
    fn set_running(&self) {
        *self.sleeping.lock().unwrap() = false;
    }

    /// `schedule()`: returns once the state is running again.
    fn schedule(&self) {
        let mut sleeping = self.sleeping.lock().unwrap();
        while *sleeping {
            sleeping = self.cv.wait(sleeping).unwrap();
        }
    }

    /// `wake_up_process()`: a sleeping task becomes running; a running
    /// task is left alone.
    fn wake(&self) {
        let mut sleeping = self.sleeping.lock().unwrap();
        *sleeping = false;
        drop(sleeping);
        self.cv.notify_all();
    }
}

/// The kernel's sleeping mutex. Park slots are pre-allocated; the pids
/// are 1..=tasks (loom has no stable thread-identity query across
/// exploration, so the harness passes the pid explicitly; pid 0 is the
/// caller without a task in the protocol, which no scenario uses).
struct LoomMutex {
    owner: AtomicUsize,
    /// The owner's nesting level, one word per task (the kernel has one;
    /// only the owner writes it).
    depth: Vec<AtomicU32>,
    /// `wait_lock` and the wait list.
    queue: Mutex<VecDeque<u32>>,
    tasks: Vec<Park>,
}

impl LoomMutex {
    fn new(tasks: u32) -> Self {
        Self {
            owner: AtomicUsize::new(0),
            depth: (0..=tasks).map(|_| AtomicU32::new(0)).collect(),
            queue: Mutex::new(VecDeque::new()),
            tasks: (0..=tasks).map(|_| Park::new()).collect(),
        }
    }

    /// `SleepMutex::trylock`: `Ok(true)`, the caller owns the lock;
    /// `Ok(false)`, it demanded the hand-off; `Err`, refused.
    fn trylock(&self, pid: u32, handoff: bool) -> Result<bool, ()> {
        let mut owner = 0;
        loop {
            assert!(
                representable(owner) && step_violation(owner, pid, handoff).is_none(),
                "owner {owner:#x} pid {pid} handoff {handoff}: {:?}",
                step_violation(owner, pid, handoff)
            );
            match MutexState::try_step(owner, pid, handoff) {
                Step::Recurse => {
                    self.depth[pid as usize].fetch_add(1, Ordering::Relaxed);
                    return Ok(true);
                }
                Step::Fail => return Err(()),
                Step::Exchange { word, taken } => {
                    match self
                        .owner
                        .compare_exchange(owner, word, Ordering::Acquire, Ordering::Relaxed)
                    {
                        Ok(_) => {
                            if taken {
                                self.depth[pid as usize].store(1, Ordering::Relaxed);
                            }
                            return Ok(taken);
                        }
                        Err(actual) => owner = actual,
                    }
                }
            }
        }
    }

    /// Leave the wait list under its lock; the queue bits go with the
    /// last waiter.
    fn leave(&self, list: &mut MutexGuard<'_, VecDeque<u32>>, pid: u32) {
        list.retain(|&p| p != pid);
        if list.is_empty() {
            self.owner.fetch_and(!QUEUE_FLAGS, Ordering::Relaxed);
        }
    }

    /// `SleepMutex::lock_inner`. With `kill`, `lock_killable`: the waiter
    /// leaves the list when the flag is set. Returns whether the lock is
    /// held.
    fn lock_inner(&self, pid: u32, kill: Option<&AtomicBool>) -> bool {
        if self.trylock(pid, false) == Ok(true) {
            return true;
        }
        {
            let mut list = self.queue.lock().unwrap();
            if self.trylock(pid, false) == Ok(true) {
                return true;
            }
            list.push_back(pid);
            if list.front() == Some(&pid) {
                self.owner.fetch_or(FLAG_WAITERS, Ordering::Relaxed);
            }
            self.tasks[pid as usize].set_sleeping();
        }
        loop {
            {
                let mut list = self.queue.lock().unwrap();
                if self.trylock(pid, false) == Ok(true) {
                    self.leave(&mut list, pid);
                    self.tasks[pid as usize].set_running();
                    return true;
                }
                if let Some(kill) = kill {
                    if kill.load(Ordering::SeqCst) {
                        self.tasks[pid as usize].set_running();
                        self.leave(&mut list, pid);
                        return false;
                    }
                }
            }
            self.tasks[pid as usize].schedule();
            let first = {
                let list = self.queue.lock().unwrap();
                list.front() == Some(&pid)
            };
            self.tasks[pid as usize].set_sleeping();
            if self.trylock(pid, first) == Ok(true) {
                let mut list = self.queue.lock().unwrap();
                self.leave(&mut list, pid);
                self.tasks[pid as usize].set_running();
                return true;
            }
        }
    }

    /// `SleepMutex::release`.
    fn unlock(&self, pid: u32) {
        let nesting = self.depth[pid as usize].load(Ordering::Relaxed);
        if nesting == 0 {
            return;
        }
        if nesting > 1 {
            self.depth[pid as usize].store(nesting - 1, Ordering::Relaxed);
            return;
        }
        self.depth[pid as usize].store(0, Ordering::Relaxed);
        let owner = match self
            .owner
            .compare_exchange(word(pid), 0, Ordering::Release, Ordering::Relaxed)
        {
            Ok(_) => return,
            Err(actual) => actual,
        };
        assert!(
            MutexState::owns(owner, pid),
            "SLEEPMUTEX-RELEASE-NOT-OWNER: pid {pid}, word {owner:#x}"
        );
        self.unlock_slowpath(owner);
    }

    /// `SleepMutex::unlock_slowpath`. The first waiter is woken, and
    /// with the hand-off demanded made the owner.
    fn unlock_slowpath(&self, mut owner: usize) {
        loop {
            match MutexState::unlock_step(owner) {
                Unlock::Handoff => break,
                Unlock::Release { word, waiters } => {
                    match self
                        .owner
                        .compare_exchange(owner, word, Ordering::Release, Ordering::Relaxed)
                    {
                        Ok(_) => {
                            if !waiters {
                                return;
                            }
                            break;
                        }
                        Err(actual) => owner = actual,
                    }
                }
            }
        }
        let list = self.queue.lock().unwrap();
        let next = list.front().copied();
        if owner & FLAG_HANDOFF != 0 {
            self.handoff(next.unwrap_or(0));
        }
        if let Some(next) = next {
            self.tasks[next as usize].wake();
        }
    }

    /// `SleepMutex::handoff`.
    fn handoff(&self, pid: u32) {
        let mut owner = self.owner.load(Ordering::Relaxed);
        loop {
            match self.owner.compare_exchange(
                owner,
                MutexState::handoff_step(owner, pid),
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => owner = actual,
            }
        }
    }

    /// `SleepMutex::release_if_owner` (do_exit).
    fn exit_release(&self, pid: u32) {
        let owner = self.owner.load(Ordering::Relaxed);
        if !MutexState::owns(owner, pid) {
            return;
        }
        self.depth[pid as usize].store(0, Ordering::Relaxed);
        self.unlock_slowpath(owner);
    }

    /// The lock and every task are back where they started.
    fn assert_released(&self) {
        assert_eq!(self.owner.load(Ordering::SeqCst), 0, "the owner word is not clean");
        for (i, d) in self.depth.iter().enumerate() {
            assert_eq!(d.load(Ordering::SeqCst), 0, "pid {i} keeps a nesting level");
        }
        assert!(self.queue.lock().unwrap().is_empty(), "a waiter is left on the list");
        for (i, t) in self.tasks.iter().enumerate() {
            assert!(!*t.sleeping.lock().unwrap(), "pid {i} is left sleeping");
        }
    }
}

fn lock(m: &LoomMutex, pid: u32) {
    assert!(m.lock_inner(pid, None), "lock() must return with the lock held");
}

fn in_section(crit: &AtomicUsize) {
    let n = crit.fetch_add(1, Ordering::SeqCst) + 1;
    assert_eq!(n, 1, "mutual exclusion violated: {n} tasks in the section");
    let n = crit.fetch_sub(1, Ordering::SeqCst) - 1;
    assert_eq!(n, 0, "mutual exclusion violated: {n} tasks in the section");
}

/// One lock/unlock cycle with the mutual-exclusion assertion.
fn cycle(m: &LoomMutex, crit: &AtomicUsize, pid: u32) {
    lock(m, pid);
    in_section(crit);
    m.unlock(pid);
}

/// A nested section: the shape of the file system's big lock, whose
/// helpers take the lock again inside.
fn nested(m: &LoomMutex, crit: &AtomicUsize, pid: u32) {
    lock(m, pid);
    in_section(crit);
    lock(m, pid);
    in_section(crit);
    m.unlock(pid);
    m.unlock(pid);
}

fn spawn(
    m: &Arc<LoomMutex>,
    crit: &Arc<AtomicUsize>,
    f: impl FnOnce(&LoomMutex, &AtomicUsize) + Send + 'static,
) -> loom::thread::JoinHandle<()> {
    let m = m.clone();
    let crit = crit.clone();
    loom::thread::Builder::new()
        .spawn(move || f(&m, &crit))
        .unwrap()
}

/// The preemption bound of every scenario: up to three involuntary
/// switches per execution, on top of every switch at a scheduling point
/// and at a block. Without a bound loom's default is unbounded, and
/// these scenarios do not finish.
///
/// `LOOM_MAX_PREEMPTIONS` in the environment replaces the three (loom
/// reads it into the builder's `preemption_bound` field, which is a
/// field, not a method).
const PREEMPTIONS: usize = 3;

fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut builder = loom::model::Builder::new();
    if builder.preemption_bound.is_none() {
        builder.preemption_bound = Some(PREEMPTIONS);
    }
    builder.check(f);
}

/// `rounds` cycles as task `pid`.
fn rounds(m: &LoomMutex, crit: &AtomicUsize, pid: u32, rounds: usize) {
    for _ in 0..rounds {
        cycle(m, crit, pid);
    }
}

/// S1: two tasks, one round each, through the full wait loop.
#[test]
fn two_tasks_one_round() {
    model(|| {
        let m = Arc::new(LoomMutex::new(2));
        let crit = Arc::new(AtomicUsize::new(0));
        let a = spawn(&m, &crit, |m, c| cycle(m, c, 1));
        let b = spawn(&m, &crit, |m, c| cycle(m, c, 2));
        a.join().unwrap();
        b.join().unwrap();
        m.assert_released();
    });
}

/// S1b: the holder comes round again. After its first unlock the woken
/// waiter may not have run yet: the holder may take the free lock ahead
/// of it, and the waiter, first in the list, must then demand the
/// hand-off and get the lock from the holder's second unlock.
#[test]
fn holder_retakes_ahead_of_the_woken_waiter() {
    model(|| {
        let m = Arc::new(LoomMutex::new(2));
        let crit = Arc::new(AtomicUsize::new(0));
        let a = spawn(&m, &crit, |m, c| rounds(m, c, 1, 2));
        let b = spawn(&m, &crit, |m, c| cycle(m, c, 2));
        a.join().unwrap();
        b.join().unwrap();
        m.assert_released();
    });
}

/// S2: three tasks, one round each.
#[test]
fn three_tasks_one_round() {
    model(|| {
        let m = Arc::new(LoomMutex::new(3));
        let crit = Arc::new(AtomicUsize::new(0));
        let a = spawn(&m, &crit, |m, c| cycle(m, c, 1));
        let b = spawn(&m, &crit, |m, c| cycle(m, c, 2));
        let d = spawn(&m, &crit, |m, c| cycle(m, c, 3));
        a.join().unwrap();
        b.join().unwrap();
        d.join().unwrap();
        m.assert_released();
    });
}

/// S3: an owner in a nested section and two contenders, one round each.
/// This is the shape that stranded the big lock in the old protocol (the
/// scenario `legacy_nested_release_strands` below).
#[test]
fn nested_section_with_two_contenders() {
    model(|| {
        let m = Arc::new(LoomMutex::new(3));
        let crit = Arc::new(AtomicUsize::new(0));
        let a = spawn(&m, &crit, |m, c| nested(m, c, 1));
        let b = spawn(&m, &crit, |m, c| cycle(m, c, 2));
        let d = spawn(&m, &crit, |m, c| cycle(m, c, 3));
        a.join().unwrap();
        b.join().unwrap();
        d.join().unwrap();
        m.assert_released();
    });
}

/// S4: a task holding a nested section "dies" (do_exit's force-release
/// at nesting level 2); the contender must still get the lock.
#[test]
fn recursion_and_exit_release() {
    model(|| {
        let m = Arc::new(LoomMutex::new(2));
        let crit = Arc::new(AtomicUsize::new(0));
        let a = spawn(&m, &crit, |m, c| {
            lock(m, 1);
            lock(m, 1);
            in_section(c);
            m.exit_release(1);
        });
        let b = spawn(&m, &crit, |m, c| cycle(m, c, 2));
        a.join().unwrap();
        b.join().unwrap();
        m.assert_released();
    });
}

/// S5: a caller that cannot sleep (the no-task degradation: a bare try
/// loop) beside a sleeper. It may take the lock ahead of the woken
/// waiter; the first waiter's demand must still get it through.
#[test]
fn non_sleeping_spinner_plus_a_sleeper() {
    model(|| {
        let m = Arc::new(LoomMutex::new(2));
        let crit = Arc::new(AtomicUsize::new(0));
        let spinner = spawn(&m, &crit, |m, c| {
            for _ in 0..3 {
                if m.trylock(2, false) == Ok(true) {
                    in_section(c);
                    m.unlock(2);
                }
                loom::thread::yield_now();
            }
        });
        let a = spawn(&m, &crit, |m, c| cycle(m, c, 1));
        spinner.join().unwrap();
        a.join().unwrap();
        m.assert_released();
    });
}

/// S6: a killable waiter is killed while it is queued, beside a holder.
/// The lock must come out clean whichever way the killed waiter leaves
/// (with the lock, or without it).
#[test]
fn killable_waiter_leaves_the_queue() {
    model(|| {
        let m = Arc::new(LoomMutex::new(3));
        let crit = Arc::new(AtomicUsize::new(0));
        let kill = Arc::new(AtomicBool::new(false));
        let a = spawn(&m, &crit, |m, c| cycle(m, c, 1));
        let kb = kill.clone();
        let b = spawn(&m, &crit, move |m, c| {
            if m.lock_inner(2, Some(&kb)) {
                in_section(c);
                m.unlock(2);
            }
        });
        let kc = kill.clone();
        let d = spawn(&m, &crit, move |m, c| {
            loom::thread::yield_now();
            kc.store(true, Ordering::SeqCst);
        });
        a.join().unwrap();
        b.join().unwrap();
        d.join().unwrap();
        m.assert_released();
    });
}

// ==================== The planted bug: the protocol until 2026-12-19 ====================

/// The protocol the kernel had (`mutex_model::legacy`): the wait queue
/// of the old `release`, its wake at every nesting level, and the
/// hand-off epoch. The park is the scheduler's part as above.
struct LegacyMutex {
    st: Mutex<legacy::TokenMutexState>,
    /// The old wait queue: FIFO, exclusive; a wake pops the first entry.
    queue: Mutex<VecDeque<u32>>,
    tasks: Vec<Park>,
}

impl LegacyMutex {
    fn new(tasks: u32) -> Self {
        Self {
            st: Mutex::new(legacy::TokenMutexState::new()),
            queue: Mutex::new(VecDeque::new()),
            tasks: (0..=tasks).map(|_| Park::new()).collect(),
        }
    }

    /// `SleepMutex::lock_inner` as it was: the token spend after a wake,
    /// the fair try, `prepare_to_wait`, the registration with the epoch
    /// snapshot, then the park.
    fn lock_held(&self, pid: u32) -> bool {
        if self.st.lock().unwrap().try_acquire_or_recurse_fair(pid) {
            return true;
        }
        let mut counted = false;
        let mut woken_retry = false;
        loop {
            if woken_retry {
                if self.st.lock().unwrap().try_acquire_wake_token(pid) {
                    return true;
                }
                woken_retry = false;
            }
            if self.st.lock().unwrap().try_acquire_or_recurse_fair(pid) {
                return true;
            }
            // prepare_to_wait.
            self.queue.lock().unwrap().push_back(pid);
            self.tasks[pid as usize].set_sleeping();
            let my_epoch = self.st.lock().unwrap().handoff_epoch;
            let take = {
                let mut st = self.st.lock().unwrap();
                let mut c = counted;
                let take = st.register_and_recheck(pid, &mut c, my_epoch);
                counted = c;
                take
            };
            if take {
                self.queue.lock().unwrap().retain(|&p| p != pid);
                self.tasks[pid as usize].set_running();
                return true;
            }
            // The detector. In this protocol only an owner's release
            // wakes a waiter, and a fresh caller is gated while any
            // waiter is counted: a waiter that parks behind a FREE lock
            // is never woken again (the anti-starve timer that used to
            // bound this was removed on 2026-12-11).
            if !self.st.lock().unwrap().locked {
                let st = self.st.lock().unwrap();
                panic!(
                    "STRAND: waiter {pid} parks behind a free lock (counted waiters {}, hand-off epoch {} snapshot {})",
                    st.waiters, st.handoff_epoch, my_epoch
                );
            }
            self.tasks[pid as usize].schedule();
            // finish_wait.
            self.queue.lock().unwrap().retain(|&p| p != pid);
            woken_retry = true;
        }
    }

    /// `SleepMutex::release` as it was: one nesting level less, then
    /// `wake_up_one` at EVERY level; a wake that finds the queue empty
    /// moves the hand-off epoch.
    fn unlock(&self, pid: u32) {
        self.st.lock().unwrap().release_outermost();
        let woken = self.queue.lock().unwrap().pop_front();
        match woken {
            Some(first) => self.tasks[first as usize].wake(),
            None => self.st.lock().unwrap().note_dropped_handoff(),
        }
    }
}

/// The strand of 2026-12-19 in the old protocol. The owner is in a
/// nested section; its inner release wakes the first contender for
/// nothing, the outer release finds the queue empty, and a contender
/// that registers between the moved epoch and the woken one's
/// registration makes both park behind the free lock. The model refuses
/// to park behind a free lock and names the state instead; this test
/// PASSES when loom reaches that interleaving.
#[test]
#[should_panic(expected = "STRAND: waiter")]
fn legacy_nested_release_strands() {
    model(|| {
        let m = Arc::new(LegacyMutex::new(3));
        let ma = m.clone();
        let a = loom::thread::Builder::new()
            .spawn(move || {
                assert!(ma.lock_held(1));
                assert!(ma.lock_held(1));
                ma.unlock(1);
                ma.unlock(1);
            })
            .unwrap();
        let mb = m.clone();
        let b = loom::thread::Builder::new()
            .spawn(move || {
                assert!(mb.lock_held(2));
                mb.unlock(2);
            })
            .unwrap();
        let mc = m.clone();
        let c = loom::thread::Builder::new()
            .spawn(move || {
                assert!(mc.lock_held(3));
                mc.unlock(3);
            })
            .unwrap();
        a.join().unwrap();
        b.join().unwrap();
        c.join().unwrap();
    });
}
