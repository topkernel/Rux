//! The sleeping mutex (sync/mutex.rs): the owner word, nesting, the wait
//! list, the killable acquire, do_exit's force-release and the hand-over
//! to an RT-class waiter.
//!
//! Regression (LTP ftest01/ftest02, until 2026-12-19, about 3 boots in
//! 100): the protocol before this one handed a wake "token" to one
//! waiter at a time and woke a waiter at EVERY nesting level. When the
//! outer release then found the queue empty (the woken waiter was
//! between two of its loop passes), its wake was dropped; that waiter
//! and a newcomer parked behind a free lock for good. The file system's
//! big lock was the one seen: every later user of the file system
//! queued behind it.
//!
//! The suite runs on the boot task (pid 0), which never sleeps, and
//! which the scheduler runs again only when every kernel thread is
//! blocked or finished. Every operation on the lock therefore runs in a
//! kernel thread, the threads coordinate among themselves, and the
//! runner only polls their progress for a bounded time. A thread that
//! waited for the runner would wait for ever (the first version of the
//! killable check did: its holder spun in yield_cpu() for a flag only
//! the runner sets, and the suite stopped there, 2026-12-19). A waiter
//! that is not woken is a failed check with the lock's state in its
//! reason, not a suite that stops; every wait of a thread on another
//! thread is bounded for the same reason (`spin_until`).
//!
//! The interleaving itself is checked on the host: the protocol steps
//! are extracted into kernel/verify/src/sync/mutex_model.rs, the
//! deterministic strand is a unit test there (mutex_model_test.rs), and
//! the loom harness (mutex_loom.rs) runs every interleaving of these
//! shapes. The rounds here exercise the same paths on the real
//! scheduler: the wake of the first waiter, its hand-off demand when a
//! contender takes the lock ahead of it, the pick-up, and on an rt lock
//! the pick of the RT-class waiter.

use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

use super::{test_fail, test_pass, test_skip};
use crate::sync::mutex::SleepMutex;

/// The lock the threads contend for (not the file system's: its state
/// belongs to the file system tests).
static LOCK: SleepMutex = SleepMutex::new("ut-sleepmutex", false);

/// Tasks inside the protected section, and the most there ever were.
static IN_SECTION: AtomicU32 = AtomicU32::new(0);
static MOST_IN_SECTION: AtomicU32 = AtomicU32::new(0);

/// Threads that finished what they were asked to do.
static DONE: AtomicU32 = AtomicU32::new(0);

/// The result of the thread of a single-thread check (0: every check
/// held; otherwise the number of the first one that did not).
static RESULT: AtomicU32 = AtomicU32::new(0);
const NOT_YET: u32 = u32::MAX;

/// The first failed check of the contenders: thread id times 16 plus
/// the check's number.
static FAULT: AtomicU32 = AtomicU32::new(0);

const CONTENDERS: u32 = 4;
const ROUNDS: u32 = 60;

/// Rounds each contender finished, for the reason of a timed-out run.
static PROGRESS: [AtomicU32; CONTENDERS as usize] =
    [const { AtomicU32::new(0) }; CONTENDERS as usize];

// The rt hand-over check: the roles talk through these.
/// The lock an unlock picks the RT-class waiter for (`new_rt`).
static RT_LOCK: SleepMutex = SleepMutex::new_rt("ut-sleepmutex-rt", false);
/// The round the holder has taken the lock for.
static RT_HOLDER_ROUND: AtomicU32 = AtomicU32::new(0);
/// The rounds the holder and the RT-class waiter finished.
static RT_ROUNDS: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];
const RT_ROUNDS_WANTED: u32 = 300;
/// The RT priority of the RT-class waiter while it waits.
const RT_PRIO: u32 = 10;

// The killable check: the roles talk through these.
static HOLDER_HAS_IT: AtomicU32 = AtomicU32::new(0);
static PLAIN_THROUGH: AtomicU32 = AtomicU32::new(0);
static KILLABLE_RESULT: AtomicI32 = AtomicI32::new(i32::MIN);
/// 0: a plain waiter is parked first and the killable waiter gives up
/// behind it; 1: the killable waiter is alone.
static KILLABLE_MODE: AtomicU32 = AtomicU32::new(0);
/// The lock as the holder saw it right after the killable waiter gave
/// up: byte 0 held, byte 1 depth, bytes 2..5 queued waiters, byte 5
/// the queue bits of the owner word.
static AFTER_GAVE_UP: AtomicU64 = AtomicU64::new(0);

