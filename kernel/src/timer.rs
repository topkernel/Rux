//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Kernel Timer Wheel (facade)
//!
//! Public API and softirq flow are UNCHANGED from the flat-table era;
//! the storage is now the typed cascading wheel in `timer/wheel.rs`
//! (arch-s5 pilot, survey shortlist S-5 — see that module's design
//! note for the type-level enforcement story).
//!
//! R37 history (landed leg 49; design note in
//! docs/development/r37-timer-slotted-table-draft.rs): the old pair of
//! `BTreeMap<u64, TimerEntry>` / `BTreeMap<u64, TimerAction>` tables
//! (TIMERS + ACTIONS locks) allocated BTreeMap NODES INSIDE the locks
//! on `insert()`. R34 had already made the softirq expiry path
//! zero-allocation (EXPIRY_BUDGET + in-place re-arm), but the add path
//! still allocated under TIMERS→ACTIONS. On allocation failure
//! `alloc_error_handler` panics (no unwinding, panic = abort), parking
//! the CPU in `wfi` with the lock held while the other CPUs spin on it
//! forever — the R36 run6 TIMERS deadlock family. The slot table (and
//! now the wheel) keeps EVERY path under the lock allocation-free by
//! construction: slots are fixed .bss storage, occupancy is tracked in
//! a fixed bitmap, buckets are intrusive index lists in the same pool.
//!
//! Callbacks run in softirq context — must not sleep (the SoftirqCtx
//! capability token in `wheel.rs` is the type-level record).
//!
//! Timer actions (signal delivery, timerfd notification, re-arming)
//! are registered via `add_timer_with_action()` and looked up by
//! timer ID during expiry.

use core::sync::atomic::{AtomicU64, Ordering, AtomicUsize, AtomicU8, AtomicU32};
use crate::sync::spinlock::Spinlock;
use crate::drivers::timer;

pub mod nohz;
pub mod oneshot;
#[path = "timer/unsafe.rs"]
pub mod edges;
pub mod wheel;

pub use oneshot::{WakeArmed, WakeSpent};
pub use wheel::{
    Action, Deadline, Expiry, FiredToken, HresClock, JiffyClock, Now, OneshotAction,
    PeriodicAction, SoftirqCtx, Time,
};

/// Maximum number of concurrent timers (pool size, unchanged).
pub const MAX_TIMERS: usize = wheel::MAX_TIMERS;

/// Global timer ID counter.
static NEXT_TIMER_ID: AtomicU64 = AtomicU64::new(1);

/// Earliest outstanding high-resolution deadline (time CSR ticks);
/// u64::MAX when none. Drives timer re-arming: the per-hart timer is
/// programmed to min(next grid tick, this value).
static HRES_NEXT: AtomicU64 = AtomicU64::new(u64::MAX);

/// sc184 (lane 2, perf-audit F1): monotonic "a timer has been armed at
/// least once" latch. The timer-tick softirq raise for the Hrtimer
/// vector is gated on this (plus HRES_NEXT being due): before the first
/// timer exists the vector's handler has literally nothing to scan, but
/// the unconditional raise still cost an irq-exit dispatch pass at IF=0
/// on every tick of every CPU (pa3: 199 raises/s/CPU). Monotonic by
/// design — like the TCP table's high-water count, it never resets, so
/// after the first timer the raise always happens and the softirq
/// watchdog stamping inside the handler is unaffected.
static TIMER_EVER_ARMED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Lock-free pending-work test for the Hrtimer softirq raise gate (see
/// TIMER_EVER_ARMED). A race (timer armed right after this read false)
/// delays that timer's first dispatch opportunity by at most one tick:
/// the arming path itself re-arms the hardware deadline, whose expiry
/// re-raises the vector through the interrupt path.
pub fn timer_softirq_work_pending() -> bool {
    TIMER_EVER_ARMED.load(Ordering::Acquire)

        || HRES_NEXT.load(Ordering::Acquire) <= crate::drivers::timer::read_time()
        // perf events: an armed sampler needs this softirq every tick
        // to charge the IRQ-stashed samples (perf::softirq_tick). One
        // relaxed load when nothing is armed (the sc184 discipline).
        || crate::perf::any_armed()
}

fn mark_timer_armed() {
    TIMER_EVER_ARMED.store(true, Ordering::Release);
}

// ==================== Timed-sleep shadow (ticktrap, r41v17) ==============

/// Timed-sleep shadow kinds (`Task::timed_sleep_kind`).
pub const TSLEEP_NONE: u32 = 0;
/// nanosleep/clock_nanosleep class: deadline is absolute time-CSR ticks,
/// wheel registration is an hres one-shot.
pub const TSLEEP_HRES: u32 = 1;
/// futex/poll timeout class: deadline is absolute jiffies, wheel
/// registration is a jiffy one-shot.
pub const TSLEEP_JIFFY: u32 = 2;

/// RAII shadow for a scoped timed wait: stamps the current task's
/// timed-sleep fields at construction, clears them at scope exit (Drop
/// runs on every early return). The 1 Hz heartbeat reads the shadow to
/// adjudicate parked timed sleepers — deadline passed with no wheel
/// entry is a lost fire/wake; deadline far future is a long (or
/// garbage-duration) sleep; entry present and not due is healthy.
pub struct TimedSleepShadow;

impl TimedSleepShadow {
    pub fn new(kind: u32, deadline: u64, timer_id: u64, dur_ms: u32) -> Option<Self> {
        let t = crate::sched::current()?;
        // t is the currently running task (we are it) — plain writes.
        t.timed_sleep_deadline.store(deadline, Ordering::Release);
        t.timed_sleep_kind.store(kind, Ordering::Release);
        t.timed_sleep_timer_id.store(timer_id, Ordering::Release);
        t.timed_sleep_armed_j
            .store(crate::drivers::timer::get_jiffies() as u32, Ordering::Release);
        t.timed_sleep_dur_ms.store(dur_ms, Ordering::Release);
        Some(TimedSleepShadow)
    }

    /// Refresh the live registration id after a re-arm (nanosleep's
    /// belt-and-braces re-arm replaces the id mid-wait; the heartbeat
    /// must name the LIVE entry).
    pub fn refresh_id(&self, timer_id: u64) {
        if let Some(t) = crate::sched::current() {
            t.timed_sleep_timer_id.store(timer_id, Ordering::Release);
        }
    }
}

impl Drop for TimedSleepShadow {
    fn drop(&mut self) {
        if let Some(t) = crate::sched::current() {
            // A drop on a task switch away cannot happen: the guard
            // lives in the wait function's own frame, above schedule().
            t.timed_sleep_kind.store(TSLEEP_NONE, Ordering::Release);
            t.timed_sleep_deadline.store(0, Ordering::Release);
            t.timed_sleep_timer_id.store(0, Ordering::Release);
        }
    }
}

/// Read the earliest outstanding high-resolution deadline (u64::MAX = none).
pub fn hres_next_deadline() -> u64 {
    HRES_NEXT.load(Ordering::Acquire)
}

/// The origin of the jiffy grid for a first call at `now`: the period's
/// multiple at or before it, so that a jiffy ends where a tick is armed
/// for. The reference aligns the two the same way
/// (tick_init_jiffy_update: "Ensure that the tick is aligned to a
/// multiple of TICK_NSEC"). From the bare time of that call the two
/// grids were apart by the call's offset into its period, a jiffy
/// ended that much after every tick, and a tick whose handler read the
/// clock before then saw the old jiffy: its tick duty was skipped and
/// its jiffy timers waited for the next tick (2026-12-23, x86_64: 43 of
/// the 345 ticks of one boot ran no jiffy timer; every `select` timeout
/// longer than one re-check slice slept over by a tick in some of its
/// runs). 0 when `now` lies in the period at the clock's zero, which
/// leaves the "not established" mark of the callers as it is.
pub const fn jiffy_grid_origin(now: u64, period: u64) -> u64 {
    (now / period) * period
}

/// The time read at the entry of the timer interrupt a CPU is handling
/// (0: none noted). A timer handler that derives jiffies from the clock
/// (the x86_64 LAPIC path) notes its interrupt's own time here; the
/// re-arm at that interrupt's exit takes it back
/// (`take_timer_irq_entry`) and names the grid point after it, not the
/// one after a later read of the clock (drivers/timer/x86_64.rs,
/// `set_next_trigger_at`). The cell belongs to the CPU alone: it is
/// written in the interrupt and read once at that interrupt's exit, with
/// interrupts off on that CPU from one to the other.
static TIMER_IRQ_NOW: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];

