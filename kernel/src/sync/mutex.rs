//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Sleeping mutex: the reference kernel's `struct mutex`
//! (kernel/locking/mutex.c), with the two additions this kernel needs:
//! recursion by the owner, and the hand-over to an RT-class waiter with
//! its priority inheritance.
//!
//! # Shape
//!
//! One word, `owner`, holds the owner's pid and the flag bits:
//! - `FLAG_WAITERS`: the wait list is not empty; an unlock has to look
//!   at it.
//! - `FLAG_HANDOFF`: a waiter asked for the lock (the first one, or on
//!   an `rt` lock an RT-class one). The next unlock does not free the
//!   lock; it makes the waiter it picks the owner.
//! - `FLAG_PICKUP`: the lock is that waiter's and it has not taken it
//!   yet; no other caller can take it in between.
//!
//! A waiter adds itself to the end of the wait list under `wait_lock`,
//! sets its sleep state and only then tries the lock. An unlock that
//! finds `FLAG_WAITERS` set takes `wait_lock` and wakes the waiter it
//! picks (the first one, on an `rt` lock the highest-priority RT-class
//! one), or with `FLAG_HANDOFF` set, makes it the owner first. Both
//! sides hold `wait_lock` for the list, so every waiter is either on
//! the list with its sleep state set, where the unlock finds it, or
//! still trying the lock itself. A free lock never has a sleeping
//! waiter.
//!
//! Until 2026-12-19 the unlock handed a wake to one waiter of a wait
//! queue while a waiter count kept later callers out. A release at a
//! nested level woke the first waiter for nothing; when the outer
//! release fell into the moment in which that waiter was off the
//! queue, the wake was dropped and the count parked every later caller
//! behind the free lock (LTP ftest01, ftest02 and ftest05 stopped the
//! scan that way; docs/test/2026-12-19-sleep-mutex-handoff.md). The
//! reference has no such window, and neither has this shape.
//!
//! # Context restrictions
//!
//! **NOT usable from interrupt context.** A waiter has to be able to
//! call `schedule()`; hardirq/softirq/NMI context may never sleep.
//! Two degradations are kept for callers that cannot sleep:
//!   - no current task (very early boot): the acquire spins;
//!   - preempt_count != 0 (the caller is inside a spinlock section, a
//!     lock-ordering bug; docs/architecture/lock-ordering.md): the
//!     acquire spins instead of refusing, so the section is not left
//!     half done. This must never be reached deliberately.
//!
//! # Recursion
//!
//! Recursive by owner: a loop device backed by a file on another ext4
//! instance re-enters ext4 from inside the block layer while holding
//! the big lock, so a nested acquire by the SAME task is legal and the
//! outermost guard releases. The reference's mutex is not recursive;
//! `depth` is this kernel's addition.
//!
//! # RT-class waiters
//!
//! `new_rt` locks take part in the kernel PI chain
//! (sync/futex_pi.rs): an RT-class waiter registers with the owner's
//! PI state when it parks, and an unlock picks the highest-priority
//! RT-class waiter when one is queued (the reference's rtmutex
//! mark_wakeup_next_waiter), the first waiter otherwise. The pick is
//! the waiter the unlock wakes and routes the boost to. The lock itself
//! changes hands only the way written above: the woken waiter takes the
//! free lock, or, when a caller got there first, it asks for the
//! hand-off like the first waiter and that caller's unlock makes it the
//! owner. An unlock never hands the lock over after releasing it: from
//! the release to the wait lock another caller may hold it, and
//! rewriting that caller's word put two tasks inside the section at
//! once (the OH image, 2026-12-23).
//!
//! # Lock-ordering position
//!
//! `wait_lock` is taken in syscall/task context only, is never held
//! across `schedule()`, and is taken before the run queue lock (the
//! wake of the chosen waiter runs under it: a queued waiter cannot
//! leave the list or exit while the lock is held). No run-queue path
//! takes `wait_lock`. `owner` and `depth` are plain atomics.
#![forbid(unsafe_code)]