/// Bit of SIGKILL in the pending signal set (signal 9).
const SIGKILL_BIT: u64 = 1 << 8;

/// Report a failed check once.
fn fault(thread: u32, check: u32) {
    let _ = FAULT.compare_exchange(0, thread * 16 + check, Ordering::Relaxed, Ordering::Relaxed);
}

/// Wait until `done` threads have finished, yielding the processor to
/// them, for at most `jiffies`. Returns whether they did.
fn wait_for(done: u32, jiffies: u64) -> bool {
    spin_until(jiffies, || DONE.load(Ordering::Acquire) >= done)
}

/// Yield the processor until `ready` holds, for at most `jiffies`.
/// Returns whether it did. A thread that waits for another thread uses
/// this with its own bound (`ROLE_BOUND`): a thread spinning for ever
/// keeps the processor from the runner, and a stuck role must end as a
/// failed check, not as a suite that stops.
fn spin_until(jiffies: u64, ready: impl Fn() -> bool) -> bool {
    let start = crate::drivers::timer::get_jiffies();
    while !ready() {
        if crate::drivers::timer::get_jiffies().saturating_sub(start) >= jiffies {
            return false;
        }
        crate::sched::yield_cpu();
    }
    true
}

/// The bound of a role's wait for another role. The waits take
/// microseconds when the lock is right; a role that reaches the bound
/// records a fault and goes on, so that every role ends.
const ROLE_BOUND_JIFFIES: u64 = 10 * crate::drivers::timer::HZ as u64;

fn reset() {
    DONE.store(0, Ordering::Release);
    RESULT.store(NOT_YET, Ordering::Release);
    FAULT.store(0, Ordering::Release);
    IN_SECTION.store(0, Ordering::Release);
    MOST_IN_SECTION.store(0, Ordering::Release);
    HOLDER_HAS_IT.store(0, Ordering::Release);
    PLAIN_THROUGH.store(0, Ordering::Release);
    KILLABLE_RESULT.store(i32::MIN, Ordering::Release);
    KILLABLE_MODE.store(0, Ordering::Release);
    AFTER_GAVE_UP.store(0, Ordering::Release);
    for p in PROGRESS.iter() {
        p.store(0, Ordering::Release);
    }
    RT_HOLDER_ROUND.store(0, Ordering::Release);
    for r in RT_ROUNDS.iter() {
        r.store(0, Ordering::Release);
    }
}

/// The lock's state as the reports print it.
fn state() -> alloc::string::String {
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    alloc::format!(
        "held={} owner={} depth={} queued={} flags={}",
        held, owner, depth, queued, flags
    )
}

/// With a thread that has the processor to itself: the free lock is
/// taken by the first caller; a nested section nests; a guard drop
/// inside the section releases nothing; the outer drop releases; the
/// killable acquire takes a free lock; a force-release by a task that
/// does not own the lock changes nothing.
fn alone_take_and_nest() -> u32 {
    let pid = crate::process::current_pid();
    if pid == 0 {
        return 1;
    }
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    if held || owner != 0 || depth != 0 || queued != 0 || flags != 0 {
        return 2;
    }
    if LOCK.is_held_by(pid) {
        return 3;
    }
    let outer = LOCK.lock();
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    if !held || owner != pid || depth != 1 || queued != 0 || flags != 0 {
        return 4;
    }
    if !LOCK.is_held_by(pid) {
        return 5;
    }
    let inner = LOCK.lock();
    let (held, owner, depth, _, _) = LOCK.vw_state();
    if !held || owner != pid || depth != 2 {
        return 6;
    }
    drop(inner);
    let (held, owner, depth, _, _) = LOCK.vw_state();
    if !held || owner != pid || depth != 1 {
        return 7;
    }
    drop(outer);
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    if held || owner != 0 || depth != 0 || queued != 0 || flags != 0 {
        return 8;
    }
    let Some(outer) = LOCK.lock_killable() else {
        return 9;
    };
    let inner = LOCK.lock_killable();
    if inner.is_none() {
        return 10;
    }
    drop(inner);
    drop(outer);
    let (held, _, depth, _, _) = LOCK.vw_state();
    if held || depth != 0 {
        return 11;
    }
    LOCK.release_if_owner(pid);
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    if held || owner != 0 || depth != 0 || queued != 0 || flags != 0 {
        return 12;
    }
    0
}