/// The timer interrupt entering on this CPU read the clock as `now`.
pub fn note_timer_irq_entry(now: u64) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < crate::config::MAX_CPUS {
        TIMER_IRQ_NOW[cpu].store(now, Ordering::Relaxed);
    }
}

/// The time the timer interrupt in service on this CPU noted, and the
/// note cleared. 0 when the interrupt leaving was not a timer interrupt
/// (an IPI's exit runs the same re-arm path) or the architecture notes
/// none: the caller then reads the clock itself.
pub fn take_timer_irq_entry() -> u64 {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < crate::config::MAX_CPUS {
        TIMER_IRQ_NOW[cpu].swap(0, Ordering::Relaxed)
    } else {
        0
    }
}

/// Derive an hres entry's first-check jiffy from its precise time-CSR
/// deadline via the timer driver's exact grid mapping. The wheel routes
/// hres entries by this value — callers' jiffy parameters stay
/// diagnostics-only (the pre-wheel comment promised exactly that, and
/// the wheel keeps the promise structural).
fn hres_horizon_for(precise: u64) -> u64 {
    timer::jiffy_floor_of_time(precise)
}

/// The typed cascading wheel: fixed slot pool + occupancy bitmap +
/// bucket lists + cursor, guarded by ONE spinlock (R37: all mutations
/// are plain stores — no code path under TIMER_TABLE can touch the
/// heap, so no alloc_error_handler panic can ever fire with the lock
/// held; R12-3: delivery happens only after the lock is released).
/// ~66 KB of .bss (1024 slots × 64 B + bitmap + bucket arrays).
static TIMER_TABLE: Spinlock<wheel::TimerWheel> =
    Spinlock::new(wheel::TimerWheel::new());

/// A pending timer, as /proc/timer_list reports it.
#[derive(Clone, Copy)]
pub struct TimerSnapshot {
    /// The timer id (the map key).
    pub id: u64,
    /// The absolute expiry in time-CSR ticks (100ns each); 0 for a
    /// jiffy-only timer.
    pub expires_time: u64,
    /// The expiry in jiffies.
    pub expires: u64,
    /// The action: target pid (0 = none).
    pub pid: u32,
    /// The action: signal number (0 = none).
    pub signo: i32,
    /// The action: repeat interval in jiffies (0 = one-shot).
    pub interval_jiffies: u64,
    /// The action: the pid to wake on expiry (0 = none).
    pub wake_pid: u32,
    /// The action: the timerfd address (0 = not a timerfd).
    pub tfd_addr: u64,
}

/// A snapshot of the pending timers, copied out under the timer table
/// lock so the caller never prints while it is held. R37: snapshot order
/// is slot order (was id-ascending under the BTreeMap); /proc/timer_list
/// has no ordering contract and its consumer is the wakewatch census,
/// which counts.
pub fn snapshot_timers() -> alloc::vec::Vec<TimerSnapshot> {
    let table = TIMER_TABLE.lock();
    let mut out = alloc::vec::Vec::with_capacity(table.len());
    table.push_snapshots(&mut out);
    out
}

/// Last-processed jiffies value.
static LAST_TICK: AtomicU64 = AtomicU64::new(0);

// ==================== Public API ====================

/// Add a one-shot timer that wakes up a sleeping process on expiry.
///
/// Used by nanosleep: the caller sleeps in INTERRUPTIBLE state;
/// the timer softirq fires and calls wake_up_process to reschedule it.
///
/// # Arguments
/// - `expires`: jiffies value when the timer should fire
/// - `wake_pid`: PID of the process to wake
///
/// # Returns
/// Timer ID (u64), or 0 on failure.
pub fn add_timer_wakeup(expires: u64, wake_pid: u32) -> u64 {
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    mark_timer_armed();
    if id == 0 {
        return 0;
    }

    // Pin the target at arm time (the reference's hrtimer shape: the
    // sleepers' own wake timers hold the task_struct, so a fire after
    // the sleeper exited wakes a PINNED, refused task instead of
    // panicking on an unresolved pid — WAKE-PID-MISS, OH 12-05). Only
    // the self-sleep family (the dominant arm volume: nanosleep/poll/
    // futex pass get_current_pid()) is pinned; arming for another pid
    // keeps the fire-time lookup, and the arming worker families' own
    // cancel discipline covers them.
    let pin = if wake_pid != 0 && wake_pid == crate::sched::get_current_pid() {
        crate::process::pid_hash::pid_hash_lookup_pinned(wake_pid) as u64
    } else {
        0
    };

    let action = if wake_pid != 0 {
        OneshotAction::Wake { pid: wake_pid }
    } else {
        OneshotAction::None
    };

    // R37 discipline: fixed-slot occupy — a plain store, replacing the
    // old `timers.insert()` / `actions.insert()` BTreeMap node
    // allocations under the TIMERS→ACTIONS locks (the R36 OOM-deadlock
    // family).
    let mut need_reprogram = false;
    let mut table = TIMER_TABLE.lock_irqsave();
    if table.arm_oneshot_jiffy(expires, action, id, pin) {
        id
    } else {
        // Pool full: the pin never entered the wheel — drop it here.
        if pin != 0 {
            crate::process::task::Task::task_put(pin as *mut crate::process::task::Task);
        }
        0 // pool full (the old `timers.len() >= MAX_TIMERS` check)
    }
}

/// Add a one-shot HIGH-RESOLUTION wake timer: fires when the time CSR
/// reaches `expires_time` (absolute ticks). `expires` is bookkeeping
/// only for hres entries — collection routing is DERIVED from
/// `expires_time` on the jiffy grid (`hres_horizon_for`), and the
/// expiry decision uses the precise compare exclusively (the old
/// jiffy-fallback early fire consumed the one-shot wake and hung
/// sleepers — the lost-timer-wakeup root cause; now the two clocks
/// have distinct types with no cross-compare). Used by
/// nanosleep/clock_nanosleep.
pub fn add_timer_wakeup_hres(expires: u64, expires_time: u64, wake_pid: u32) -> u64 {
    let _ = expires; // diagnostics-only for hres arms (kept for API symmetry)
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    mark_timer_armed();
    if id == 0 {
        return 0;
    }

    // Pin the target at arm time (see add_timer_wakeup — the reference's
    // hrtimer shape; the self-sleep family only).
    let pin = if wake_pid != 0 && wake_pid == crate::sched::get_current_pid() {
        crate::process::pid_hash::pid_hash_lookup_pinned(wake_pid) as u64
    } else {
        0
    };

    let action = if wake_pid != 0 {
        OneshotAction::Wake { pid: wake_pid }
    } else {
        OneshotAction::None
    };
    let horizon = hres_horizon_for(expires_time);

    let mut need_reprogram = false;
    let mut table = TIMER_TABLE.lock_irqsave();
    if !table.arm_oneshot_hres(expires_time, horizon, action, id, pin) {
        // Pool full: the pin never entered the wheel — drop it here.
        if pin != 0 {
            crate::process::task::Task::task_put(pin as *mut crate::process::task::Task);
        }
        return 0; // pool full
    }
    // Keep the global earliest-hres view current so the caller (on its own
    // hart, before sleeping) can re-arm the hart timer to the earlier
    // deadline.
    if expires_time != 0 && expires_time < HRES_NEXT.load(Ordering::Acquire) {
        HRES_NEXT.store(expires_time, Ordering::Release);
        // The reference's hrtimer_reprogram shape: a newly armed EARLIER
        // deadline must reach the clockevent NOW. On a quiet cpu (nohz
        // idle, the device armed at the far horizon) no tick or IRQ will
        // come to re-program it — the first mass timer-arm wave of a
        // boot then slept forever (the OH freeze face: every service
        // armed a wakeup timer, parked, and the machine went silent;
        // TIMER-LATE-FIRE and the 12-15 s per-SA ramp were the symptoms).
        // The device write happens AFTER the table lock is dropped (see
        // below): a lapic oneshot with an already-passed deadline is
        // delivered by KVM immediately, and the handler re-entering the
        // timer subsystem while TIMER_TABLE is held froze the boot at
        // the first arm (the 1.36 s sort-face on the fixed kernel).
        need_reprogram = true;
    }

    // The reprogram runs outside the table lock: the clockevent write is
    // this cpu's own LAPIC, and a KVM-immediate delivery of a past deadline
    // cannot re-enter the locked region.
    #[cfg(feature = "x86_64")]
    if need_reprogram {
        // P0 (2026-12-05, the post-login hres-gate freeze): the LAPIC
        // reprogram decisions serialize against the nohz idle-enter
        // re-arm on ONE lock — unsynchronized, the idle enter could
        // reprogram/cancel the LAPIC from a stale view right after this
        // fresh deadline's set_timer, leaving the deadline unarmed into
        // silence (both cpus idle at login: hres-gate stuck, streak=100
        // on both). irqsave: the tick re-arm fires from hardirq.
        let arm_guard = nohz::hres_arm_lock();
        let cpu = crate::arch::cpu_id() as usize;
        let armed = crate::drivers::intc::apic::last_arm_deadline(cpu);
        if armed == 0 || expires_time < armed {
            crate::drivers::timer::set_timer(expires_time);
        }
        drop(arm_guard);
    }

    id
}


