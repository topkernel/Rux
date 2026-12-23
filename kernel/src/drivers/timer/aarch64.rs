//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! AArch64 Timer driver — architectural generic timer (virtual counter).
//!
//! Uses CNTVCT_EL0 (monotonic counter), CNTFRQ_EL0 (frequency) and the
//! EL1 VIRTUAL timer (CNTV_CVAL_EL0 / CNTV_CTL_EL0) for the periodic tick.
//! The virtual timer is chosen over the physical timer because it is
//! always accessible at EL1 — no CNTHCTL_EL2 gating to arrange while
//! bringing up the EL2→EL1 boot path. GICv3 PPI for the virtual timer is
//! INTID 27 (PPI 11); wired in stage 3 with the GIC bring-up.
//!
//! The jiffies machinery mirrors the riscv64 driver: jiffies derive from
//! the LIVE counter against the NOMINAL tick grid (multi-cpu safe,
//! immune to accumulated re-arm latency — see the riscv64 twin for the
//! review history).
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

/// System clock frequency (HZ) - from config
pub const HZ: u64 = crate::config::KERNEL_HZ as u64;

/// Cached CNTFRQ_EL0 (read once at first use; 64 MHz class on QEMU virt)
static CLOCK_FREQ_CACHED: AtomicU64 = AtomicU64::new(0);

/// Nominal ticks per period — computed from the LIVE frequency
#[inline]
fn ticks_per_period() -> u64 {
    clock_freq() / HZ
}

/// Timer counter frequency (runtime from CNTFRQ_EL0)
#[inline]
pub fn clock_freq() -> u64 {
    let f = CLOCK_FREQ_CACHED.load(Ordering::Acquire);
    if f != 0 {
        return f;
    }
    let live = crate::arch::cpu::get_counter_freq();
    CLOCK_FREQ_CACHED
        .compare_exchange(0, live, Ordering::AcqRel, Ordering::Acquire)
        .ok();
    live
}

/// Compile-time nominal frequency (config parity; runtime CNTFRQ is
/// authoritative — QEMU virt aarch64 does NOT run at the 10 MHz the
/// riscv64 CLINT does)
pub const CLOCK_FREQ: u64 = crate::config::TIMER_CLOCK_FREQ_HZ;

/// jiffies - global clock counter
static JIFFIES: AtomicU64 = AtomicU64::new(0);

/// timebase value at the first tick — origin of the nominal tick grid
static JIFFIES_BASE: AtomicU64 = AtomicU64::new(0);

/// Get current jiffies value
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
/// read side of increment_jiffies' `floor((now - base) / period)`
/// derivation (0 before the grid origin is established). The timer
/// wheel uses this to derive an hres entry's first-check jiffy from
/// its precise counter deadline, so routing never trusts
/// caller-supplied jiffy bookkeeping.
#[inline]
pub fn jiffy_floor_of_time(t: u64) -> u64 {
    let base = JIFFIES_BASE.load(Ordering::Acquire);
    if base == 0 {
        return 0;
    }
    t.saturating_sub(base) / ticks_per_period()
}

/// The inverse of `jiffy_floor_of_time`: the counter value at which
/// jiffy `j` begins (`base + j * period`). /proc/timer_list converts
/// jiffy-domain expiries to nanoseconds through it, so a jiffy timer and
/// the `now at` line sit on the same origin.
#[inline]
pub fn jiffy_to_time(j: u64) -> u64 {
    JIFFIES_BASE
        .load(Ordering::Acquire)
        .saturating_add(j.saturating_mul(ticks_per_period()))
}

/// Coarse time in nanoseconds since boot, snapped to the NOMINAL tick
/// grid and computed from the LIVE timebase (riscv64 twin has the LTP
/// utime01 history; same contract here)
#[inline]
pub fn coarse_ns_since_boot() -> u64 {
    let period_ns = 1_000_000_000 / HZ;
    read_time() / ticks_per_period() * period_ns
}