/// With a thread that has the processor to itself: do_exit of the
/// owner releases the lock (do_exit does not run the guard's drop).
/// The nesting level of the check is 1: at a deeper level the
/// force-release also prints the abandonment of the nested sections,
/// which is right on a real exit and noise in the suite's log (the
/// deeper level is covered by the loom harness and the model).
fn alone_force_release() -> u32 {
    let pid = crate::process::current_pid();
    let outer = LOCK.lock();
    if !LOCK.is_held_by(pid) {
        return 1;
    }
    LOCK.release_if_owner(pid);
    let (held, owner, depth, queued, flags) = LOCK.vw_state();
    if held || owner != 0 || depth != 0 || queued != 0 || flags != 0 {
        return 2;
    }
    // The exiting task's guards are never dropped; the next owner must
    // not be disturbed by the lock's state.
    core::mem::forget(outer);
    let again = LOCK.lock();
    if !LOCK.is_held_by(pid) {
        return 3;
    }
    drop(again);
    let (held, _, depth, _, flags) = LOCK.vw_state();
    if held || depth != 0 || flags != 0 {
        return 4;
    }
    0
}

extern "C" fn alone_fn(arg: *mut core::ffi::c_void) -> i32 {
    let result = match arg as u32 {
        1 => alone_force_release(),
        _ => alone_take_and_nest(),
    };
    RESULT.store(result, Ordering::Release);
    DONE.fetch_add(1, Ordering::Release);
    0
}

fn alone(name: &str, arg: u32) {
    if crate::process::kthread::kthread_run(alone_fn, arg as *mut core::ffi::c_void, "ut-sleepmutex")
        .is_none()
    {
        test_skip(name, "kthread spawn failed");
        return;
    }
    let finished = wait_for(1, 20 * crate::drivers::timer::HZ as u64);
    let result = RESULT.load(Ordering::Acquire);
    if finished && result == 0 {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("finished={} check={} lock: {}", finished, result, state()));
    }
}

/// A contender: nested sections (the shape of the file system's big
/// lock, whose helpers take the lock again inside), with the
/// mutual-exclusion check at both levels. The first contender takes its
/// nested section through the killable acquire (it owns the lock: the
/// recursion arm).
extern "C" fn contender_fn(arg: *mut core::ffi::c_void) -> i32 {
    let me = arg as u32;
    for round in 1..=ROUNDS {
        let pid = crate::process::current_pid();
        let outer = LOCK.lock();
        let inside = IN_SECTION.fetch_add(1, Ordering::SeqCst) + 1;
        if inside != 1 {
            fault(me, 1);
        }
        MOST_IN_SECTION.fetch_max(inside, Ordering::SeqCst);
        if !LOCK.is_held_by(pid) {
            fault(me, 2);
        }
        let inner = if me == 0 { LOCK.lock_killable() } else { Some(LOCK.lock()) };
        match inner {
            Some(inner) => {
                if !LOCK.is_held_by(pid) {
                    fault(me, 3);
                }
                drop(inner);
                if !LOCK.is_held_by(pid) {
                    fault(me, 4);
                }
            }
            None => fault(me, 5),
        }
        if IN_SECTION.fetch_sub(1, Ordering::SeqCst) != 1 {
            fault(me, 6);
        }
        drop(outer);
        PROGRESS[me as usize].store(round, Ordering::Release);
    }
    DONE.fetch_add(1, Ordering::Release);
    0
}