use core::ptr;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use crate::process::task::{SchedPolicy, Task, TaskState};
use crate::sync::edges::{wait_link_tail, wait_next, wait_task, wait_unlink};
use crate::sync::spinlock::Spinlock;

/// The wait list is not empty (the reference's MUTEX_FLAG_WAITERS).
const FLAG_WAITERS: usize = 1;
/// The first waiter asked for the lock (MUTEX_FLAG_HANDOFF).
const FLAG_HANDOFF: usize = 2;
/// The lock was handed to a waiter that has not taken it yet
/// (MUTEX_FLAG_PICKUP).
const FLAG_PICKUP: usize = 4;
/// The owner has no task: a boot-time context, which the reference
/// never has. A pid of zero without this bit is the free lock.
const FLAG_UNNAMED: usize = 8;
/// The three bits the wait list owns; they leave with the last waiter.
const QUEUE_FLAGS: usize = FLAG_WAITERS | FLAG_HANDOFF | FLAG_PICKUP;
const FLAGS: usize = QUEUE_FLAGS | FLAG_UNNAMED;
const PID_SHIFT: usize = 8;

#[inline]
fn word(pid: u32) -> usize {
    (pid as usize) << PID_SHIFT
}

#[inline]
fn owner_pid(owner: usize) -> u32 {
    (owner >> PID_SHIFT) as u32
}

#[inline]
fn is_owned(owner: usize) -> bool {
    owner & !FLAGS != 0 || owner & FLAG_UNNAMED != 0
}

/// Whether the task is RT-class (FIFO or RR policy). On an `rt` lock
/// such a waiter is the one an unlock picks (`next_owner`), and it asks
/// for the hand-off itself (`lock_inner`).
#[inline]
fn is_rt_class(t: &Task) -> bool {
    matches!(t.policy(), SchedPolicy::Fifo | SchedPolicy::Rr)
}

/// What one round of the lock's try does with the owner word it read.
enum Step {
    /// Exchange the word for this one. `taken` tells whether the caller
    /// owns the lock afterwards; if not, only the hand-off bit was
    /// demanded.
    Exchange { word: usize, taken: bool },
    /// The owner entered a nested section.
    Recurse,
    /// This caller cannot take the lock now.
    Fail,
}

/// What one round of the unlock does with the owner word it read.
enum Unlock {
    /// Exchange the word for this one (the owner's pid is gone); then
    /// stop, or go to the wait list when it is not empty.
    Release { word: usize, waiters: bool },
    /// The first waiter asked for the lock: leave the word alone and
    /// go to the wait list.
    Handoff,
}

/// What one try of the lock ended in.
enum Taken {
    /// The caller owns the lock from now on: it was free, or it was
    /// handed over.
    Owned,
    /// The owner entered a nested section.
    Recursed,
}

/// A queued waiter. It lives on the waiting task's kernel stack for as
/// long as it is queued (INV-SY-9, sync/unsafe.rs).
pub(crate) struct MutexWaiter {
    pub(crate) task: *mut Task,
    pub(crate) next: *mut MutexWaiter,
    pub(crate) prev: *mut MutexWaiter,
}

/// The reference's `wait_list`, with the one count the RT hand-over
/// needs. Under `wait_lock`.
pub(crate) struct WaitList {
    pub(crate) first: *mut MutexWaiter,
    pub(crate) last: *mut MutexWaiter,
    /// RT-class waiters parked with a PI entry (rt mode).
    rt_waiters: u32,
}

impl WaitList {
    const fn new() -> Self {
        Self {
            first: ptr::null_mut(),
            last: ptr::null_mut(),
            rt_waiters: 0,
        }
    }

    fn first(&self) -> *mut MutexWaiter {
        self.first
    }

    fn is_empty(&self) -> bool {
        self.first.is_null()
    }

    fn count(&self) -> usize {
        let mut n = 0;
        let mut p = self.first;
        while !p.is_null() {
            n += 1;
            p = wait_next(p);
        }
        n
    }

