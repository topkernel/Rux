//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! RISC-V Timer driver
//!
//! Uses SBI calls or sstc extension to set timer
#![forbid(unsafe_code)]

use riscv::register::time;
use crate::sbi;
use core::sync::atomic::{AtomicU64, Ordering};
use core::arch::asm;

/// Timer frequency (QEMU virt platform) - from config
pub const CLOCK_FREQ: u64 = crate::config::TIMER_CLOCK_FREQ_HZ;

/// System clock frequency (HZ) - from config
///
/// Triggers HZ clock interrupts per second
pub const HZ: u64 = crate::config::KERNEL_HZ as u64;

/// Time slice length (10 milliseconds)
///
/// Each time slice is 10ms, used for preemptive scheduling
const TIME_SLICE_TICKS: u64 = CLOCK_FREQ / HZ;  // 10ms

/// jiffies - global clock counter
///
///
/// Used for:
/// - Time measurement
/// - Timeout management
/// - Scheduling statistics
/// - Performance analysis
///
/// Type: AtomicU64 (supports multi-core concurrent access)
static JIFFIES: AtomicU64 = AtomicU64::new(0);

/// timebase value at the first tick — the origin of the nominal tick grid.
static JIFFIES_BASE: AtomicU64 = AtomicU64::new(0);

/// jiffies related functions

/// Get current jiffies value
///
///
/// # Returns
/// - Current jiffies value (clock interrupt count since system boot)
#[inline]
pub fn get_jiffies() -> u64 {
    JIFFIES.load(Ordering::Acquire)
}

/// Test-only deterministic jiffy advance (unit-test harness): the tests
/// run with the timer interrupt disabled and — since R87 keeps secondary
/// harts interrupt-less until boot_complete — nothing increments JIFFIES
/// during the suite. Tests that need "time has passed" semantics (e.g.
/// the tcp-karn RTT-sampling control) bump the counter explicitly
/// instead of relying on incidental ticks.
#[cfg(feature = "unit-test")]
pub fn test_advance_jiffies(n: u64) {
    JIFFIES.fetch_add(n, core::sync::atomic::Ordering::Release);
}

/// Floor-map an absolute timebase value onto the jiffy grid — the
/// read side of increment_jiffies' `floor((time - base) / period)`
/// derivation (0 before the grid origin is established). The timer
/// wheel uses this to derive an hres entry's first-check jiffy from
/// its precise time-CSR deadline, so routing never trusts
/// caller-supplied jiffy bookkeeping.
#[inline]
pub fn jiffy_floor_of_time(t: u64) -> u64 {
    let base = JIFFIES_BASE.load(Ordering::Acquire);
    if base == 0 {
        return 0;
    }
    t.saturating_sub(base) / TIME_SLICE_TICKS
}

/// The inverse of `jiffy_floor_of_time`: the timebase value at which
/// jiffy `j` begins (`base + j * period`). /proc/timer_list converts
/// jiffy-domain expiries to nanoseconds through it, so a jiffy timer and
/// the `now at` line sit on the same origin.
#[inline]
pub fn jiffy_to_time(j: u64) -> u64 {
    JIFFIES_BASE
        .load(Ordering::Acquire)
        .saturating_add(j.saturating_mul(TIME_SLICE_TICKS))
}

/// Coarse time in nanoseconds since boot, snapped to the NOMINAL tick
/// grid and computed from the LIVE timebase — never from the stored
/// JIFFIES counter, whose tick-handler updates can lag the timebase by
/// seconds under heavy load / TCG. This is the kernel's
/// ktime_get_coarse_real_ts64 equivalent: every filesystem timestamp
/// stamp AND every CLOCK_REALTIME_COARSE / CLOCK_MONOTONIC_COARSE read
/// must route through the same source, or a timestamp bracketed by two
/// coarse reads can fall outside it (LTP utime01: utime(NULL) stamped
/// the inode with live seconds while tst_get_fs_timestamp()'s
/// CLOCK_REALTIME_COARSE lagged 3s behind — st_mtime > post_time).
/// Grid-snapping (not raw live time) keeps the "1/HZ granularity"
/// coarse-clock contract while bounding the error to one tick.
#[inline]
pub fn coarse_ns_since_boot() -> u64 {
    read_time() / TIME_SLICE_TICKS * (1_000_000_000 / HZ)
}