fn contenders() {
    const NAME: &str = "sleeping mutex: four contenders, nested sections, every round handed over";
    let mut spawned = 0;
    for me in 0..CONTENDERS {
        let name: &'static str = match me {
            0 => "ut-sleepmutex-0",
            1 => "ut-sleepmutex-1",
            2 => "ut-sleepmutex-2",
            _ => "ut-sleepmutex-3",
        };
        if crate::process::kthread::kthread_run(contender_fn, me as *mut core::ffi::c_void, name)
            .is_some()
        {
            spawned += 1;
        }
    }
    if spawned != CONTENDERS {
        test_skip(NAME, "kthread spawn failed");
        return;
    }
    // The bound is for the worst case, a scheduler tick per hand-over.
    let finished = wait_for(CONTENDERS, 20 * crate::drivers::timer::HZ as u64);
    let fault = FAULT.load(Ordering::Acquire);
    let (held, _owner, depth, queued, flags) = LOCK.vw_state();
    let most = MOST_IN_SECTION.load(Ordering::SeqCst);
    let mut rounds = [0u32; CONTENDERS as usize];
    for (i, r) in rounds.iter_mut().enumerate() {
        *r = PROGRESS[i].load(Ordering::Acquire);
    }
    if finished && fault == 0 && most == 1 && !held && depth == 0 && queued == 0 && flags == 0 {
        test_pass(NAME);
    } else {
        test_fail(
            NAME,
            &alloc::format!(
                "finished={}/{} fault={} most_in_section={} rounds={:?} lock: {}",
                DONE.load(Ordering::Acquire),
                CONTENDERS,
                fault,
                most,
                rounds,
                state()
            ),
        );
    }
}

/// The roles of the killable check. The holder owns the lock until the
/// killable waiter has answered, then records the lock's state and lets
/// go; the plain waiter queues for the lock and must still get it; the
/// killable waiter asks with SIGKILL pending, as a kill leaves it, and
/// must come back without the lock. No role waits for the runner, and
/// no role waits for another without a bound: a role that reaches its
/// bound records a fault (its id, check 1) and goes on.
extern "C" fn role_fn(arg: *mut core::ffi::c_void) -> i32 {
    match arg as u32 {
        0 => {
            let held = LOCK.lock();
            HOLDER_HAS_IT.store(1, Ordering::Release);
            if !spin_until(ROLE_BOUND_JIFFIES, || {
                KILLABLE_RESULT.load(Ordering::Acquire) != i32::MIN
            }) {
                fault(0, 1);
            }
            let (held_now, _, depth, queued, flags) = LOCK.vw_state();
            AFTER_GAVE_UP.store(
                u64::from(held_now)
                    | u64::from(depth) << 8
                    | u64::from(queued as u32) << 16
                    | u64::from(flags as u32) << 40,
                Ordering::Release,
            );
            drop(held);
        }
        1 => {
            if !spin_until(ROLE_BOUND_JIFFIES, || HOLDER_HAS_IT.load(Ordering::Acquire) == 1) {
                fault(1, 1);
            }
            let held = LOCK.lock();
            PLAIN_THROUGH.store(1, Ordering::Release);
            drop(held);
        }
        _ => {
            // Wait until the holder owns the lock and, with a plain
            // waiter, until that waiter is parked first in the list.
            let ready = spin_until(ROLE_BOUND_JIFFIES, || {
                let queued = LOCK.vw_state().3;
                HOLDER_HAS_IT.load(Ordering::Acquire) == 1
                    && (KILLABLE_MODE.load(Ordering::Acquire) == 1 || queued == 1)
            });
            if !ready {
                fault(2, 1);
            }
            if let Some(t) = crate::sched::current() {
                t.pending.signal.fetch_or(SIGKILL_BIT, Ordering::SeqCst);
            }
            let got = LOCK.lock_killable();
            if let Some(t) = crate::sched::current() {
                t.pending.signal.fetch_and(!SIGKILL_BIT, Ordering::SeqCst);
            }
            KILLABLE_RESULT.store(if got.is_some() { 1 } else { 0 }, Ordering::Release);
            drop(got);
        }
    }
    DONE.fetch_add(1, Ordering::Release);
    0
}

fn spawn_role(role: u32, name: &'static str) -> bool {
    crate::process::kthread::kthread_run(role_fn, role as *mut core::ffi::c_void, name).is_some()
}

