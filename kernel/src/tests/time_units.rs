//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The nanosecond ↔ nominal-tick conversions of the timer module
//! (`timer::ns_to_ticks`, `timer::ns_to_ticks_ceil` and
//! `timer::ticks_to_ns`, tests/time_units.rs).
//!
//! Both products used to be formed in 64 bits, where they saturate
//! after 1844.674 s: a nanosecond count once it passes
//! `u64::MAX / TIMER_CLOCK_FREQ_HZ` = 1_844_674_407_370, a tick count
//! once it passes `u64::MAX / 1_000_000_000` = 18_446_744_073. On
//! 2026-12-07 an Ubuntu 24.04 guest that had been up for ten hours
//! fired every POSIX timer the moment it was armed: `timeout 5 sleep 1`
//! exited 124 after one millisecond, and `timer_gettime` reported the
//! same 1045.6 s remaining for an absolute target of 2000 s as for one
//! of 3600 s. The other direction froze the lockup detectors' clocks:
//! from half an hour after boot every elapsed window read zero.

#![forbid(unsafe_code)]

use super::test_group_start;
use crate::timer::{ns_to_ticks, ns_to_ticks_ceil, ticks_to_ns};

const FREQ: u64 = crate::config::TIMER_CLOCK_FREQ_HZ;

/// The largest nanosecond count whose product with the tick rate still
/// fits in 64 bits.
const LAST_FITTING_NS: u64 = u64::MAX / FREQ;

/// The tick count the saturated 64-bit product used to produce, rounded
/// up: `u64::MAX / 1_000_000_000` plus one tick.
const OLD_SATURATED_TICKS: u64 = u64::MAX / 1_000_000_000 + 1;

/// The largest tick count whose product with 1e9 fits in 64 bits.
const LAST_FITTING_TICKS: u64 = u64::MAX / 1_000_000_000;

/// The nanosecond value the saturated 64-bit product used to produce
/// (`u64::MAX / TIMER_CLOCK_FREQ_HZ`): 1844.674 s.
const OLD_SATURATED_NS: u64 = u64::MAX / FREQ;

pub fn test_time_unit_conversions() {
    test_group_start("time: nanoseconds to ticks");

    // --- ordinary values ---
    crate::test_assert_eq!(ns_to_ticks(0), 0, "zero nanoseconds is zero ticks");
    crate::test_assert_eq!(
        ns_to_ticks(1_000_000_000),
        10_000_000,
        "one second is 10,000,000 ticks"
    );
    crate::test_assert_eq!(ns_to_ticks(1_500_000_001), 15_000_000, "a partial tick is truncated");
    crate::test_assert_eq!(ns_to_ticks_ceil(1_500_000_001), 15_000_001, "a partial tick rounds up");
    crate::test_assert_eq!(
        ns_to_ticks_ceil(1_500_000_000),
        15_000_000,
        "a whole tick is unchanged by the rounding up"
    );

    // --- the condition of the bug: the 64-bit product does saturate ---
    crate::test_assert!(
        3_600_000_000_000u64.saturating_mul(FREQ) == u64::MAX,
        "the 64-bit product of one hour saturates (the overflow this test guards)"
    );
    crate::test_assert!(
        LAST_FITTING_NS == 1_844_674_407_370,
        "the last nanosecond count a 64-bit product can hold is 1844.674 s"
    );

    // --- around that point ---
    crate::test_assert_eq!(
        ns_to_ticks(LAST_FITTING_NS),
        18_446_744_073,
        "the last count that fits converts exactly (truncated)"
    );
    crate::test_assert_eq!(
        ns_to_ticks_ceil(LAST_FITTING_NS),
        18_446_744_074,
        "the last count that fits converts exactly (rounded up)"
    );
    crate::test_assert_eq!(
        ns_to_ticks(LAST_FITTING_NS + 1),
        18_446_744_073,
        "one nanosecond past the fit point keeps counting (truncated)"
    );
    crate::test_assert_eq!(
        ns_to_ticks(LAST_FITTING_NS + 100),
        18_446_744_074,
        "one tick past the fit point has advanced by one tick"
    );

    // --- the values that used to collapse onto 1844.674 s ---
    crate::test_assert_eq!(
        ns_to_ticks_ceil(3_600_000_000_000),
        36_000_000_000,
        "one hour is 3600 s of ticks, not the old 1844.674 s deadline"
    );
    crate::test_assert_eq!(
        ns_to_ticks_ceil(2_000_000_000_000),
        20_000_000_000,
        "2000 s is 2000 s of ticks"
    );
    crate::test_assert_eq!(
        ns_to_ticks(36_000_000_000_000),
        360_000_000_000,
        "a relative sleep of ten hours is ten hours of ticks"
    );
    crate::test_assert_eq!(
        ns_to_ticks_ceil(36_000_000_000_000),
        360_000_000_000,
        "an absolute target ten hours ahead is ten hours of ticks"
    );
    crate::test_assert!(
        ns_to_ticks_ceil(3_600_000_000_000) != OLD_SATURATED_TICKS
            && ns_to_ticks_ceil(2_000_000_000_000) != OLD_SATURATED_TICKS,
        "two different targets no longer share one deadline"
    );
    crate::test_assert_eq!(
        ns_to_ticks(3_155_760_000_000_000_000),
        31_557_600_000_000_000,
        "a hundred years converts exactly"
    );

    // --- the ends of the domain ---
    crate::test_assert_eq!(ns_to_ticks(u64::MAX), u64::MAX / 100, "the largest count is truncated, not clamped");
    crate::test_assert_eq!(ns_to_ticks_ceil(u64::MAX), u64::MAX / 100 + 1, "the largest count rounds up, not clamped");
}