    /// The waiter an unlock picks: with `rt` set, the highest-priority
    /// RT-class waiter when one is queued (first in list order among
    /// equals); the first waiter otherwise. The second element tells
    /// whether an RT-class waiter was chosen. It is the waiter the
    /// unlock wakes, and with `FLAG_HANDOFF` set the one it hands the
    /// lock to.
    fn next_owner(&self, rt: bool) -> (*mut MutexWaiter, bool) {
        if rt && self.rt_waiters > 0 {
            let mut best: *mut MutexWaiter = ptr::null_mut();
            let mut best_prio = 0u32;
            let mut p = self.first;
            while !p.is_null() {
                let t = crate::sched::edges::task_shared(wait_task(p));
                if is_rt_class(t) && (best.is_null() || t.rt_priority() > best_prio) {
                    best = p;
                    best_prio = t.rt_priority();
                }
                p = wait_next(p);
            }
            if !best.is_null() {
                return (best, true);
            }
        }
        (self.first, false)
    }
}

/// Sleeping mutex (see the module doc). All users are `static`s, hence
/// the `&'static self` API: a queued waiter is on its own stack, and
/// the list it is linked into has to outlive it.
pub struct SleepMutex {
    /// The owner's pid and the FLAG_* bits: the reference's `owner`.
    owner: AtomicUsize,
    /// Nesting level of the owner. Only the owner writes it.
    depth: AtomicU32,
    /// The wait list: the reference's `wait_lock`.
    wait_lock: Spinlock<WaitList>,
    /// Diagnostic name, used verbatim in the census prints (for example
    /// "EXT4-BIGLOCK"); keep it stable, logs parse it.
    name: &'static str,
    /// Whether the fs-write census notes fire on acquire and contention
    /// (true for the ext4 big lock only, so its counters stay
    /// comparable across the perf gate).
    fsw_notes: bool,
    /// RT hand-over and PI registration for RT-class waiters.
    rt: bool,
}

/// Guard: releases on drop (outermost only). It names the task that
/// took the lock and the place it was taken from: the panic of a
/// release by a task that does not own the lock prints both.
pub struct SleepMutexGuard {
    lock: &'static SleepMutex,
    taken_by: usize,
    taken_pid: u32,
    site: &'static core::panic::Location<'static>,
}

impl Drop for SleepMutexGuard {
    fn drop(&mut self) {
        self.lock.release_guard(self.taken_by, self.taken_pid, self.site);
    }
}

/// The calling task, or null where there is none.
fn current_task() -> *mut Task {
    match crate::sched::current() {
        Some(t) => t as *mut Task,
        None => ptr::null_mut(),
    }
}

fn task_pid(task: *mut Task) -> u32 {
    if task.is_null() {
        0
    } else {
        crate::sched::edges::task_shared(task).pid()
    }
}

impl SleepMutex {
    pub const fn new(name: &'static str, fsw_notes: bool) -> Self {
        Self {
            owner: AtomicUsize::new(0),
            depth: AtomicU32::new(0),
            wait_lock: Spinlock::new(WaitList::new()),
            name,
            fsw_notes,
            rt: false,
        }
    }

    /// RT mode (see the module doc).
    pub const fn new_rt(name: &'static str, fsw_notes: bool) -> Self {
        let mut s = Self::new(name, fsw_notes);
        s.rt = true;
        s
    }