/// The killable check in one mode: `threads` threads are started, the
/// runner waits for all of them, then checks that the killable waiter
/// gave up, what the holder saw when it had (`held`, `depth`, `queued`,
/// `flags`), and that the lock came out clean.
fn killable_check(
    mode: u32,
    with_plain_waiter: bool,
    name: &str,
    name_after: &str,
    saw: (bool, u32, usize, usize),
) {
    const HZ: u64 = crate::drivers::timer::HZ as u64;
    KILLABLE_MODE.store(mode, Ordering::Release);
    let threads = if with_plain_waiter { 3 } else { 2 };
    let mut spawned = spawn_role(0, "ut-sleepmutex-holder");
    if with_plain_waiter {
        spawned = spawn_role(1, "ut-sleepmutex-plain") && spawned;
    }
    spawned = spawn_role(2, "ut-sleepmutex-killable") && spawned;
    if !spawned {
        test_skip(name, "kthread spawn failed");
        test_skip(name_after, "kthread spawn failed");
        return;
    }
    let finished = wait_for(threads, 20 * HZ);
    let fault = FAULT.load(Ordering::Acquire);
    let gave_up = KILLABLE_RESULT.load(Ordering::Acquire);
    let saw_now = AFTER_GAVE_UP.load(Ordering::Acquire);
    let saw_now = (
        saw_now & 0xff != 0,
        ((saw_now >> 8) & 0xff) as u32,
        ((saw_now >> 16) & 0xffffff) as usize,
        ((saw_now >> 40) & 0xff) as usize,
    );
    if finished && fault == 0 && gave_up == 0 && saw_now == saw {
        test_pass(name);
    } else {
        test_fail(
            name,
            &alloc::format!(
                "finished={}/{} fault={} killable_waiter_got_the_lock={} holder_saw_after_it_gave_up={:?} (wanted {:?})",
                DONE.load(Ordering::Acquire),
                threads,
                fault,
                gave_up == 1,
                saw_now,
                saw
            ),
        );
    }
    let (held, _, depth, queued, flags) = LOCK.vw_state();
    let plain_through = !with_plain_waiter || PLAIN_THROUGH.load(Ordering::Acquire) == 1;
    if finished && plain_through && !held && depth == 0 && queued == 0 && flags == 0 {
        test_pass(name_after);
    } else {
        test_fail(
            name_after,
            &alloc::format!(
                "finished={}/{} plain_waiter_through={} lock: {}",
                DONE.load(Ordering::Acquire),
                threads,
                plain_through,
                state()
            ),
        );
    }
}

/// The rt hand-over check: the lock an unlock picks the RT-class waiter
/// for, beside a caller that is at the lock whenever it comes free.
/// Regression (the OH image, 2026-12-22 to 2026-12-23): an unlock made
/// the RT-class waiter it had picked the owner also after releasing the
/// lock. A caller that took the free lock between the release and the
/// wait lock kept running as a second owner, and one of the two found
/// the other's word at its release. The roles repeat that shape: the
/// holder lets go once a waiter is queued, the third caller takes and
/// releases the lock in a loop, and the RT-class waiter must come
/// through in every round. The waiter is FIFO only from its ask to its
/// take: a FIFO thread waiting for its round would keep the processor
/// from the holder. The interleaving itself is the loom scenario
/// `rt_waiter_with_a_barger`.
extern "C" fn rt_role_fn(arg: *mut core::ffi::c_void) -> i32 {
    let me = arg as u32;
    match me {
        0 => {
            for round in 1..=RT_ROUNDS_WANTED {
                let held = RT_LOCK.lock();
                RT_HOLDER_ROUND.store(round, Ordering::Release);
                if !spin_until(ROLE_BOUND_JIFFIES, || RT_LOCK.vw_state().3 >= 1) {
                    fault(0, 1);
                }
                drop(held);
                if !spin_until(ROLE_BOUND_JIFFIES, || {
                    RT_ROUNDS[1].load(Ordering::Acquire) == round
                }) {
                    fault(0, 2);
                }
                RT_ROUNDS[0].store(round, Ordering::Release);
            }
        }
        1 => {
            let self_task: *mut crate::process::task::Task = match crate::sched::current() {
                Some(t) => t as *mut crate::process::task::Task,
                None => {
                    fault(1, 1);
                    DONE.fetch_add(1, Ordering::Release);
                    return 0;
                }
            };
            for round in 1..=RT_ROUNDS_WANTED {
                if !spin_until(ROLE_BOUND_JIFFIES, || {
                    RT_HOLDER_ROUND.load(Ordering::Acquire) == round
                }) {
                    fault(1, 1);
                }
                crate::sched::change_task_policy(
                    self_task,
                    crate::process::task::SchedPolicy::Fifo,
                    RT_PRIO,
                );
                let held = RT_LOCK.lock();
                crate::sched::change_task_policy(
                    self_task,
                    crate::process::task::SchedPolicy::Normal,
                    0,
                );
                section_alone(&RT_LOCK, 1, 2);
                drop(held);
                RT_ROUNDS[1].store(round, Ordering::Release);
            }
        }
        _ => {
            while DONE.load(Ordering::Acquire) < 2 {
                let held = RT_LOCK.lock();
                section_alone(&RT_LOCK, 2, 1);
                drop(held);
                crate::sched::yield_cpu();
            }
        }
    }
    DONE.fetch_add(1, Ordering::Release);
    0
}