pub fn test_ticks_to_nanoseconds() {
    test_group_start("time: ticks to nanoseconds");

    // --- ordinary values ---
    crate::test_assert_eq!(ticks_to_ns(0), 0, "zero ticks is zero nanoseconds");
    crate::test_assert_eq!(ticks_to_ns(10_000_000), 1_000_000_000, "one second is 1e9 nanoseconds");
    crate::test_assert_eq!(ticks_to_ns(10_000_001), 1_000_000_100, "one tick is 100 nanoseconds");

    // --- the condition of the bug: the 64-bit product saturates one tick
    // past the last fitting count ---
    crate::test_assert!(
        LAST_FITTING_TICKS.checked_mul(1_000_000_000).is_some(),
        "the last tick count a 64-bit product can hold still fits (1844.674 s)"
    );
    crate::test_assert!(
        (LAST_FITTING_TICKS + 1).checked_mul(1_000_000_000).is_none(),
        "one tick more does not fit (the overflow this test guards)"
    );

    // --- around that point ---
    crate::test_assert_eq!(
        ticks_to_ns(LAST_FITTING_TICKS),
        LAST_FITTING_TICKS * 100,
        "the last tick count that fits converts exactly"
    );
    crate::test_assert_eq!(
        ticks_to_ns(LAST_FITTING_TICKS + 1),
        (LAST_FITTING_TICKS + 1) * 100,
        "one tick past the fit point has advanced by 100 ns"
    );
    crate::test_assert_eq!(
        ticks_to_ns(LAST_FITTING_TICKS + 1) - ticks_to_ns(LAST_FITTING_TICKS),
        100,
        "the clock still moves one tick past the fit point"
    );

    // --- the values that used to freeze at 1844.674 s ---
    crate::test_assert_eq!(
        ticks_to_ns(36_000_000_000),
        3_600_000_000_000,
        "one hour is 3600 s of nanoseconds, not the old 1844.674 s"
    );
    crate::test_assert!(
        ticks_to_ns(36_000_000_000) != OLD_SATURATED_NS,
        "an hour of ticks no longer reads as the old saturated value"
    );
    crate::test_assert_eq!(
        ticks_to_ns(20_000_000_000) - ticks_to_ns(19_000_000_000),
        100_000_000_000,
        "a window from 1900 s to 2000 s of uptime is 100 s (a lockup detector's elapsed time)"
    );
    crate::test_assert_eq!(
        ticks_to_ns(360_000_000_000),
        36_000_000_000_000,
        "ten hours is ten hours of nanoseconds"
    );
    crate::test_assert_eq!(
        ticks_to_ns(31_557_600_000_000_000),
        3_155_760_000_000_000_000,
        "a hundred years converts exactly"
    );

    // --- the ends of the domain: exact to u64::MAX / 100, clamped past it ---
    crate::test_assert_eq!(
        ticks_to_ns(u64::MAX / 100),
        (u64::MAX / 100) * 100,
        "the largest tick count that fits converts exactly"
    );
    crate::test_assert_eq!(ticks_to_ns(u64::MAX / 100 + 1), u64::MAX, "past it the result is clamped");
    crate::test_assert_eq!(ticks_to_ns(u64::MAX), u64::MAX, "the largest tick count is clamped, not wrapped");
    crate::test_assert!(
        ticks_to_ns(u64::MAX) >= ticks_to_ns(u64::MAX / 100),
        "the conversion never runs backwards"
    );
}