    /// The reference's `__mutex_trylock_common`. The first compare is
    /// the reference's fast path: one exchange from the free word.
    ///
    /// - A free lock is taken.
    /// - The owner re-enters (`Recursed`).
    /// - With `FLAG_PICKUP` set, only the waiter the lock was handed to
    ///   can take it; every other caller fails.
    /// - With `handoff` set (the caller is the first waiter and could
    ///   not take the lock) the `FLAG_HANDOFF` bit is demanded instead;
    ///   the result is then `Err` with the owner word.
    fn trylock(&self, pid: u32, handoff: bool) -> Result<Taken, usize> {
        let mut owner = 0usize;
        loop {
            match Self::try_step(owner, pid, handoff) {
                Step::Recurse => {
                    self.depth.fetch_add(1, Ordering::Relaxed);
                    return Ok(Taken::Recursed);
                }
                Step::Fail => return Err(owner),
                Step::Exchange { word: new, taken } => {
                    match self.owner.compare_exchange_weak(
                        owner,
                        new,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            if taken {
                                self.depth.store(1, Ordering::Relaxed);
                                return Ok(Taken::Owned);
                            }
                            return Err(owner);
                        }
                        Err(o) => owner = o,
                    }
                }
            }
        }
    }

    /// One round of the reference's `__mutex_trylock_common`, on the
    /// owner word that was read (a pure function of it; mirrored by
    /// kernel/verify/src/sync/mutex_model.rs).
    ///
    /// - A free lock is taken.
    /// - The owner re-enters (`Recurse`).
    /// - With `FLAG_PICKUP` set, only the waiter the lock was handed to
    ///   can take it; every other caller fails.
    /// - With `handoff` set (the caller is the first waiter and could
    ///   not take the lock) the `FLAG_HANDOFF` bit is demanded instead:
    ///   the exchange then leaves the owner in place and `taken` false.
    fn try_step(owner: usize, pid: u32, handoff: bool) -> Step {
        if (owner_pid(owner) == pid && pid != 0 && owner & FLAG_PICKUP == 0)
            || (pid == 0 && owner & FLAG_UNNAMED != 0)
        {
            return Step::Recurse;
        }
        let mut flags = owner & FLAGS;
        let mut task = owner & !FLAGS;
        let mut taken = false;
        if is_owned(owner) {
            if flags & FLAG_PICKUP != 0 {
                if task != word(pid) {
                    return Step::Fail;
                }
                flags &= !FLAG_PICKUP;
                taken = true;
            } else if handoff {
                if flags & FLAG_HANDOFF != 0 {
                    return Step::Fail;
                }
                flags |= FLAG_HANDOFF;
            } else {
                return Step::Fail;
            }
        } else {
            task = word(pid);
            if pid == 0 {
                flags |= FLAG_UNNAMED;
            }
            taken = true;
        }
        Step::Exchange { word: task | flags, taken }
    }

    /// One round of the reference's `__mutex_unlock_slowpath`, on the
    /// owner word that was read (pure; mirrored by the model).
    fn unlock_step(owner: usize) -> Unlock {
        if owner & FLAG_HANDOFF != 0 {
            return Unlock::Handoff;
        }
        Unlock::Release { word: owner & FLAG_WAITERS, waiters: owner & FLAG_WAITERS != 0 }
    }

    /// The reference's `__mutex_handoff`, one round: the word that
    /// makes `pid` the owner (pure; mirrored by the model). Keeps
    /// `FLAG_WAITERS`, clears `FLAG_HANDOFF`, sets `FLAG_PICKUP` for
    /// the new owner.
    fn handoff_step(owner: usize, pid: u32) -> usize {
        let mut new = owner & FLAG_WAITERS | word(pid);
        if pid != 0 {
            new |= FLAG_PICKUP;
        }
        new
    }

    /// Whether `pid` owns the lock at the word `owner` (pure; mirrored
    /// by the model).
    fn owns(owner: usize, pid: u32) -> bool {
        is_owned(owner) && owner_pid(owner) == pid
    }

    /// The reference's `owner_on_cpu`: whether the owner is running on
    /// a CPU, which decides whether spinning for it is worth while.
    /// The lookup pins the task for the read (a released owner may
    /// exit).
    fn owner_on_cpu(owner: usize) -> bool {
        let pid = owner_pid(owner);
        if pid == 0 {
            return false;
        }
        let t = crate::process::pid_hash::pid_hash_lookup_pinned(pid);
        if t.is_null() {
            return false;
        }
        let on_cpu = crate::sched::edges::task_shared(t)
            .ti_on_cpu
            .load(Ordering::Acquire);
        Task::task_put(t);
        on_cpu
    }

    /// Whether `waiter` is at the head of the list (the reference's
    /// `__mutex_waiter_is_first`; read under the wait lock here).
    fn is_first(&self, waiter: &MutexWaiter) -> bool {
        self.wait_lock.lock().first() == waiter as *const _ as *mut MutexWaiter
    }

    /// The reference's `mutex_optimistic_spin`: spin for the lock while
    /// its owner is running on a CPU and this task need not reschedule.
    /// The budget is the one measured before this shape (100 probes of
    /// 64 pauses); the reference spins without a budget. With `first`
    /// the caller is queued and spins only while it stays the first
    /// waiter. Returns true when the lock was taken.
    fn optimistic_spin(&self, pid: u32, first: Option<&MutexWaiter>) -> bool {
        if first.is_none() && crate::sched::need_resched() {
            return false;
        }
        'outer: for _ in 0..100 {
            let owner = match self.trylock(pid, false) {
                Ok(_) => return true,
                Err(owner) => owner,
            };
            if !is_owned(owner) {
                continue 'outer;
            }
            if !Self::owner_on_cpu(owner) || crate::sched::need_resched() {
                return false;
            }
            if let Some(w) = first {
                if !self.is_first(w) {
                    return false;
                }
            }
            for _ in 0..64 {
                core::hint::spin_loop();
                if crate::sched::need_resched() {
                    return false;
                }
            }
        }
        false
    }

    /// Acquire (sleep on contention, recursive by owner). NOT for
    /// interrupt context (see the module doc); syscall/task context
    /// only. Returns a guard that releases on drop (outermost only).
    #[track_caller]
    pub fn lock(&'static self) -> SleepMutexGuard {
        match self.lock_inner(false) {
            Some(g) => g,
            // Unkillable acquisition: the only abort path is the
            // killable one below.
            None => unreachable!("lock_inner(false) never aborts"),
        }
    }

    /// Killable acquisition (the reference's mutex_lock_killable): the
    /// park honors a pending fatal signal. A waiter that gets one while
    /// it does not hold the lock leaves the wait list and returns None
    /// instead of parking forever (oh-launch round 3: a member SIGKILLed
    /// by exec's de_thread or exit_group while queued for the mutation
    /// lock in open(O_CREAT) parked UNINTERRUPTIBLE and the group never
    /// drained). The try of the lock comes before the signal check, as
    /// in the reference: a waiter the lock was handed to takes it and
    /// the caller runs on; the signal is delivered at the syscall exit.
    #[track_caller]
    pub fn lock_killable(&'static self) -> Option<SleepMutexGuard> {
        self.lock_inner(true)
    }

    /// The guard of a lock `task` has just taken.
    #[inline]
    fn taken(
        &'static self,
        task: *mut Task,
        site: &'static core::panic::Location<'static>,
    ) -> SleepMutexGuard {
        SleepMutexGuard {
            lock: self,
            taken_by: task as usize,
            taken_pid: task_pid(task),
            site,
        }
    }

    #[track_caller]
    fn lock_inner(&'static self, killable: bool) -> Option<SleepMutexGuard> {
        let cur = current_task();
        let pid = task_pid(cur);
        let site = core::panic::Location::caller();
        if self.fsw_notes {
            crate::debug::fsw::note_biglock();
        }

        // A caller that cannot sleep spins for the lock (module doc):
        // interrupts stay enabled, so whichever CPU runs the holder
        // still takes its ticks.
        if cur.is_null() || crate::interrupt::preempt::preempt_count() != 0 {
            loop {
                if self.trylock(pid, false).is_ok() {
                    return Some(self.taken(cur, site));
                }
                for _ in 0..64 {
                    core::hint::spin_loop();
                }
            }
        }

        if self.trylock(pid, false).is_ok() || self.optimistic_spin(pid, None) {
            return Some(self.taken(cur, site));
        }
        if self.fsw_notes {
            crate::debug::fsw::note_biglock_contend();
        }

        // Contended for real: queue (the reference's wait loop).
        let t = crate::sched::edges::task_shared(cur);
        let state = if killable {
            TaskState::new(TaskState::INTERRUPTIBLE)
        } else {
            TaskState::new(TaskState::UNINTERRUPTIBLE)
        };
        let running = TaskState::new(TaskState::RUNNING);
        let mut waiter = MutexWaiter {
            task: cur,
            next: ptr::null_mut(),
            prev: ptr::null_mut(),
        };
        let mut pi_q: Option<(usize, usize)> = None;
        let mut list = self.wait_lock.lock();
        // After waiting to acquire the wait lock, try again.
        if self.trylock(pid, false).is_ok() {
            return Some(self.taken(cur, site));
        }
        wait_link_tail(&mut list, &mut waiter);
        if list.first() == &mut waiter as *mut MutexWaiter {
            self.owner.fetch_or(FLAG_WAITERS, Ordering::Relaxed);
        }
        // RT mode: register with the owner's PI state when the first
        // park is committed. RT-class waiters only; pool exhaustion
        // degrades to a park without boost.
        if self.rt && pi_q.is_none() {
            let owner = owner_pid(self.owner.load(Ordering::Relaxed));
            if let Some((si, wi)) =
                crate::sync::futex_pi::rt_waiter_enter(self as *const _ as usize, owner, cur)
            {
                pi_q = Some((si, wi));
                list.rt_waiters += 1;
            }
        }
        t.set_state_mb(state);
        loop {
            // Once the wait lock is held, an unlock's hand-over is
            // serialized against us: try the lock before the signal
            // check, so a hand-over is picked up.
            if self.trylock(pid, false).is_ok() {
                break;
            }
            if killable && crate::signal::fatal_signal_pending() {
                t.set_state(running);
                wait_unlink(&mut list, &mut waiter);
                if list.is_empty() {
                    self.owner.fetch_and(!QUEUE_FLAGS, Ordering::Relaxed);
                }
                self.rt_leave(&mut list, &mut pi_q);
                return None;
            }
            drop(list);
            crate::arch::cpu::restore_irq(true);
            crate::sched::schedule();
            // The hand-off is asked for by the first waiter, and on an
            // rt lock by an RT-class waiter too (the one an unlock
            // picks): whichever of them finds the lock taken after its
            // wake makes the next unlock hand the lock over instead of
            // releasing it to whoever comes first.
            let first = self.is_first(&waiter);
            let handoff = first || (self.rt && is_rt_class(t));
            // The order against an unlock is here (the reference's
            // comment): this task either sees the unlock and acquires,
            // or the unlock sees it asleep and wakes it.
            t.set_state_mb(state);
            if self.trylock(pid, handoff).is_ok() {
                list = self.wait_lock.lock();
                break;
            }
            if first && self.optimistic_spin(pid, Some(&waiter)) {
                list = self.wait_lock.lock();
                break;
            }
            list = self.wait_lock.lock();
        }
        t.set_state(running);
        wait_unlink(&mut list, &mut waiter);
        if list.is_empty() {
            self.owner.fetch_and(!QUEUE_FLAGS, Ordering::Relaxed);
        }
        self.rt_leave(&mut list, &mut pi_q);
        drop(list);
        Some(self.taken(cur, site))
    }

    /// Leave the PI queue (the waiter acquired the lock) and evaluate
    /// the boost chain upward again.
    fn rt_leave(&'static self, list: &mut WaitList, pi_q: &mut Option<(usize, usize)>) {
        if let Some((si, wi)) = pi_q.take() {
            crate::sync::futex_pi::rt_waiter_leave(self as *const _ as usize, si, wi);
            list.rt_waiters = list.rt_waiters.saturating_sub(1);
        }
    }

    /// RAII alias, mirroring the older `Mutex::guard()` spelling.
    #[track_caller]
    pub fn guard(&'static self) -> SleepMutexGuard {
        self.lock()
    }

    /// The reference's `mutex_unlock`: the fast path is one exchange of
    /// the plain owner word for the free word. A nested release only
    /// drops one level and never wakes anybody. The releasing task has
    /// to be the owner, at any level; the check is made here, where the
    /// invariant is used, and the guard's facts (`taken_by`,
    /// `taken_pid`, `site`) go into the panic.
    fn release_guard(
        &'static self,
        taken_by: usize,
        taken_pid: u32,
        site: &'static core::panic::Location<'static>,
    ) {
        let cur = current_task();
        let pid = task_pid(cur);
        let depth = self.depth.load(Ordering::Relaxed);
        let owner = self.owner.load(Ordering::Relaxed);
        if depth == 0 || !Self::owns(owner, pid) {
            self.panic_not_owner(pid, cur as usize, owner, depth, taken_by, taken_pid, site);
        }
        if depth > 1 {
            self.depth.store(depth - 1, Ordering::Relaxed);
            return;
        }
        self.depth.store(0, Ordering::Relaxed);
        let owner = match self
            .owner
            .compare_exchange_weak(
                word(pid) | if pid == 0 { FLAG_UNNAMED } else { 0 },
                0,
                Ordering::Release,
                Ordering::Relaxed,
            )
        {
            Ok(_) => return,
            // The word that was there.
            Err(owner) => owner,
        };
        self.unlock_slowpath(owner, pid);
    }

    /// The panic of a release by a task that does not own the lock (the
    /// module doc's rule: the use site checks the invariant). The line
    /// names the guard (who took it, where) beside the owner word, and
    /// lists the tasks of the three pids in the pid hash: more than one
    /// task of one pid is a duplicate pid.
    #[cold]
    #[inline(never)]
    fn panic_not_owner(
        &self,
        pid: u32,
        cur: usize,
        owner: usize,
        depth: u32,
        taken_by: usize,
        taken_pid: u32,
        site: &'static core::panic::Location<'static>,
    ) -> ! {
        let owner_pid = owner_pid(owner);
        let mut of_pids: alloc::vec::Vec<(u32, usize)> = alloc::vec::Vec::new();
        crate::process::pid_hash::pid_hash_for_each_task(|t| {
            let p = t.pid();
            if p == pid || p == taken_pid || p == owner_pid {
                of_pids.push((p, t as *const Task as usize));
            }
        });
        panic!(
            "SLEEPMUTEX-RELEASE-NOT-OWNER: pid {} (task {:#x}) drops a guard of {} taken by pid {} (task {:#x}) at {}:{}:{}; owner word {:#x} (pid {}), depth {}; tasks of these pids in the pid hash: {:x?}",
            pid,
            cur,
            self.name,
            taken_pid,
            taken_by,
            site.file(),
            site.line(),
            site.column(),
            owner,
            owner_pid,
            depth,
            of_pids
        )
    }

    /// The reference's `__mutex_unlock_slowpath`, run by the owner
    /// `pid`. The lock is released before the wait lock is taken, so
    /// later callers can go on at once; then the chosen waiter is woken,
    /// or with `FLAG_HANDOFF` set made the owner. On an `rt` lock the
    /// chosen waiter is the highest-priority RT-class one.
    ///
    /// The hand-over runs on the hand-off branch only. There the loop
    /// below left the owner word in place, so it still names `pid` and
    /// no other caller could take the lock in between. After the release
    /// exchange the lock is free for whoever comes first, and a caller
    /// that never queued may hold it by the time `wait_lock` is taken:
    /// a hand-over there rewrote that caller's word and two tasks were
    /// inside the section at once (the OH image, 2026-12-23).
    fn unlock_slowpath(&'static self, mut owner: usize, pid: u32) {
        loop {
            match Self::unlock_step(owner) {
                Unlock::Handoff => break,
                Unlock::Release { word, waiters } => {
                    match self.owner.compare_exchange_weak(
                        owner,
                        word,
                        Ordering::Release,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => {
                            if waiters {
                                break;
                            }
                            return;
                        }
                        Err(o) => owner = o,
                    }
                }
            }
        }
        let rt_new_owner;
        {
            let list = self.wait_lock.lock();
            let (next, rt_picked) = list.next_owner(self.rt);
            if owner & FLAG_HANDOFF != 0 {
                // The reference's __mutex_handoff: from now on the lock
                // is the chosen waiter's; it clears FLAG_PICKUP when it
                // takes it. An RT-class pick without the hand-off
                // demanded is only the waiter this unlock wakes; it takes
                // the free lock, or demands the hand-off like the first
                // waiter (lock_inner).
                self.handoff(next, pid);
            }
            // The wake runs under the wait lock: the waiter's node is
            // on its stack and valid while it is queued.
            rt_new_owner = if rt_picked {
                Some(task_pid(wait_task(next)))
            } else {
                None
            };
            if !next.is_null() {
                crate::sched::wake_up_process(wait_task(next));
            }
        }
        if let Some(wpid) = rt_new_owner {
            crate::sync::futex_pi::rt_release_handoff(self as *const _ as usize, wpid);
        }
    }

    /// The reference's `__mutex_handoff`: give the lock to the waiter
    /// `next`, or free it when no waiter is left. The caller holds the
    /// wait lock. The reference warns here when the word does not name
    /// the releasing task or a hand-over is still pending; this kernel
    /// checks it where it is used: a word of another task would hand
    /// over a lock `releaser` does not hold.
    fn handoff(&self, next: *mut MutexWaiter, releaser: u32) {
        let pid = if next.is_null() {
            0
        } else {
            task_pid(wait_task(next))
        };
        let mut owner = self.owner.load(Ordering::Relaxed);
        loop {
            if !Self::owns(owner, releaser) || owner & FLAG_PICKUP != 0 {
                panic!(
                    "SLEEPMUTEX-HANDOFF-NOT-OWNER: {} is handed to pid {} by pid {}, but the owner word is {:#x} (pid {})",
                    self.name,
                    pid,
                    releaser,
                    owner,
                    owner_pid(owner)
                );
            }
            match self.owner.compare_exchange_weak(
                owner,
                Self::handoff_step(owner, pid),
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(o) => owner = o,
            }
        }
    }

    /// do_exit()'s force-release (R73): do_exit does not unwind Rust
    /// guards, so a task that dies inside a section would leave the
    /// lock held forever. The dying owner cannot continue its section,
    /// so dropping the lock is the better evil. Its nested sections are
    /// abandoned wholesale.
    pub fn release_if_owner(&'static self, pid: u32) {
        let owner = self.owner.load(Ordering::Relaxed);
        if !Self::owns(owner, pid) {
            return;
        }
        let depth = self.depth.load(Ordering::Relaxed);
        if depth != 1 {
            crate::pr_err!(
                "{}: force-released at exit: pid {} depth {} (nested sections abandoned)",
                self.name,
                pid,
                depth
            );
        }
        self.depth.store(0, Ordering::Relaxed);
        self.unlock_slowpath(owner, pid);
    }

    /// Whether `pid` owns the lock, at any recursion depth. For the
    /// lock-order assertions that an entry function runs under it.
    pub fn is_held_by(&self, pid: u32) -> bool {
        Self::owns(self.owner.load(Ordering::Relaxed), pid)
    }

    /// Diagnostic snapshot: (held, owner pid, depth, queued waiters,
    /// queue bits of the owner word: 1 waiters, 2 hand-off demanded,
    /// 4 pick-up pending). Called from the UART dump path (RX IRQ
    /// context), so the list is read through a try-lock: `usize::MAX`
    /// means the wait lock was busy.
    pub fn vw_state(&'static self) -> (bool, u32, u32, usize, usize) {
        let owner = self.owner.load(Ordering::Relaxed);
        let queued = match self.wait_lock.try_lock() {
            Some(list) => list.count(),
            None => usize::MAX,
        };
        (
            is_owned(owner),
            owner_pid(owner),
            self.depth.load(Ordering::Relaxed),
            queued,
            owner & QUEUE_FLAGS,
        )
    }

    /// One census line for the periodic task dump: the lock's own state
    /// beside the task snapshot. Try-locks only, so it never blocks.
    pub fn dfx_census_line(&'static self) {
        use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
        let owner = self.owner.load(Ordering::Relaxed);
        let queued = match self.wait_lock.try_lock() {
            Some(list) => list.count(),
            None => usize::MAX,
        };
        taskdump_raw_line(self.name.as_bytes());
        taskdump_raw_line(b"-CENSUS locked=");
        taskdump_dec(is_owned(owner) as u64);
        taskdump_raw_line(b" owner=");
        taskdump_dec(owner_pid(owner) as u64);
        taskdump_raw_line(b" depth=");
        taskdump_dec(self.depth.load(Ordering::Relaxed) as u64);
        taskdump_raw_line(b" queued=");
        taskdump_dec(queued as u64);
        taskdump_raw_line(b"\n");
    }
}