/// The section check on `lock` for the thread `thread`: the caller owns
/// the lock, and is inside alone. A failed check is recorded as
/// `thread * 16 + check` (not the owner) or `check + 1` (not alone).
fn section_alone(lock: &SleepMutex, thread: u32, check: u32) {
    let pid = crate::process::current_pid();
    if !lock.is_held_by(pid) {
        fault(thread, check);
    }
    let inside = IN_SECTION.fetch_add(1, Ordering::SeqCst) + 1;
    if inside != 1 {
        fault(thread, check + 1);
    }
    MOST_IN_SECTION.fetch_max(inside, Ordering::SeqCst);
    IN_SECTION.fetch_sub(1, Ordering::SeqCst);
}

/// The rt hand-over check: the three roles are started, the runner waits
/// for all of them, then checks that every round reached the RT-class
/// waiter and that nobody was inside the section with anybody else, and
/// that the lock came out clean.
fn rt_handover_check() {
    const NAME: &str = "sleeping mutex: the rt hand-over with a caller at the lock, every round reached the RT-class waiter";
    const NAME_AFTER: &str = "sleeping mutex: the lock is clean after the rt hand-over rounds";
    let mut spawned = true;
    for role in 0..3 {
        let name: &'static str = match role {
            0 => "ut-sleepmutex-rt-holder",
            1 => "ut-sleepmutex-rt-waiter",
            _ => "ut-sleepmutex-rt-caller",
        };
        spawned = spawned
            && crate::process::kthread::kthread_run(rt_role_fn, role as *mut core::ffi::c_void, name)
                .is_some();
    }
    if !spawned {
        test_skip(NAME, "kthread spawn failed");
        test_skip(NAME_AFTER, "kthread spawn failed");
        return;
    }
    let finished = wait_for(3, 20 * crate::drivers::timer::HZ as u64);
    let fault = FAULT.load(Ordering::Acquire);
    let most = MOST_IN_SECTION.load(Ordering::SeqCst);
    let rounds = [
        RT_ROUNDS[0].load(Ordering::Acquire),
        RT_ROUNDS[1].load(Ordering::Acquire),
    ];
    if finished && fault == 0 && most == 1 && rounds == [RT_ROUNDS_WANTED; 2] {
        test_pass(NAME);
    } else {
        test_fail(
            NAME,
            &alloc::format!(
                "finished={}/3 fault={} most_in_section={} rounds={:?} of {}",
                DONE.load(Ordering::Acquire),
                fault,
                most,
                rounds,
                RT_ROUNDS_WANTED
            ),
        );
    }
    let (held, owner, depth, queued, flags) = RT_LOCK.vw_state();
    if finished && !held && owner == 0 && depth == 0 && queued == 0 && flags == 0 {
        test_pass(NAME_AFTER);
    } else {
        test_fail(
            NAME_AFTER,
            &alloc::format!(
                "finished={}/3 rt lock: held={} owner={} depth={} queued={} flags={}",
                DONE.load(Ordering::Acquire),
                held,
                owner,
                depth,
                queued,
                flags
            ),
        );
    }
}

pub fn test_sleep_mutex() {
    reset();
    alone("sleeping mutex: take, nesting, guard drops, killable take, release by a non-owner", 0);

    reset();
    alone("sleeping mutex: do_exit's force-release of the owner", 1);

    reset();
    contenders();

    // A killable waiter alone: it is the first in the list, and giving
    // up empties the list, so the queue bits go with it.
    reset();
    killable_check(
        1,
        false,
        "sleeping mutex: a killable waiter alone gives the lock up",
        "sleeping mutex: the lock is clean after the lone killable waiter",
        (true, 1, 0, 0),
    );

    // Behind a waiter: the holder still owns the lock, with the plain
    // waiter queued and the waiters bit in place.
    reset();
    killable_check(
        0,
        true,
        "sleeping mutex: a killable waiter behind a waiter gives the lock up",
        "sleeping mutex: the waiter behind the killed one gets the lock",
        (true, 1, 1, 1),
    );

    // The rt hand-over beside a caller that is at the lock when it comes
    // free.
    reset();
    rt_handover_check();
}
