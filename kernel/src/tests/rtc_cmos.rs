//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The CMOS RTC's time reader of x86_64 (`drivers::rtc::cmos`,
//! tests/rtc_cmos.rs): what a reading means — BCD, the century register,
//! the two-digit year, a calendar date turned into seconds, which times
//! count as valid — and one reading from the chip of this machine.
//!
//! Until 2026-12-08 x86_64 read no RTC at all. An Ubuntu 24.04 guest
//! began at the epoch, its service manager pinned the clock to the image's
//! build date, and the guest ran its whole life 56 days behind its host.

#![forbid(unsafe_code)]

use alloc::format;

use super::test_group_start;
use crate::drivers::rtc::cmos::{
    bcd2bin, decode_raw_time, is_leap_year, mc146818_get_time, mktime64, rtc_month_days,
    rtc_tm_to_time64, rtc_valid_tm, RawTime, RtcTime,
};

/// A broken-down time in calendar terms: a four-digit year, a month 1–12.
fn tm(year: i32, mon: i32, mday: i32, hour: i32, min: i32, sec: i32) -> RtcTime {
    RtcTime {
        tm_year: year - 1900,
        tm_mon: mon - 1,
        tm_mday: mday,
        tm_hour: hour,
        tm_min: min,
        tm_sec: sec,
    }
}

/// The reading of 2026-12-08 01:41:13 as the chip of a q35 machine holds
/// it: status register B = 0x02 (BCD, 24-hour), the century register 0x20.
const READ_2026_12_08: RawTime = RawTime {
    sec: 0x13,
    min: 0x41,
    hour: 0x01,
    mday: 0x08,
    mon: 0x12,
    year: 0x26,
    century: 0x20,
    ctrl: 0x02,
};

