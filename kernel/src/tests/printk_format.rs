//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The kernel log's line format (tests/printk_format.rs): the prefix the
//! reference's printk writes before every line, the way a record splits
//! into lines, and the bool spellings the printk parameters take.

use alloc::vec::Vec;

use crate::printk::{
    copy_prefixed, parse_bool, prefixed_len, print_prefix, set_printk_caller, set_printk_time,
    PRINTK_PREFIX_MAX,
};

const HZ: u64 = crate::config::TIMER_CLOCK_FREQ_HZ;

/// The prefix for one record.
fn prefix(level: u8, syslog: bool, timestamp: u64, caller_id: u32) -> Vec<u8> {
    let mut buf = [0u8; PRINTK_PREFIX_MAX];
    let n = print_prefix(&mut buf, level, syslog, timestamp, caller_id);
    buf[..n].to_vec()
}

/// A record as the syslog readers hand it out.
fn render(prefix: &[u8], text: &[u8]) -> Vec<u8> {
    let mut out = [0u8; 4096];
    let (n, fits) = copy_prefixed(&mut out, prefix, text);
    assert!(fits, "test buffer too small");
    out[..n].to_vec()
}

/// Seconds and microseconds since boot, in timer ticks.
fn at(secs: u64, usecs: u64) -> u64 {
    secs * HZ + usecs * (HZ / 1_000_000)
}

pub fn test_printk_format() {
    crate::tests::test_group_start("printk: line format");
    let saved_time = crate::printk::printk_time();
    let saved_caller = crate::printk::printk_caller();

    // ---- the prefix: the reference's print_time / print_caller ----------
    // print_time and print_caller are concatenated with NO space between
    // them; info_print_prefix adds ONE space after everything it wrote
    // (always, in this kernel: the caller-block code is compiled in, the
    // switch is runtime — the reference's CONFIG_PRINTK_CALLER=y shape).
    // Defaults as in the reference: the timestamp on, no caller block.
    crate::test_assert!(saved_time && !saved_caller, "printk: time on and caller off by default");

    crate::test_assert_eq!(
        prefix(6, false, at(0, 0), 1).as_slice(),
        b"[    0.000000] ".as_slice(),
        "printk: console prefix at boot"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 1).as_slice(),
        b"[    5.123456] ".as_slice(),
        "printk: console prefix is [SSSSS.UUUUUU] and one space"
    );
    crate::test_assert_eq!(
        prefix(4, true, at(5, 123456), 1).as_slice(),
        b"<4>[    5.123456] ".as_slice(),
        "printk: syslog prefix starts with <level>"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(123456, 7), 1).as_slice(),
        b"[123456.000007] ".as_slice(),
        "printk: seconds grow past five digits, microseconds keep six"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(59, 999_999), 0x8000_0000).as_slice(),
        b"[   59.999999] ".as_slice(),
        "printk: the caller block stays off until asked for"
    );

    set_printk_caller(true);
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 1).as_slice(),
        b"[    5.123456][    T1] ".as_slice(),
        "printk: a task prints as T<thread id>"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 0x8000_0000).as_slice(),
        b"[    5.123456][    C0] ".as_slice(),
        "printk: an interrupt prints as C<cpu>"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 0x8000_0003).as_slice(),
        b"[    5.123456][    C3] ".as_slice(),
        "printk: the caller block names the interrupt's cpu"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 1234).as_slice(),
        b"[    5.123456][ T1234] ".as_slice(),
        "printk: the caller block is six wide"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 123456).as_slice(),
        b"[    5.123456][T123456] ".as_slice(),
        "printk: a caller block longer than six wide has no padding"
    );
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 0x7fff_ffff).as_slice(),
        b"[    5.123456][T2147483647] ".as_slice(),
        "printk: the caller block grows for long thread ids"
    );

    set_printk_time(false);
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 1).as_slice(),
        b"[    T1] ".as_slice(),
        "printk: printk.time=0 leaves the caller block alone"
    );
    crate::test_assert_eq!(
        prefix(3, true, at(5, 123456), 1).as_slice(),
        b"<3>[    T1] ".as_slice(),
        "printk: syslog reads carry the caller block too"
    );

    set_printk_caller(false);
    crate::test_assert_eq!(
        prefix(6, false, at(5, 123456), 1).as_slice(),
        b"".as_slice(),
        "printk: both switches off give the bare text"
    );
    crate::test_assert_eq!(
        prefix(6, true, at(5, 123456), 1).as_slice(),
        b"<6> ".as_slice(),
        "printk: a syslog read keeps <level> with no space after it"
    );

    // ---- one record, its lines (the reference's record_print_text) ------
    set_printk_time(true);
    let cases: [(&[u8], &[u8]); 7] = [
        (b"abc\n", b"P abc\n"),
        (b"abc", b"P abc\n"),
        (b"a\nb\n", b"P a\nP b\n"),
        (b"a\n\nb", b"P a\nP \nP b\n"),
        (b"\n", b"P \n"),
        (b"", b"P \n"),
        (b"a\n\n", b"P a\nP \n"),
    ];
    for (text, want) in cases {
        let name = "printk: every line of a record gets the prefix";
        if render(b"P ", text) == want {
            crate::tests::test_pass(name);
        } else {
            crate::tests::test_fail(
                name,
                alloc::format!("{:?} rendered as {:?}", text, render(b"P ", text)).as_str(),
            );
        }
    }

    // A record that does not fit is cut at the end of the buffer.
    let mut small = [0u8; 6];
    let (n, fits) = copy_prefixed(&mut small, b"P ", b"abcdef\n");
    crate::test_assert!(
        !fits && n == 6 && small.as_slice() == b"P abcd".as_slice(),
        "printk: a short buffer cuts the record"
    );

    // The size estimate the readers size their windows with.
    let texts: [&[u8]; 6] = [b"abc\n", b"abc", b"a\n\nb", b"\n", b"", b"x\ny"];
    for text in texts {
        if prefixed_len(2, text) == render(b"P ", text).len() {
            crate::tests::test_pass("printk: prefixed_len matches the rendered length");
        } else {
            crate::tests::test_fail(
                "printk: prefixed_len matches the rendered length",
                alloc::format!("{:?}: {} vs {}", text, prefixed_len(2, text), render(b"P ", text).len()).as_str(),
            );
        }
    }

    // ---- the parameter values (the reference's kstrtobool) --------------
    for word in ["1", "y", "Y", "yes", "ON", "enabled", " 1 "] {
        crate::test_assert!(parse_bool(word) == Some(true), "printk: a bool parameter switches on");
    }
    for word in ["0", "n", "N", "no", "Off", "disabled"] {
        crate::test_assert!(parse_bool(word) == Some(false), "printk: a bool parameter switches off");
    }
    for word in ["", "2", "true", "yes please", "-1"] {
        crate::test_assert!(parse_bool(word).is_none(), "printk: an unknown bool value is rejected");
    }

    set_printk_time(saved_time);
    set_printk_caller(saved_caller);
}