/// Add a timer with an associated action.
///
/// # Arguments
/// - `expires`: jiffies value when the timer should fire
/// - `pid`: target process ID (0 = no signal delivery)
/// - `signo`: signal to send on expiry (0 = no signal)
/// - `interval_jiffies`: re-arm interval (0 = one-shot)
/// - `tfd_addr`: timerfd address (0 = not a timerfd)
///
/// # Returns
/// Timer ID (u64), or 0 on failure.
pub fn add_timer_with_action(
    expires: u64,
    pid: u32,
    signo: i32,
    interval_jiffies: u64,
    tfd_addr: u64,
) -> u64 {
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    mark_timer_armed();
    if id == 0 {
        return 0;
    }

    // R37: zero allocation under the lock (see add_timer_wakeup).
    // The interval split maps the legacy `interval_jiffies` parameter
    // onto the typed classes: 0 = one-shot (no interval to mis-pass),
    // n > 0 = periodic (NonZeroU64 by type — the busy-loop class is
    // unconstructible).
    let mut table = TIMER_TABLE.lock_irqsave();
    let armed = match non_zero_interval(interval_jiffies) {
        None => table.arm_oneshot_jiffy(
            expires,
            OneshotAction::from_legacy_oneshot(pid, signo, tfd_addr),
            id,
            0,
        ),
        Some(interval) => table.arm_periodic_jiffy(
            expires,
            PeriodicAction::from_legacy_periodic(pid, signo, tfd_addr),
            interval,
            id,
        ),
    };
    if armed {
        id
    } else {
        0 // pool full
    }
}

/// add_timer_with_action with a HIGH-RESOLUTION absolute deadline (POSIX
/// timers armed by timer_settime — signal delivery at a precise time CSR
/// tick, jiffy `expires` as the collection fallback).
pub fn add_timer_with_action_hres(
    expires: u64,
    expires_time: u64,
    pid: u32,
    signo: i32,
    interval_jiffies: u64,
    tfd_addr: u64,
) -> u64 {
    let _ = expires; // diagnostics-only for hres arms (kept for API symmetry)
    let id = NEXT_TIMER_ID.fetch_add(1, Ordering::Relaxed);
    mark_timer_armed();
    if id == 0 {
        return 0;
    }

    let horizon = hres_horizon_for(expires_time);
    let mut table = TIMER_TABLE.lock_irqsave();
    let armed = match non_zero_interval(interval_jiffies) {
        None => table.arm_oneshot_hres(
            expires_time,
            horizon,
            OneshotAction::from_legacy_oneshot(pid, signo, tfd_addr),
            id,
            0,
        ),
        Some(interval) => table.arm_periodic_hres(
            expires_time,
            horizon,
            PeriodicAction::from_legacy_periodic(pid, signo, tfd_addr),
            interval,
            id,
        ),
    };
    if !armed {
        return 0; // pool full
    }
    if expires_time != 0 && expires_time < HRES_NEXT.load(Ordering::Acquire) {
        HRES_NEXT.store(expires_time, Ordering::Release);
    }

    id
}

/// Interval jiffies → Option<NonZeroU64> (0 = one-shot = None). The
/// nonzero type makes "interval 0 periodic" (the busy-loop bug class)
/// unrepresentable on the wheel.
fn non_zero_interval(interval_jiffies: u64) -> Option<core::num::NonZeroU64> {
    if interval_jiffies == 0 {
        None
    } else {
        // SAFETY-free: checked construction.
        core::num::NonZeroU64::new(interval_jiffies)
    }
}

/// Delete a timer and its associated action.
///
/// # Returns
/// `true` if timer was found and removed.
pub fn del_timer(id: u64) -> bool {
    del_note(id);
    // R37: single lock — the old TIMERS→ACTIONS nesting (the lock-order
    // comment used to live here) is gone: entry and action are one slot.
    let mut table = TIMER_TABLE.lock_irqsave();
    let (outcome, pin) = table.remove(id);
    if pin != 0 {
        // The deleted entry's pinned target leaves the wheel here —
        // the arm-time strong reference goes with it.
        crate::process::task::Task::task_put(pin as *mut crate::process::task::Task);
    }
    match outcome {
        wheel::RemoveOutcome::NotFound => false,
        wheel::RemoveOutcome::RemovedJiffy => true,
        wheel::RemoveOutcome::RemovedHres(_) => {
            // The deleted timer may have been the global hres minimum;
            // recompute now so hart re-arms stop over-firing sooner (the
            // cheap next recompute in the softirq would fix it too).
            let next = table.min_hres();
            drop(table);
            HRES_NEXT.store(next, Ordering::Release);
            true
        }
    }
}

/// Check if a timer is currently active.
// nanosleep-loss conviction: del_timer ring (id + caller line).
pub static DEL_IX: AtomicUsize = AtomicUsize::new(0);
pub static DEL_ID: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
pub static DEL_RA: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];
pub static DEL_JIF: [AtomicU64; 64] = [const { AtomicU64::new(0) }; 64];

#[track_caller]
fn del_note(id: u64) {
    let slot = DEL_IX.fetch_add(1, Ordering::Relaxed) % 64;
    DEL_ID[slot].store(id, Ordering::Relaxed);
    DEL_RA[slot].store(
        core::panic::Location::caller().line() as u64,
        Ordering::Relaxed,
    );
    DEL_JIF[slot].store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
    // direct-mapped id table (survives the ring's roll): 16K slots,
    // key = id itself — the wheel's ids are monotonic and sparse, so a
    // slot's id word validates the entry.
    let d = id as usize & 0x3FFF;
    DELDM_ID[d].store(id, Ordering::Relaxed);
    DELDM_RA[d].store(
        core::panic::Location::caller().line() as u64,
        Ordering::Relaxed,
    );
    DELDM_JIF[d].store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
}
pub static DELDM_ID: [AtomicU64; 16384] = [const { AtomicU64::new(0) }; 16384];
pub static DELDM_RA: [AtomicU64; 16384] = [const { AtomicU64::new(0) }; 16384];
pub static DELDM_JIF: [AtomicU64; 16384] = [const { AtomicU64::new(0) }; 16384];

/// Was `id` deleted (and from which source line, how long ago)?
pub fn del_lookup(id: u64) -> Option<(u64, u64)> {
    for k in 0..64 {
        if DEL_ID[k].load(Ordering::Relaxed) == id {
            return Some((
                DEL_RA[k].load(Ordering::Relaxed),
                crate::drivers::timer::get_jiffies()
                    .saturating_sub(DEL_JIF[k].load(Ordering::Relaxed)),
            ));
        }
    }
    None
}

pub fn timer_pending(id: u64) -> bool {
    let table = TIMER_TABLE.lock_irqsave();
    table.contains(id)
}