pub fn test_rtc_cmos() {
    test_group_start("rtc: what a CMOS reading means");

    // --- BCD ---
    crate::test_assert_eq!(bcd2bin(0x00), 0, "BCD 0x00 is 0");
    crate::test_assert_eq!(bcd2bin(0x09), 9, "BCD 0x09 is 9");
    crate::test_assert_eq!(bcd2bin(0x10), 10, "BCD 0x10 is 10");
    crate::test_assert_eq!(bcd2bin(0x26), 26, "BCD 0x26 is 26");
    crate::test_assert_eq!(bcd2bin(0x59), 59, "BCD 0x59 is 59");
    crate::test_assert_eq!(bcd2bin(0x20), 20, "BCD 0x20 is 20");

    // --- leap years and the length of a month ---
    crate::test_assert!(is_leap_year(1972), "1972 is a leap year");
    crate::test_assert!(!is_leap_year(1900), "1900 is not a leap year");
    crate::test_assert!(is_leap_year(2000), "2000 is a leap year");
    crate::test_assert!(is_leap_year(2024), "2024 is a leap year");
    crate::test_assert!(!is_leap_year(2026), "2026 is not a leap year");
    crate::test_assert!(!is_leap_year(2100), "2100 is not a leap year");
    crate::test_assert_eq!(rtc_month_days(1, 2024), 29, "February 2024 has 29 days");
    crate::test_assert_eq!(rtc_month_days(1, 2026), 28, "February 2026 has 28 days");
    crate::test_assert_eq!(rtc_month_days(1, 2000), 29, "February 2000 has 29 days");
    crate::test_assert_eq!(rtc_month_days(1, 1900), 28, "February 1900 has 28 days");
    crate::test_assert_eq!(rtc_month_days(3, 2026), 30, "April has 30 days");
    crate::test_assert_eq!(rtc_month_days(11, 2026), 31, "December has 31 days");

    // --- a calendar date to seconds ---
    crate::test_assert_eq!(mktime64(1970, 1, 1, 0, 0, 0), 0, "1970-01-01 00:00:00 is the epoch");
    crate::test_assert_eq!(
        mktime64(1970, 3, 1, 0, 0, 0),
        5_097_600,
        "March 1970 begins 5097600 s after the epoch (January and February count 59 days)"
    );
    crate::test_assert_eq!(
        mktime64(1972, 2, 29, 0, 0, 0),
        68_169_600,
        "1972-02-29 00:00:00 is 68169600"
    );
    crate::test_assert_eq!(
        mktime64(1999, 12, 31, 23, 59, 59),
        946_684_799,
        "the last second of 1999 is 946684799"
    );
    crate::test_assert_eq!(
        mktime64(2000, 2, 29, 12, 0, 0),
        951_825_600,
        "2000-02-29 12:00:00 is 951825600"
    );
    crate::test_assert_eq!(
        mktime64(2026, 12, 8, 1, 41, 13),
        1_796_694_073,
        "2026-12-08 01:41:13 is 1796694073"
    );
    crate::test_assert_eq!(
        mktime64(2100, 3, 1, 0, 0, 0),
        4_107_542_400,
        "2100-03-01 00:00:00 is 4107542400 (2100 is not a leap year)"
    );

    // --- a reading: BCD, the century register, the two-digit year ---
    let t = decode_raw_time(&READ_2026_12_08);
    crate::test_assert_eq!(
        t,
        tm(2026, 12, 8, 1, 41, 13),
        "a BCD reading with the century 20 decodes to its date"
    );
    crate::test_assert_eq!(
        rtc_tm_to_time64(&t),
        1_796_694_073,
        "that reading is 1796694073 seconds since the epoch"
    );

    let no_century = |year: u8| RawTime {
        century: 0,
        year,
        ..READ_2026_12_08
    };
    crate::test_assert_eq!(
        decode_raw_time(&no_century(0x26)).tm_year,
        126,
        "without a century register the year 26 is 2026"
    );
    crate::test_assert_eq!(
        decode_raw_time(&no_century(0x70)).tm_year,
        70,
        "without a century register the year 70 is 1970"
    );
    crate::test_assert_eq!(
        decode_raw_time(&no_century(0x69)).tm_year,
        169,
        "without a century register the year 69 is 2069"
    );
    crate::test_assert_eq!(
        decode_raw_time(&no_century(0x00)).tm_year,
        100,
        "without a century register the year 00 is 2000"
    );
    let century = |century: u8| RawTime {
        century,
        ..READ_2026_12_08
    };
    crate::test_assert_eq!(
        decode_raw_time(&century(0x21)).tm_year,
        226,
        "the century register 21 moves the same two-digit year to 2126"
    );
    crate::test_assert_eq!(
        decode_raw_time(&RawTime {
            year: 0x00,
            ..century(0x21)
        })
        .tm_year,
        200,
        "the year 00 with the century 21 is 2100"
    );
    crate::test_assert_eq!(
        decode_raw_time(&century(0x19)).tm_year,
        126,
        "a century register of 19 or less is not added (the two-digit year stands)"
    );

    let binary = RawTime {
        sec: 13,
        min: 41,
        hour: 1,
        mday: 8,
        mon: 12,
        year: 26,
        century: 20,
        // status register B: binary mode
        ctrl: 0x02 | 0x04,
    };
    crate::test_assert_eq!(
        decode_raw_time(&binary),
        tm(2026, 12, 8, 1, 41, 13),
        "status register B's binary bit: the registers are taken as they are"
    );

    // --- which times are valid ---
    crate::test_assert!(rtc_valid_tm(&tm(2026, 12, 8, 1, 41, 13)), "an ordinary time is valid");
    crate::test_assert!(rtc_valid_tm(&tm(1970, 1, 1, 0, 0, 0)), "the epoch itself is valid");
    crate::test_assert!(!rtc_valid_tm(&tm(1969, 12, 31, 23, 59, 59)), "1969 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 13, 1, 0, 0, 0)), "month 13 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 0, 10, 0, 0, 0)), "month 0 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 12, 0, 0, 0, 0)), "day 0 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 12, 32, 0, 0, 0)), "December 32 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 2, 29, 0, 0, 0)), "February 29 of 2026 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2100, 2, 29, 0, 0, 0)), "February 29 of 2100 is not valid");
    crate::test_assert!(rtc_valid_tm(&tm(2024, 2, 29, 12, 0, 0)), "February 29 of 2024 is valid");
    crate::test_assert!(rtc_valid_tm(&tm(2000, 2, 29, 12, 0, 0)), "February 29 of 2000 is valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 4, 31, 0, 0, 0)), "April 31 is not valid");
    crate::test_assert!(rtc_valid_tm(&tm(2026, 4, 30, 23, 59, 59)), "April 30 at the last second is valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 12, 8, 24, 0, 0)), "hour 24 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 12, 8, 12, 60, 0)), "minute 60 is not valid");
    crate::test_assert!(!rtc_valid_tm(&tm(2026, 12, 8, 12, 0, 60)), "second 60 is not valid");

    let unset = RtcTime {
        tm_year: 0,
        tm_mon: 0,
        tm_mday: 0,
        tm_hour: 0,
        tm_min: 0,
        tm_sec: 0,
    };
    crate::test_assert!(
        !rtc_valid_tm(&unset),
        "a zeroed reading (a chip that was never set) is not valid"
    );

    // --- this machine's chip ---
    test_group_start("rtc: the CMOS RTC of this machine");

    // The firmware's FADT names the century register: 0x32 on a q35
    // machine, where it reads 0x20.
    crate::test_assert_eq!(
        crate::drivers::intc::apic::find_fadt_century(),
        Some(0x32),
        "the FADT names CMOS register 0x32 as the century register"
    );

    // No time budget, no reading.
    crate::test_assert!(
        mc146818_get_time(0).is_none(),
        "a reading with no time budget is not taken (ETIMEDOUT in the reference)"
    );

    let Some(first) = mc146818_get_time(1000) else {
        crate::tests::test_fail("the chip is read within a second", "mc146818_get_time returned None");
        return;
    };
    crate::test_assert!(
        rtc_valid_tm(&first),
        "the chip's reading is a valid time (year from 1970, a real date, each field in range)"
    );
    let first_secs = rtc_tm_to_time64(&first);
    // 2020-01-01 and 2100-01-01.
    crate::test_assert!(
        (1_577_836_800..4_102_444_800).contains(&first_secs),
        "the chip's time is a plausible date"
    );

    // The system clock was armed from this chip when this kernel booted
    // (drivers::rtc::rtc_init_wall_clock): the wall clock is the chip's
    // time, not the epoch. Before the fix the wall clock read the uptime.
    //
    // To the whole second, on either side. The boot read gives a whole
    // second and is taken at some point within that second, so the system
    // clock stands up to one second before or after the chip, by where in
    // its second each of the two reads fell.
    let wall = crate::drivers::rtc::wall_secs() as i64;
    let apart = wall - first_secs;
    crate::test_assert!(
        (-1..=1).contains(&apart),
        &format!(
            "the system clock is the chip's time to the whole second (chip {first_secs}, system clock {wall}, {apart} s apart)"
        ),
        &format!("chip {first_secs}, system clock {wall}: {apart} s apart")
    );

    let second = mc146818_get_time(1000).unwrap_or(first);
    let second_secs = rtc_tm_to_time64(&second);
    crate::test_assert!(
        second_secs >= first_secs && second_secs <= first_secs + 2,
        "a second reading does not go backwards"
    );
}