/// Advance jiffies from the TIMEBASE (idempotent, multi-cpu safe)
#[inline]
fn increment_jiffies() {
    let now = read_time();
    // The grid origin is the period's multiple at or before the time of
    // the first call, so that a jiffy ends where a tick is armed for
    // (timer::jiffy_grid_origin; the x86_64 twin has the measured cost
    // of the bare first-call time).
    if JIFFIES_BASE.load(Ordering::Acquire) == 0 {
        JIFFIES_BASE
            .compare_exchange(
                0,
                crate::timer::jiffy_grid_origin(now, ticks_per_period()),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .ok();
    }
    let base = JIFFIES_BASE.load(Ordering::Acquire);
    let nominal = now.saturating_sub(base) / ticks_per_period();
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
#[inline]
pub const fn jiffies_to_msecs(jiffies: u64) -> u64 {
    jiffies * 1000 / HZ
}

/// Convert milliseconds to jiffies
#[inline]
pub const fn msecs_to_jiffies(msecs: u64) -> u64 {
    msecs * HZ / 1000
}

/// Read current time (CNTVCT_EL0 virtual counter)
#[inline]
pub fn read_time() -> u64 {
    crate::arch::cpu::read_counter()
}

/// High-resolution nanoseconds since boot (u128 intermediate — see the
/// riscv64 twin's overflow note)
#[inline]
pub fn monotonic_ns_since_boot() -> u64 {
    let freq = clock_freq() as u128;
    ((read_time() as u128) * 1_000_000_000u128 / freq) as u64
}


/// Set next timer interrupt, aligned to the NOMINAL tick grid but never
/// later than the earliest high-resolution deadline (riscv64 twin logic)
pub fn set_next_trigger() {
    set_next_trigger_at(read_time());
}

/// `set_next_trigger` with the clock reading taken beforehand. The tick
/// code of timer/nohz.rs, compiled on every architecture, arms the clock
/// in this form; this hart's interrupt re-arms at the start of its
/// handler, from a reading of its own.
pub fn set_next_trigger_at(now: u64) {
    let current = read_time();
    let tpp = ticks_per_period();
    let mut deadline = (now / tpp + 1) * tpp;
    let hres = crate::timer::hres_next_deadline();
    if hres < deadline {
        deadline = hres.max(current + 1);
    }
    set_timer(deadline);
}

/// Re-arm this cpu's timer to min(next grid tick, earliest hres deadline)
pub fn rearm_for_hres() {
    set_next_trigger();
}

/// Clock interrupt handler (called from the EL1 IRQ trap path)
pub fn timer_interrupt_handler() {
    // 1. Update jiffies counter
    increment_jiffies();

    // 1.5 vDSO time-data page refresh
    crate::mm::vdso::vdso_data_tick();

    // 2. Raise Timer softirq for TCP timer processing (gated on table
    //    occupancy — see the riscv64 twin / sc184)
    if crate::net::tcp::get_tcp_socket_table().count() > 0 {
        crate::interrupt::softirq::raise_softirq_irqoff(
            crate::interrupt::softirq::SoftirqIndex::Timer as usize,
        );
    }

    // 2.4 RT-2X item 4 (paired-test queue): expire due high-resolution
    //     timers at the TOP of the IRQ — the reference's
    //     hrtimer_interrupt shape (the x86_64 twin carries the measured
    //     story; run/RT-2X.md).
    crate::timer::expire_hres_inline();

    // 2.5 Raise Hrtimer softirq when work is pending
    if crate::timer::timer_softirq_work_pending() {
        crate::interrupt::softirq::raise_softirq_irqoff(
            crate::interrupt::softirq::SoftirqIndex::Hrtimer as usize,
        );
    }
}

pub fn set_timer(deadline: u64) {
    crate::drivers::edges::aarch64_timer_arm(deadline)
}