/// Where a timed sleeper's wake timer is, for the scheduler's park
/// check (`__schedule`). The sleeper's own last look found it pending a
/// moment before, so it can be in one of three places:
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WakeTimerState {
    /// Still in the wheel; its fire is ahead.
    Pending,
    /// Taken by a fire. The sweep holds its token and the wake is in
    /// flight or has been attempted; the sleeper's task state says
    /// which, exactly as after any other wake that races a park.
    Fired,
    /// Gone, and no fire took it: nothing will wake the sleeper.
    Gone,
}

/// [`timer_pending`] with the reason when the timer is no longer
/// pending.
///
/// The sweep publishes a fired wake timer's id into `FWHOW_ID` under
/// the table lock, in the same critical section that removes the entry
/// (`run_wheel_sweep`), so the two reads below are one observation.
/// Timer ids are never reused, and the map's slot is the id's low 14
/// bits: the id read back is this timer's unless 16384 timers were
/// armed and fired between its own fire and this call.
pub fn wake_timer_state(id: u64) -> WakeTimerState {
    let table = TIMER_TABLE.lock_irqsave();
    if table.contains(id) {
        return WakeTimerState::Pending;
    }
    if FWHOW_ID[(id as usize) & FWHOW_MASK].load(Ordering::Acquire) == id {
        WakeTimerState::Fired
    } else {
        WakeTimerState::Gone
    }
}

/// Query a pending timer's absolute state.
///
/// Returns `Some((expires_jiffies, interval_jiffies))` while the timer is
/// pending; `interval_jiffies` is 0 for one-shot timers. Used by
/// getitimer/setitimer to report the remaining ITIMER_REAL time.
pub fn get_timer_state(id: u64) -> Option<(u64, u64)> {
    let table = TIMER_TABLE.lock_irqsave();
    table.state_of(id)
}

// ==================== Softirq Handler ====================

/// Timer softirq handler.
///
/// Called from `__do_softirq()` when the Hrtimer softirq is raised.
/// Advances the wheel, collects due expiries (typed tokens) and delivers
/// outside the lock; periodic timers are re-armed automatically (same id,
/// re-routed in place). That is the whole of it — the reference's
/// `run_timer_softirq` (kernel/time/timer.c) is likewise nothing but
/// `__run_timers` on the local bases.
///
/// No diagnostics run here. A 1 Hz "heartbeat" used to live in this
/// handler: nine census/audit passes, two timer-table snapshots and an
/// unconditional walk of every task (bucket at a time, IRQs off, reading
/// each task's kernel stack). A timer softirq is the wrong place for any
/// of that — it runs on every CPU every tick with preemption off — and its
/// walk of the PID hash is where a corrupted chain finally surfaced, as
/// three CPUs faulting on freed task storage inside one tick. Invariants
/// are now checked where the structures are used, and a violated one
/// panics there.
pub fn timer_softirq_handler(_nr: usize) {
    let current = timer::get_jiffies();
    let last = LAST_TICK.load(Ordering::Relaxed);

    // High-resolution timers are NOT jiffy-deduped: an extra hart IRQ fired
    // at a sub-jiffy deadline re-runs this scan even in the same jiffy.
    let now_time = crate::drivers::timer::read_time();
    let hres_due = HRES_NEXT.load(Ordering::Acquire) <= now_time;

    if current == last && !hres_due {
        return;
    }
    // R20-7: record the processed jiffy so a second softirq within the same
    // jiffy returns early instead of re-scanning (and re-locking) the timer
    // maps. This store was missing, so the dedupe above never fired and the
    // full scan ran on every raise (TIMERS/ACTIONS lock churn).
    LAST_TICK.store(current, Ordering::Release);

    // Advance + collect under the lock; deliver AFTER releasing it
    // (R12-3 — see the delivery block below). The sweep body lives in
    // `run_wheel_sweep` (RT-2X split) so the hardirq fast path
    // `expire_hres_inline` runs the identical sequence at the top of the
    // timer IRQ.
    static EXPIRED_BUF: crate::sync::percpu::CpuLocal<
        [FiredToken; wheel::EXPIRY_BUDGET],
        { crate::config::MAX_CPUS },
    > = crate::sync::percpu::CpuLocal::new([FiredToken {
        id: 0,
        action: Action::None,
        late_ticks: 0,
        deadline: 0,
        pin: 0,
    }; wheel::EXPIRY_BUDGET]);
    run_wheel_sweep(current, now_time, hres_due, &EXPIRED_BUF);
}

/// RT-2X item 4 (paired-test queue): hardirq-context fast expiry, the
/// reference's hrtimer_interrupt shape. Called at the TOP of the timer
/// IRQ (before the tick body) whenever a high-resolution deadline is
/// due: the precise-sleep wake then happens before the per-tick
/// accounting/scheduler_tick/softlockup body instead of after
/// it — measured 30-70 us of body between the LAPIC fire and the wake
/// on the debug kernel (run/RT-2X.md). Delivery context is the same
/// no-sleep contract as the softirq sweep (R12-3: tokens delivered
/// outside the TIMER_TABLE lock); all locks taken on this path are
/// irqsave spinlocks already shared with the softirq caller.
///
/// Uses its OWN token buffer: a timer IRQ can land while the softirq
/// deliver loop is mid-iteration over the per-CPU EXPIRED_BUF row (the
/// sweep's TIMER_TABLE critical section is irqsave and thus
/// un-interruptible, but the deliver phase is not) — sharing the row
/// would corrupt the in-flight delivery. This path cannot nest with
/// itself: the LAPIC one-shot never refires while its own vector is in
/// service (re-arm happens at tick_nohz_irq_exit, after this handler).
pub fn expire_hres_inline() -> bool {
    // r-strand instrument (lat_fs conviction round, 2026-11-19): probe
    // the stuck-softirq-window face from OUTSIDE the guard. A window
    // open >1 s means one handler never returned — this cpu's
    // irq-exit skips dispatch (IN_PROGRESS guard), the wheel stops
    // processing, and every timed wait strands; the softirq-side
    // watchdog sits behind the same guard and cannot report it. The
    // tick lands here every interval; TICK_ENTRY_RIP names where the
    // handler sits (each tick interrupts it in the same loop).
    {
        let cpu = crate::arch::cpu_id() as usize;
        if let Some((vec, age)) = crate::interrupt::softirq::stuck_window(cpu) {
            static STUCK_N: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if STUCK_N.fetch_add(1, Ordering::Relaxed) < 8 {
                crate::pr_err!(
                    "SOFTIRQ-STUCK-WINDOW cpu={} vec={} age={}ms rip={:#x} cs={:#x} pid={}",
                    cpu,
                    vec,
                    age * 1000 / crate::config::TIMER_CLOCK_FREQ_HZ,
                    crate::interrupt::preempt::TICK_ENTRY_RIP[cpu].load(Ordering::Relaxed),
                    crate::interrupt::preempt::TICK_ENTRY_CS[cpu].load(Ordering::Relaxed),
                    crate::interrupt::preempt::TICK_ENTRY_PID[cpu].load(Ordering::Relaxed),
                );
            }
        }
    }
    let now_time = crate::drivers::timer::read_time();
    // hres-gate stall watch (reference timer-wheel diagnostics shape):
    // the gate must open within a tick of the earliest deadline. If it
    // stays closed across 100 consecutive tick arrivals, print both
    // sides once per 60 s — the wedge is then readable directly as
    // "next is in the wrong domain/unit" or "now is frozen" instead of
    // being inferred from stranded sleepers.
    //
    // A future deadline that is legitimately FAR (a 5 s systemd timeout
    // timer) also satisfies "next > now" on every tick — the streak
    // fires on healthy boots. The monitor only means something while
    // the deadline is WITHIN reach (the gate should have opened by
    // now): guard the streak on `next <= now + one grid period`, and
    // reset it whenever the deadline moves out of reach.
    {
        static GATE_FALSE_STREAK: [core::sync::atomic::AtomicU64;
            crate::config::MAX_CPUS] =
            [const { core::sync::atomic::AtomicU64::new(0) };
                crate::config::MAX_CPUS];
        static GATE_STUCK_PRINT_J: [core::sync::atomic::AtomicU64;
            crate::config::MAX_CPUS] =
            [const { core::sync::atomic::AtomicU64::new(0) };
                crate::config::MAX_CPUS];
        let cpu = crate::arch::cpu_id() as usize;
        if cpu < crate::config::MAX_CPUS {
            let next = HRES_NEXT.load(Ordering::Acquire);
            // One grid period in the time-CSR domain (TIMER_CLOCK_FREQ_HZ
            // ticks per second, KERNEL_HZ ticks per second).
            let grid =
                crate::config::TIMER_CLOCK_FREQ_HZ as u64 / crate::config::KERNEL_HZ as u64;
            let overdue = next != u64::MAX && next <= now_time.saturating_add(grid);
            if overdue {
                let streak = GATE_FALSE_STREAK[cpu].fetch_add(1, Ordering::Relaxed) + 1;
                if streak >= 100 {
                    let j = crate::drivers::timer::get_jiffies();
                    let pj = GATE_STUCK_PRINT_J[cpu].load(Ordering::Relaxed);
                    if pj == 0 || j.saturating_sub(pj) >= crate::config::TIMER_CLOCK_FREQ_HZ * 60 {
                        GATE_STUCK_PRINT_J[cpu].store(j, Ordering::Relaxed);
                        crate::pr_warn!(
                            "hres-gate stuck: next={} now={} cpu={} streak={}",
                            next,
                            now_time,
                            cpu,
                            streak,
                        );
                    }
                }
            } else {
                GATE_FALSE_STREAK[cpu].store(0, Ordering::Relaxed);
            }
        }
    }
    if HRES_NEXT.load(Ordering::Acquire) > now_time {
        return false;
    }
    // nanosleep-loss fix (lost-wake, the pichek class): the hardirq
    // fast path's token buffer is PER-CPU. The single shared row raced
    // across CPUs — CPU A's expire_hres_inline had collected its tokens
    // into the row and released TIMER_TABLE; CPU B's LAPIC one-shot then
    // fired its own hardirq expiry, whose collect OVERWROTE the shared
    // row before A's deliver_fired read it. The collected one-shot
    // entries were already freed from the wheel (the sleeper's entry
    // reads spent ever after) yet their wakes were never delivered —
    // the sleeper parks on with no waker left anywhere: three of four
    // pichek threads frozen permanently, every interval 100us..20ms,
    // the OH-campaign "wake TRUE, task unlinked" signature. Per-CPU
    // rows close it (the reference runs hrtimer expiry on per-CPU
    // bases; a shared expiry buffer is unrepresentable there).
    static HRES_FAST_BUF: crate::sync::percpu::CpuLocal<
        [FiredToken; wheel::EXPIRY_BUDGET],
        { crate::config::MAX_CPUS },
    > = crate::sync::percpu::CpuLocal::new(
        [FiredToken { id: 0, action: Action::None, late_ticks: 0, deadline: 0, pin: 0 }; wheel::EXPIRY_BUDGET],
    );
    let current = timer::get_jiffies();
    run_wheel_sweep(current, now_time, true, &HRES_FAST_BUF);
    true
}

