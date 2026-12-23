//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The jiffy grid and the tick grid of the x86_64 timer (tests/tick_rearm.rs):
//! a jiffy ends where a tick is armed for, and the interrupt's exit
//! arms the clock for the point after its own time.
//!
//! The x86_64 timer interrupt derives jiffies from the clock at its
//! entry and runs the tick's duty only when they advanced. The tick
//! grid lies on the period's multiples of the clock; the jiffy grid
//! used to start at the bare time of the first call, the two were
//! apart by that call's offset into its period, and a tick whose
//! handler read the clock before the jiffy boundary saw the old jiffy:
//! no jiffy timer of that tick expired before the next one (43 of the
//! 345 ticks of one boot, 2026-12-23). Both grids now start at
//! `timer::jiffy_grid_origin`.
//!
//! The exit's re-arm names the grid point after the interrupt's own
//! time (`timer::note_timer_irq_entry`), as the reference's
//! `tick_nohz_handler` forwards its tick: an interrupt delivered a
//! little before its point gets that point again, one whose handler
//! overran the next point gets that one at once.
//!
//! Registered on x86_64 only: the tick grid helper lives in the x86_64
//! timer driver. The riscv64 and aarch64 timers share the origin rule
//! and re-arm from the clock at the start of their handler.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

pub fn test_tick_rearm() {
    crate::tests::test_group_start("timer: the jiffy grid, the tick grid and the re-arm");

    use crate::drivers::timer::x86_64::next_grid_after;
    use crate::timer::jiffy_grid_origin;
    let period = crate::config::TIMER_CLOCK_FREQ_HZ as u64 / crate::config::KERNEL_HZ as u64;

    // The origin: on the period's multiples, not after the first call,
    // and not behind it by more than a period.
    let mut good = true;
    for first in [period, period + period / 3, 157 * period + 30_000, 1_234_567 * period + period - 1] {
        let origin = jiffy_grid_origin(first, period);
        good &= origin % period == 0;
        good &= origin <= first;
        good &= first - origin < period;
    }
    // Inside the period at the clock's zero there is no origin yet
    // (0 keeps the "not established" mark of the drivers).
    good &= jiffy_grid_origin(period - 1, period) == 0;
    good &= jiffy_grid_origin(0, period) == 0;
    if good {
        crate::tests::test_pass("the origin of the jiffy grid is a multiple of the period");
    } else {
        crate::tests::test_fail(
            "the origin of the jiffy grid is a multiple of the period",
            "an origin off the period's multiples, or not the one before the first call",
        );
    }

    // A jiffy ends where a tick is armed for: from any moment inside
    // jiffy m the handler derives m, and the grid point ahead is the
    // start of jiffy m + 1. So the tick at that point is the first that
    // sees the next jiffy, and no tick ends without advancing.
    let mut good = true;
    let origin = jiffy_grid_origin(157 * period + 30_000, period);
    for m in [0u64, 1, 5, 1000, 1_000_000] {
        let end = origin + (m + 1) * period;
        for t in [end - period, end - period / 2, end - 1] {
            good &= (t - origin) / period == m;
            good &= next_grid_after(t) == end;
        }
        good &= (end - origin) / period == m + 1;
        good &= next_grid_after(end) == end + period;
    }
    if good {
        crate::tests::test_pass("a jiffy ends at the grid point a tick is armed for");
    } else {
        crate::tests::test_fail(
            "a jiffy ends at the grid point a tick is armed for",
            "a tick's grid point and the jiffy boundary came apart",
        );
    }

    // The re-arm: the grid point after the interrupt's own time. One
    // delivered before its point, by a tick's last count, gets that
    // point again, never the one after it.
    let mut good = true;
    for k in [1u64, 7, 1000, 123_456] {
        let point = k * period;
        good &= next_grid_after(point - 1) == point;
        good &= next_grid_after(point - period / 2) == point;
        // Delivered at it or inside the period it starts: the next one.
        good &= next_grid_after(point) == point + period;
        good &= next_grid_after(point + period / 2) == point + period;
        good &= next_grid_after(point + period - 1) == point + period;
    }
    if good {
        crate::tests::test_pass("the grid point after the interrupt's time");
    } else {
        crate::tests::test_fail(
            "the grid point after the interrupt's time",
            "a time before a grid point did not map to that point",
        );
    }

    // The note the exit reads: written by the interrupt on its CPU, read
    // back once there; the next reader (another interrupt's exit) finds
    // none and reads the clock itself.
    let noted = 7 * period - 1;
    crate::timer::note_timer_irq_entry(noted);
    let taken = crate::timer::take_timer_irq_entry();
    let again = crate::timer::take_timer_irq_entry();
    if taken == noted && again == 0 {
        crate::tests::test_pass("the interrupt's time is noted and taken once");
    } else {
        crate::tests::test_fail(
            "the interrupt's time is noted and taken once",
            "the note did not come back, or came back twice",
        );
    }
}