/// Advance jiffies from the TIMEBASE, not from IRQ counts.
///
/// Review批次7 (TIMING 高): every hart's timer IRQ incremented the single
/// global counter — with 4 CPUs, jiffies ran 4x fast (every jiffies-based
/// timeout fired at 1/4 of its nominal duration). Deriving jiffies from
/// `floor((time - base) / ticks_per_period)` instead makes the update
/// idempotent and multi-hart safe, and also keeps jiffies glued to the
/// NOMINAL tick grid (immune to accumulated re-arm latency).
#[inline]
fn increment_jiffies() {
    let now = read_time();
    // Establish the grid origin on the first call (boot CPU's first tick):
    // the period's multiple at or before `now`, so that a jiffy ends where
    // a tick is armed for (timer::jiffy_grid_origin; the x86_64 twin has
    // the measured cost of the bare first-call time).
    if JIFFIES_BASE.load(Ordering::Acquire) == 0 {
        JIFFIES_BASE
            .compare_exchange(
                0,
                crate::timer::jiffy_grid_origin(now, TIME_SLICE_TICKS),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok();
    }
    let base = JIFFIES_BASE.load(Ordering::Acquire);
    let nominal = now.saturating_sub(base) / TIME_SLICE_TICKS;
    // Monotonic: only ever move forward (max of current and nominal).
    let mut cur = JIFFIES.load(Ordering::Acquire);
    while nominal > cur {
        match JIFFIES.compare_exchange_weak(
            cur,
            nominal,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

/// Convert jiffies to milliseconds
///
#[inline]
pub const fn jiffies_to_msecs(jiffies: u64) -> u64 {
    jiffies * 1000 / HZ
}

/// Convert milliseconds to jiffies
///
#[inline]
pub const fn msecs_to_jiffies(msecs: u64) -> u64 {
    msecs * HZ / 1000
}

/// Read current time (time CSR)
#[inline]
pub fn read_time() -> u64 {
    time::read() as u64
}

/// High-resolution nanoseconds since boot, straight from the time CSR
/// (no jiffy quantization). Used by poll/select-style waits whose
/// timeout contract must not expire early: jiffy floors turn a 1ms
/// pselect into an instant return (LTP nanosleep01/select02/poll02
/// "woken up early" family). u128 intermediate — a u64 multiply would
/// overflow after ~30 minutes of uptime.
#[inline]
pub fn monotonic_ns_since_boot() -> u64 {
    ((read_time() as u128) * 1_000_000_000u128 / (CLOCK_FREQ as u128)) as u64
}


/// Set timer using SBI call (fallback)
#[inline]
fn set_timer_sbi(deadline: u64) {
    sbi::set_timer(deadline);
}

/// Set timer - use SBI set_timer for reliable cross-hart behavior.
///
/// Direct stimecmp writes from S-mode can race with OpenSBI's M-mode
/// timer management on QEMU virt.  SBI set_timer goes through M-mode
/// which ensures the correct per-hart timer is armed.
pub fn set_timer(deadline: u64) {
    set_timer_sbi(deadline);
}

/// Set next timer interrupt, aligned to the NOMINAL tick grid — but never
/// later than the earliest outstanding HIGH-RESOLUTION deadline (precise
/// sleeps; LTP clock_nanosleep02 forbids early wakeups, so the hart timer
/// must be able to fire BETWEEN grid ticks).
///
/// Review批次8: arming at `now + period` accumulates every handler's
/// latency into the period (permanent drift — sleeps lengthen under
/// load). Rounding up to the next grid multiple keeps the interrupt
/// cadence glued to nominal 1/HZ boundaries.
pub fn set_next_trigger() {
    set_next_trigger_at(read_time());
}

/// `set_next_trigger` with the clock reading taken beforehand. The tick
/// code of timer/nohz.rs, compiled on every architecture, arms the clock
/// in this form; this hart's interrupt re-arms at the start of its
/// handler, from a reading of its own.
pub fn set_next_trigger_at(now: u64) {
    let current = read_time();
    let mut deadline = (now / TIME_SLICE_TICKS + 1) * TIME_SLICE_TICKS;
    let hres = crate::timer::hres_next_deadline();
    if hres < deadline {
        deadline = hres.max(current + 1);
    }
    set_timer(deadline);
}

/// Re-arm THIS hart's timer to min(next grid tick, earliest hres deadline).
/// Called by a task that just registered a high-resolution sleep so the
/// already-armed (later) grid tick does not delay its precise wake.
pub fn rearm_for_hres() {
    set_next_trigger();
}

/// Clock interrupt handler
///
///
/// # Functions
/// 1. Update jiffies counter
/// 2. Update system runtime statistics
/// 3. Trigger scheduler tick
/// 4. Process timer callbacks
///
/// # When called
/// Called by trap_handler on every clock interrupt
///
/// # Notes
/// - Called in interrupt context, cannot sleep
/// - Must complete quickly to avoid affecting system performance
pub fn timer_interrupt_handler() {
    // 1. Update jiffies counter
    increment_jiffies();

    // 1.5 P2 vDSO: refresh the shared time-data page under its seqlock
    // so user-space __vdso_clock_gettime readers keep a recent base.
    crate::mm::vdso::vdso_data_tick();

    // 2. Raise Timer softirq for TCP timer processing
    //    (retransmission, delayed ACK, etc. — deferred to bottom half).
    //    sc184 (lane 2, perf-audit F1): gated on the table's high-water
    //    count — the handler early-returns when it is 0, so the raise
    //    was pure irq-exit dispatch overhead (x86_64 twin has details).
    if crate::net::tcp::get_tcp_socket_table().count() > 0 {
        crate::interrupt::softirq::raise_softirq_irqoff(
            crate::interrupt::softirq::SoftirqIndex::Timer as usize,
        );
    }

    // 2.4 RT-2X item 4 (paired-test queue): expire due high-resolution
    //     timers at the TOP of the IRQ — the reference's
    //     hrtimer_interrupt shape (the x86_64 twin carries the measured
    //     story; run/RT-2X.md). The raise below stays for timers armed
    //     during this delivery.
    crate::timer::expire_hres_inline();

    // 2.5 Raise Hrtimer softirq for software timer processing.
    //     sc184 (lane 2): gated until a timer has been armed or an hres
    //     deadline is due (see TIMER_EVER_ARMED in timer.rs).
    if crate::timer::timer_softirq_work_pending() {
        crate::interrupt::softirq::raise_softirq_irqoff(
            crate::interrupt::softirq::SoftirqIndex::Hrtimer as usize,
        );
    }

    // 3. TODO: Update process runtime statistics
    //    - Current process utime/stime
    //    - CPU statistics

    // 4. TODO: Process software timers
    //    - Check expired timers
    //    - Call timer callback functions

    // 5. TODO: Trigger scheduler tick
    //    - Update current process runtime
    //    - Check if scheduling is needed
    //    - Set need_resched flag

    // Note: Scheduling is handled by schedule() call in trap.rs
}