/// Advance + collect + deliver one wheel pass (the old tail of
/// `timer_softirq_handler`, split for the RT-2X hardirq fast path).
/// `buf` is the caller's dedicated expired-token storage: the softirq
/// path passes the per-CPU EXPIRED_BUF row (re-entry impossible via the
/// SOFTIRQ guard), the hardirq fast path passes its own single row (see
/// `expire_hres_inline` — the two never alias: a timer IRQ landing in
/// the softirq deliver loop overwrites only its own row, and the
/// interrupted softirq iterates tokens it already copied out... it does
/// NOT: it borrows the row. That is why the hardirq path carries a
/// SEPARATE buffer).
///
/// R34: the collection budget bounds the per-pass work; leftover due
/// entries stay in their wheel list and drain on the next pass.
fn run_wheel_sweep(
    current: u64,
    now_time: u64,
    hres_due: bool,
    buf: &crate::sync::percpu::CpuLocal<[FiredToken; wheel::EXPIRY_BUDGET], { crate::config::MAX_CPUS }>,
) {
    // Per-CPU expiry row via CpuLocal (D-7): the softirq path's
    // SOFTIRQ_IN_PROGRESS guard and the hardirq fast path's own CPU
    // exclusivity are what CpuLocal's IRQ-off window encodes. An
    // out-of-range cpu id (unreachable) refuses the row and the sweep
    // becomes a no-op — the survive-and-taint stance.
    let expired_len = {
        let now = Now::new(current, now_time);
        let mut table = TIMER_TABLE.lock_irqsave();
        table.advance(now);
        let n = buf
            .with(|mut row| table.collect(now, &mut row[..]))
            .unwrap_or(0);
        // A wake timer leaves the wheel here and is woken further down,
        // after the lock: in between it is neither pending nor delivered.
        // Publish its id under the lock that removed it, so a reader
        // holding the same lock can tell "taken by a fire" from "gone
        // with no fire" (`wake_timer_state`, read by the scheduler's
        // park check).
        buf.with(|row| {
            for token in &row[..n] {
                if matches!(token.action, Action::Wake { .. }) {
                    FWHOW_ID[(token.id as usize) & FWHOW_MASK].store(token.id, Ordering::Relaxed);
                }
            }
        });
        n
    }; // TIMER_TABLE released here

    // Refresh the earliest-hres view: fired/removed timers may have been
    // the minimum. Cheap scan under TIMERS only.
    if hres_due {
        let next = {
            let table = TIMER_TABLE.lock_irqsave();
            table.min_hres()
        };
        HRES_NEXT.store(next, Ordering::Release);
    }

    // R12-3: delivery OUTSIDE the timer locks. The old in-lock
    // wake_up_process created a TIMERS -> GRQ nesting that wedged all
    // CPUs on the TIMERS lock whenever the GRQ side stalled (observed
    // after pipelines). The tokens are a detached snapshot; the ids
    // were removed from the wheel under the lock above (or re-armed
    // in place with a fresh delivery queued for the NEXT expiry).
    // The SoftirqCtx token records the delivery-context contract.
    // Delivery window: reads the row snapshot filled under the lock
    // above. On the softirq path the window keeps the existing IRQ-off
    // discipline (softirq runs with IRQs off); on the hardirq fast path
    // the window is already inside the timer IRQ.
    buf.with(|row| {
        let ctx = SoftirqCtx::new();
        let expired: &[FiredToken] = &row[..expired_len];
        deliver_fired(expired, ctx);
    });
}

/// Deliver collected expiries. Takes the `SoftirqCtx` capability —
/// only `timer_softirq_handler` can construct one, so this cannot be
/// called from task context (Rux timer actions are softirq-context
/// deliveries; must not sleep).
fn deliver_fired(expired: &[FiredToken], _ctx: SoftirqCtx) {
    for token in expired {
        let action = token.action;
        // Wakewatch: fire-lateness classification (one-shot hres fires
        // only; periodic entries carry 0). Healthy fire lateness is
        // bounded by one tick (10 ms at HZ=100); anything past 20 ms
        // under load is part of the outlier family.
        let late_ticks = token.late_ticks;
        if late_ticks > 0 {
            WW_FIRE_N.fetch_add(1, Ordering::Relaxed);
            // rt-r4: sum + us-max for the AVG side (see WW_FIRE_SUM_TICKS).
            // Plain add: wrapping needs ~584 years of summed lateness —
            // saturation is unreachable; fetch_add is one RMW.
            WW_FIRE_SUM_TICKS.fetch_add(late_ticks, Ordering::Relaxed);
            // Divide-first tick→µs (overflow discipline; 10 ticks/µs).
            let late_us_all = late_ticks
                / (crate::config::TIMER_CLOCK_FREQ_HZ as u64 / 1_000_000).max(1);
            let mut cur = WW_FIRE_MAX_US.load(Ordering::Relaxed);
            while late_us_all > cur {
                match WW_FIRE_MAX_US.compare_exchange_weak(
                    cur,
                    late_us_all,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            let late_ms = late_ticks * 1000 / crate::config::TIMER_CLOCK_FREQ_HZ;
            if late_ms >= 1 {
                WW_FIRE_LATE_N.fetch_add(1, Ordering::Relaxed);
            }
            let mut cur = WW_FIRE_LATE_MAX_MS.load(Ordering::Relaxed);
            while late_ms > cur {
                match WW_FIRE_LATE_MAX_MS.compare_exchange_weak(
                    cur,
                    late_ms,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
            if late_ms > 20 && ww_latefire_budget_ok() {
                crate::pr_err!(
                    "WW: TIMER-LATE-FIRE pid={} late={}ms (timer fired late; softirq starvation?)",
                    match action {
                        Action::Wake { pid } => pid,
                        _ => 0,
                    },
                    late_ms
                );
            }
        }
        // timer:timer_expire_entry / timer:timer_expire_exit — the
        // reference wraps the fired timer's callback (include/trace/
        // events/timer.h, run_timer_base); here the bracket goes around
        // the action dispatch below, the same execution. One outer
        // armed() check; the action discriminant (`function` field) is
        // computed only when an event is on. Unarmed cost: two branches
        // per delivered timer.
        let expire_traced = crate::trace::EVENT_TIMER_EXPIRE_ENTRY.armed()
            || crate::trace::EVENT_TIMER_EXPIRE_EXIT.armed();
        let action_disc = if expire_traced {
            match action {
                Action::None => 0u64,
                Action::Wake { .. } => 1,
                Action::Signal { .. } => 2,
                Action::TimerFd { .. } => 3,
            }
        } else {
            0
        };
        if crate::trace::EVENT_TIMER_EXPIRE_ENTRY.armed() {
            crate::trace::record(
                &crate::trace::EVENT_TIMER_EXPIRE_ENTRY,
                [
                    token.id,
                    action_disc,
                    crate::drivers::timer::get_jiffies(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ],
            );
        }
        match action {
            Action::Wake { pid } => {
                // R13-3: pinned (softirq wake racing a concurrent reap) — the
                // last unpinned cross-CPU wake path.
                // The pinned shape first (NO-HEAL 12-05 follow-up): a
                // self-sleep timer carries its target's strong reference
                // from arm time (see add_timer_wakeup), so a fire after
                // the sleeper exited resolves to the pinned, refusing
                // task instead of panicking on a reaped pid. Ownership:
                // the token's pin IS the +1 reference the lookup below
                // would have taken — the tail task_put covers both.
                let task = if token.pin != 0 {
                    token.pin as *mut crate::process::task::Task
                } else {
                    crate::process::pid_hash::pid_hash_lookup_pinned(pid)
                };
                if !task.is_null() {
                    let ok = crate::sched::wake_up_process(task);
                    // nanosleep-loss conviction: fire-side direct map —
                    // every FIRED wake id + jiffies. The id went into its
                    // slot when the sweep took the entry (`run_wheel_sweep`).
                    {
                        let d = (token.id as usize) & FWHOW_MASK;
                        FWHOW_JIF[d].store(
                            crate::drivers::timer::get_jiffies(),
                            Ordering::Relaxed,
                        );
                        FWHOW_OK[d].store(ok as u8, Ordering::Relaxed);
                    }
                    // nanosleep-loss hunt: the wake's outcome + the
                    // target's post-wake linkage state.
                    if !task.is_null() {
                        // SAFETY (one adopt edge): the FiredToken target is
                        // the pinned wake target (pin held by the token's
                        // id through the wheel's removal discipline);
                        // TaskBorrow's short-read contract.
                        if let Some(t) = super::timer::edges::task_borrow_from_raw(task) {
                            let (onrq, key, stb) = (
                                t.sched_entity().on_rq.load(Ordering::Relaxed),
                                t.sched_entity().timeline_key().is_some(),
                                t.state().bits(),
                            );
                            fw_record(pid, ok, onrq, key, stb);
                        } else {
                            fw_record(pid, ok, false, false, 0xFFFF);
                        }
                    } else {
                        fw_record(pid, ok, false, false, 0xFFFF);
                    }
                    // A refused wake here is the reference's ttwu
                    // state-mismatch drop. wake_up_process returns false
                    // exactly when its filter read the target RUNNING (no
                    // transition happened — the timer found the task awake,
                    // e.g. a sleeper still in its pre-park window or one
                    // that already left the sleep this timer belonged to),
                    // or for the two design refusals (pid 0 / a throttled
                    // SCHED_DEADLINE target). The lost-wake shape — a
                    // SLEEPING target whose enqueue was refused — never
                    // returns as `false`: Task::wake_up_impl's W2 check
                    // panics at the decision point, under the GRQ hold.
                    //
                    // The TIMER-WAKE-DROPPED re-read that used to live here
                    // (state != RUNNING after a refused wake => panic) was
                    // unsound: the wake path itself takes unbounded time
                    // (GRQ contention, census prints), and the target is
                    // free to enter its NEXT sleep in that time. ubx146
                    // convicted it as a false positive: the timer found
                    // journald RUNNING between two poll rounds and the
                    // re-read saw the next round's park microseconds later.
                    crate::process::task::Task::task_put(task);
                } else {
                    // NO-HEAL (2026-12-05): the wheel consumed a fired
                    // one-shot and the pid could not resolve — the wake is
                    // lost. The reference never looks a pid up at fire time
                    // (hrtimer_wakeup holds the task_struct pointer; the
                    // exit path cancels every pending timer), so an
                    // unresolved pid is unrepresentable. Panic.
                    panic!(
                        "WAKE-PID-MISS pid={} (timer fired but target unresolved — wake dropped; exit path must cancel pending timers)",
                        pid
                    );
                }
            }
            Action::TimerFd { tfd } => {
                // R13-3 (H48 re-closed after R12-3): re-validate under TIMERS
                // that the id is still absent (not deleted-and-re-added) before
                // touching the fd's counter — a timerfd_close + free between
                // snapshot and delivery made this an add on freed memory.
                // R31-2 (third and correct form): ALWAYS deliver — both R25-1
                // and R28-1 accidentally SUPPRESSED periodic timerfd delivery
                // (rearmed ids were excluded, but rearmed ids are exactly the
                // periodic ones). The H48 close-race (increment on a freed
                // counter) is accepted per the timerfd refcount audit.
                // The address names the whole TimerFd so the notify hook can
                // also wake readers blocked in timerfd_read (review批次1).
                crate::syscall::misc::timerfd_expire_notify(tfd);
            }
            Action::Signal { pid, signo } => {
                let _ = crate::signal::send_signal(pid, signo);
            }
            Action::None => {}
        }
        if crate::trace::EVENT_TIMER_EXPIRE_EXIT.armed() {
            crate::trace::record(
                &crate::trace::EVENT_TIMER_EXPIRE_EXIT,
                [token.id, action_disc, 0, 0, 0, 0, 0, 0, 0, 0],
            );
        }
    }
}

/// Jiffies of the last reaper zombie-linger scan (rux:schedtrace (retired dfx=schedtrace)).


// ==================== Wakewatch forensics (vsync-starvation hunt) ====
//
// cc13 evidence: a 16 ms usleep in the loaded OH system occasionally
// takes 0.5–0.7 s in-process, plus one ~41 s dead stop per boot, while
// the isolated probe stays at 16.2/16.8 ms. These counters bracket the
// outlier from the kernel side:
//
//   - WW_HRES_LAST/N: per-CPU stamp of the last Hrtimer-softirq entry
//     (time ticks) + run count. A CPU whose stamp ages > 1 s while
//     others tick names timer-softirq starvation on THAT CPU.
//   - fire lateness: for every fired hres entry, now - expires_time at
//     collection. TIMER-LATE-FIRE prints outliers (>20 ms) after the
//     TIMERS/ACTIONS locks drop; the heartbeat carries the max.
//   - WAKE-PID-MISS: an expiry whose wake_pid no longer resolves —
//     a silently dropped wake token.
//   - heartbeat: one printk line per second with the cumulative view
//     (fires, late max, per-CPU softirq age, wake→run stats from
//     sched::wakewatch).
static WW_FIRE_N: AtomicU64 = AtomicU64::new(0);
static WW_FIRE_LATE_MAX_MS: AtomicU64 = AtomicU64::new(0);
/// rt-r4 (R2 residual attribution): fire-lateness SUM in time ticks over
/// the same population as WW_FIRE_N (every hres fire with late_ticks>0 —
/// effectively ALL hres wake fires: any fire past its deadline by one
/// tick counts). avg = SUM/N is the AVG side of the CYC-FIRE-LATE tail
/// bracket (46 us cyclictest avg decomposition).
static WW_FIRE_SUM_TICKS: AtomicU64 = AtomicU64::new(0);
/// rt-r4: cumulative max fire lateness in us (the existing MAX_MS is
/// ms-granular — useless at the 10-1000 us class the residual lives in).
static WW_FIRE_MAX_US: AtomicU64 = AtomicU64::new(0);
static WW_FIRE_LATE_N: AtomicU64 = AtomicU64::new(0);
static WW_PIDMISS_N: AtomicU64 = AtomicU64::new(0);
/// Wakewatch: nanosleep belt-and-braces re-arms (one-shot token
/// consumed before deadline — the early-fire family).
static WW_REARM_N: AtomicU64 = AtomicU64::new(0);

// nanosleep-loss hunt: deliver_fired per-wake outcome ring (module
// statics so the heartbeat census can read them).
pub static FW_IX: AtomicUsize = AtomicUsize::new(0);
pub static FW_PID: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];
pub static FW_OK: [AtomicU8; 64] = [const { AtomicU8::new(0) }; 64];
pub static FW_ONRQ: [AtomicU8; 64] = [const { AtomicU8::new(0) }; 64];
pub static FW_KEY: [AtomicU8; 64] = [const { AtomicU8::new(0) }; 64];
pub static FW_ST: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

// nanosleep-loss conviction: fire-side direct map (id-keyed). The id
// slot is also the record `wake_timer_state` reads: the sweep writes
// the id when it takes a wake timer out of the wheel.
const FWHOW_MASK: usize = 16383;
pub static FWHOW_ID: [AtomicU64; 16384] = [const { AtomicU64::new(0) }; 16384];
pub static FWHOW_JIF: [AtomicU64; 16384] = [const { AtomicU64::new(0) }; 16384];
pub static FWHOW_OK: [AtomicU8; 16384] = [const { AtomicU8::new(0) }; 16384];

// nanosleep-loss hunt: per-pid LAST-fire record (module level).
pub static FWT_PID: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
pub static FWT_OK: [AtomicU8; 32] = [const { AtomicU8::new(0) }; 32];
pub static FWT_ONRQ: [AtomicU8; 32] = [const { AtomicU8::new(0) }; 32];
pub static FWT_KEY: [AtomicU8; 32] = [const { AtomicU8::new(0) }; 32];
pub static FWT_ST: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];
pub static FWT_JIF: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

#[inline]
fn fw_record(pid: u32, ok: bool, on_rq: bool, key: bool, st: u32) {
    let slot = FW_IX.fetch_add(1, Ordering::Relaxed) % 64;
    FW_PID[slot].store(pid, Ordering::Relaxed);
    FW_OK[slot].store(ok as u8, Ordering::Relaxed);
    FW_ONRQ[slot].store(on_rq as u8, Ordering::Relaxed);
    FW_KEY[slot].store(key as u8, Ordering::Relaxed);
    FW_ST[slot].store(st, Ordering::Relaxed);
    // per-pid LAST-fire side table (survives the ring's roll)
    let jif = crate::drivers::timer::get_jiffies();
    for k in 0..32 {
        if FWT_PID[k].load(Ordering::Relaxed) == pid
            && FWT_PID[k]
                .compare_exchange(pid, pid, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            FWT_OK[k].store(ok as u8, Ordering::Relaxed);
            FWT_ONRQ[k].store(on_rq as u8, Ordering::Relaxed);
            FWT_KEY[k].store(key as u8, Ordering::Relaxed);
            FWT_ST[k].store(st, Ordering::Relaxed);
            FWT_JIF[k].store(jif, Ordering::Relaxed);
            return;
        }
    }
    for k in 0..32 {
        if FWT_PID[k]
            .compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            FWT_OK[k].store(ok as u8, Ordering::Relaxed);
            FWT_ONRQ[k].store(on_rq as u8, Ordering::Relaxed);
            FWT_KEY[k].store(key as u8, Ordering::Relaxed);
            FWT_ST[k].store(st, Ordering::Relaxed);
            FWT_JIF[k].store(jif, Ordering::Relaxed);
            return;
        }
    }
}

// nanosleep-loss conviction: timed-sleep loop-iteration counter (side
// table keyed by task pointer; no Task layout change). One relaxed add
// per nanosleep_impl loop pass; read by the heartbeat census.
pub static NSL_TASK: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
pub static NSL_ITER: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];

#[inline]
pub fn nsleep_iter_bump() {
    let Some(t) = crate::sched::current() else { return };
    let key = t as *mut crate::process::Task as usize;
    for k in 0..16 {
        if NSL_TASK[k].load(Ordering::Relaxed) == key {
            NSL_ITER[k].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
    for k in 0..16 {
        if NSL_TASK[k]
            .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            NSL_ITER[k].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

/// Reader: the task's timed-sleep loop-iteration count (0 = unseen).
pub fn nsleep_iter_of(task: *mut crate::process::Task) -> u64 {
    let key = task as usize;
    for k in 0..16 {
        if NSL_TASK[k].load(Ordering::Relaxed) == key {
            return NSL_ITER[k].load(Ordering::Relaxed);
        }
    }
    0
}

/// Wakewatch: count a nanosleep early-token-consumption re-arm.
pub fn ww_note_rearm() {
    WW_REARM_N.fetch_add(1, Ordering::Relaxed);
}

/// Wakewatch: per-CPU timer-IRQ arrival counts (storm detector).
pub static WW_TICK_IRQ: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];

/// Wakewatch: per-CPU stamp of the last timer-IRQ arrival (time ticks;
/// 0 = never). Lets the TIMER-SOFTIRQ-STALL report discriminate "IRQs
/// stopped arriving" (IF=0 window) from "arrived but dispatch skipped".
static WW_TICK_LAST: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];

/// Wakewatch: record a timer-IRQ arrival on `cpu` (x86_64 tick path).
pub fn ww_note_tick_arrival(cpu: usize) {
    if cpu < crate::config::MAX_CPUS {
        WW_TICK_LAST[cpu].store(read_time_stamp(), Ordering::Release);
    }
}

#[inline]
fn read_time_stamp() -> u64 {
    crate::drivers::timer::read_time()
}

/// Wakewatch: age in ms of cpu's last timer-IRQ arrival (0 = never
/// arrived — pre-tick boot, or the stamp predates the LAPIC switch).
pub fn ww_tick_age_ms(cpu: usize) -> u64 {
    if cpu >= crate::config::MAX_CPUS {
        return 0;
    }
    let last = WW_TICK_LAST[cpu].load(Ordering::Acquire);
    if last == 0 {
        return 0;
    }
    let age = crate::drivers::timer::read_time().saturating_sub(last);
    age * 1000 / crate::config::TIMER_CLOCK_FREQ_HZ
}

/// Rate-gated direct-console print for fire-lateness outliers (no GRQ
/// held at the call site, but printk could interleave with GRQ-held
/// direct writes — keep the same putchar_no_lock discipline).
fn ww_latefire_budget_ok() -> bool {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::drivers::timer::get_jiffies();
    let last = LAST.load(Ordering::Acquire);
    // sc167 storm gate: 10 jiffies (100 ms) let sc166 print 2503 STALL
    // lines, each a ~110-char direct-console write charged with IF=0 —
    // the report fed the storm it measured. 100 jiffies = one per second.
    if now.wrapping_sub(last) < 100 {
        return false;
    }
    LAST.compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}


// Initialization: the old dead `pub fn init()` (never called anywhere — it
// only seeded LAST_TICK and printed a banner) was removed in the review
// batch-8 dead-code cleanup; the softirq scan self-seeds LAST_TICK on its
// first run (line ~197).

// ============================================================================
// SP-5 round 5: frozen-tick trap (timers/interrupts guarded domain, x86_64)
// ============================================================================
//
// Round-4 clock discriminator proved the SP-5 cascade runs with the timer
// IRQs dead on BOTH CPUs while the timebase advances (tb 6.17M -> 7.05M,
// WW_TICK_IRQ frozen 46/50). This trap fires from contexts that provably
// still execute during the cascade (the OOM-FORENSIC dump on the
// allocation-failure path) and prints the four-way discrimination:
//   (a) LAPIC timer programmed off / one-shot exhausted (who re-arms?)
//   (b) IF=0 stuck on a CPU (peer IPI probe times out)
//   (c) IRR bit stuck (APIC accepted, delivery blocked)
//   (d) halt wakeup lost (peer idle + TMCCT exhausted)
//
// Everything is printed on ONE line per CPU so the known doubled-console
// interleave cannot split a report across lines.

#[cfg(target_arch = "x86_64")]
pub fn tick_trap_report(site: &str) {
    use crate::drivers::intc::apic;

    let me = crate::arch::cpu_id() as usize;
    let tb_now = crate::drivers::timer::read_time();

    // --- SELF (the CPU executing the dump) ---
    let if_self = crate::arch::cpu::get_interrupts_state();
    let snap_self = apic::lapic_timer_snapshot();
    let (idle_phase_self, pid_self) = {
        let cur = crate::sched::current();
        let p = cur.map(|t| t.pid()).unwrap_or(0);
        (crate::sched::sched::WW_IDLE_PHASE[me].load(Ordering::Relaxed), p)
    };
    match &snap_self {
        Some(s) => crate::println!(
            "TICKTRAP[{}] self cpu={} lvt={:#x} tmict={} tmcct={} svr={:#x} tpr={:#x} irr7={:#x} isr7={:#x} IF={} pid={} idlephase={} schedphase={} verdict={} arms={} armop={} arm_tb_delta={} arm_deadline={} arm_counts={} tickirq={} tickage_ms={} freq={} cli_open={}",
            site, me,
            s.lvt, s.tmict, s.tmcct, s.svr, s.tpr, s.irr7, s.isr7,
            if_self, pid_self, idle_phase_self,
            crate::sched::sched::SCHED_CS_PHASE[me].load(Ordering::Relaxed),
            apic::tick_trap_adjudicate(s),
            apic::TIMER_ARM_SEQ[me].load(Ordering::Relaxed),
            apic::TIMER_ARM_OP[me].load(Ordering::Relaxed),
            tb_now.saturating_sub(apic::TIMER_ARM_TB[me].load(Ordering::Relaxed)),
            apic::TIMER_ARM_DEADLINE[me].load(Ordering::Relaxed),
            apic::TIMER_ARM_COUNTS[me].load(Ordering::Relaxed),
            WW_TICK_IRQ[me].load(Ordering::Relaxed),
            ww_tick_age_ms(me),
            apic::LAPIC_TIMER_FREQ.load(Ordering::Relaxed),
            match crate::debug::syscost::open_cli_segment(me) {
                Some((file, line, age_raw)) => alloc::format!(
                    "{}:{} age_ms~{}",
                    file,
                    line,
                    // raw TSC -> ms (indicative; KVM TSCs are synced)
                    age_raw / (apic::TSC_FREQ.load(Ordering::Relaxed) / 1000).max(1)
                ),
                None => alloc::string::String::from("-"),
            },
        ),
        None => crate::println!(
            "TICKTRAP[{}] self cpu={} apic-not-ready IF={} pid={} tickirq={}",
            site, me, if_self, pid_self, WW_TICK_IRQ[me].load(Ordering::Relaxed)
        ),
    }



}
#[cfg(not(target_arch = "x86_64"))]
pub fn tick_trap_report(_site: &str) {}

// ============================================================================
// Wall-clock epoch offset (moved from syscall/time.rs, crate-flip step 3:
// RTC boot + vDSO refresh plumbing — framework-shaped, consumed by rtc,
// printk, vdso, and the clock_settime syscall family.)
// ============================================================================

/// settimeofday / clock_settime(CLOCK_REALTIME).
static WALL_EPOCH_OFFSET_NS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Current wall-clock epoch offset (seconds, floored).
pub fn wall_epoch_offset_secs() -> u64 {
    wall_epoch_offset_ns() / 1_000_000_000
}

/// Current wall-clock epoch offset (nanoseconds).
pub fn wall_epoch_offset_ns() -> u64 {
    WALL_EPOCH_OFFSET_NS.load(core::sync::atomic::Ordering::Acquire)
}

/// Set the wall-clock epoch offset, seconds variant (RTC boot path).
pub fn set_wall_epoch_offset_secs(secs: u64) {
    set_wall_epoch_offset_ns(secs.saturating_mul(1_000_000_000));
}

/// Set the wall-clock epoch offset (settimeofday / clock_settime path).
pub fn set_wall_epoch_offset_ns(ns: u64) {
    WALL_EPOCH_OFFSET_NS.store(ns, core::sync::atomic::Ordering::Release);
    // P2 vDSO: refresh the shared data page immediately so REALTIME
    // readers do not wait for the next timer tick.
    crate::mm::vdso::vdso_data_tick();
}

/// Current CLOCK_REALTIME (monotonic + wall epoch offset) as (secs, nanos).
/// FIX8: shared by the adjtimex GET path (tx.time) and ADJ_SETOFFSET.
/// Also shared with the POSIX-mq absolute-timeout conversion
/// (kernel/src/ipc/posix_mq.rs), whose timeout is an ABSOLUTE
/// CLOCK_REALTIME deadline interpreted against the same base
/// clock_gettime serves.
pub fn realtime_secs_nanos() -> (i64, u64) {
    let (s, ns) = monotonic_time();
    let total_ns = (s as u128 * 1_000_000_000u128 + ns as u128)
        + wall_epoch_offset_ns() as u128;
    ((total_ns / 1_000_000_000u128) as i64, (total_ns % 1_000_000_000u128) as u64)
}

/// Read the monotonic clock as (seconds, nanoseconds) from the CLINT.
pub fn monotonic_time() -> (u64, u64) {
    let cycles = crate::arch::cpu::read_time();
    let freq_hz: u64 = crate::config::TIMER_CLOCK_FREQ_HZ; // 10 MHz
    (cycles / freq_hz, (cycles % freq_hz) * 1_000_000_000 / freq_hz)
}

/// Nanoseconds → ticks of the nominal clock (`TIMER_CLOCK_FREQ_HZ` per
/// second), truncated.
///
/// The product is formed in 128 bits. In 64-bit arithmetic it saturates
/// once `nanos` passes `u64::MAX / TIMER_CLOCK_FREQ_HZ`, which is
/// 1844.674 s. Until 2026-12-07 `timer_settime` and `nanosleep` did that:
/// every POSIX timer armed on a system up longer than half an hour got
/// the deadline 1844.674 s after boot — in the past, so it fired at once
/// (`timeout 5 sleep 1` exited 124 after one millisecond) — an absolute
/// target beyond that point was pulled back to it, and a sleep longer
/// than that ended there. The quotient of a 64-bit nanosecond count by
/// 100 always fits in 64 bits, so no clamp is needed.
pub fn ns_to_ticks(nanos: u64) -> u64 {
    ((nanos as u128) * (crate::config::TIMER_CLOCK_FREQ_HZ as u128) / 1_000_000_000) as u64
}

/// [`ns_to_ticks`] rounded up to a whole tick.
pub fn ns_to_ticks_ceil(nanos: u64) -> u64 {
    let product = (nanos as u128) * (crate::config::TIMER_CLOCK_FREQ_HZ as u128);
    ((product + 999_999_999) / 1_000_000_000) as u64
}

/// Ticks of the nominal clock → nanoseconds, the twin of
/// [`ns_to_ticks`]. The result is clamped to `u64::MAX` (584 years).
///
/// The product is formed in 128 bits. In 64-bit arithmetic
/// `ticks.saturating_mul(1_000_000_000)` saturates at the same
/// 1844.674 s, and a clock read that way stands still from there on.
/// Until 2026-12-07 the lockup detectors kept their timestamps in the
/// nanoseconds of that product: half an hour after boot every "now
/// minus last tick" became a constant, so no soft lockup, hard lockup
/// or hung task could be reported, and the scheduler's reading of how
/// long a CPU's timer interrupts have been frozen could not grow past
/// that point.
pub fn ticks_to_ns(ticks: u64) -> u64 {
    let nanos = (ticks as u128) * 1_000_000_000u128
        / (crate::config::TIMER_CLOCK_FREQ_HZ as u128);
    if nanos > u64::MAX as u128 {
        u64::MAX
    } else {
        nanos as u64
    }
}
