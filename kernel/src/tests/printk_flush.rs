//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The persistent log's flush staging (tests/printk_flush.rs): what the
//! klogd flush copies out of the ring — the records of a sequence
//! window, each rendered as the console shows it.

use alloc::vec::Vec;

use crate::printk::{
    collect_lines, copy_record_raw, print_prefix, ring_next_seq, test_store_record, RawRecord,
    PRINTK_PREFIX_MAX,
};

/// The record as the console shows it, rendered independently of
/// `for_each_prefixed_line`: the prefix before every line, the lines
/// split on the newline separators, the record's ONE trailing newline
/// not producing a line of its own.
fn render_reference(raw: &RawRecord) -> Vec<u8> {
    let mut buf = [0u8; PRINTK_PREFIX_MAX];
    let plen = print_prefix(&mut buf, raw.level, false, raw.timestamp, raw.caller_id);
    let prefix = &buf[..plen];
    let text = &raw.text[..raw.len];
    let text = match text.split_last() {
        Some((&b'\n', head)) => head,
        _ => text,
    };
    let mut out = Vec::new();
    for line in text.split(|&b| b == b'\n') {
        out.extend_from_slice(prefix);
        out.extend_from_slice(line);
        out.push(b'\n');
    }
    out
}

/// The first sequence in `range` whose record text starts with `needle`.
fn find_record(range: core::ops::Range<u64>, needle: &[u8]) -> Option<u64> {
    let mut raw = RawRecord::EMPTY;
    range
        .into_iter()
        .find(|&seq| copy_record_raw(seq, &mut raw) && raw.text[..raw.len].starts_with(needle))
}

/// Copy record `seq` out of the ring, if it is still published.
fn record(seq: u64) -> Option<RawRecord> {
    let mut raw = RawRecord::EMPTY;
    copy_record_raw(seq, &mut raw).then_some(raw)
}

pub fn test_printk_flush() {
    crate::tests::test_group_start("printk: persistent log staging");

    // ---- a window with no sequence in it yields nothing ----
    let next = ring_next_seq();
    crate::test_assert!(
        collect_lines(next, next).is_empty(),
        "printk flush: an empty window yields no lines"
    );

    // ---- the records of a window, oldest first, each its own rendering ----
    // Three records are stored directly in the ring (no console echo):
    // one line; three lines with the trailing newline; no trailing
    // newline. Other CPUs and interrupt handlers may print in between,
    // so the records are found by text, never by position.
    let first = test_store_record(6, "flush staging: one line");
    test_store_record(6, "flush staging: first of three\nsecond\nthird\n");
    test_store_record(4, "flush staging: no trailing newline");
    let end = ring_next_seq();

    let lines = collect_lines(first, end);
    let mut oldest_first = true;
    let mut inside = true;
    let mut own_rendering = true;
    let mut terminated = true;
    for (i, (seq, line)) in lines.iter().enumerate() {
        inside &= *seq >= first && *seq < end;
        if i > 0 {
            oldest_first &= lines[i - 1].0 < *seq;
        }
        match record(*seq) {
            Some(raw) => own_rendering &= line.as_slice() == render_reference(&raw).as_slice(),
            None => own_rendering = false,
        }
        terminated &= line.ends_with(b"\n");
    }
    crate::test_assert!(inside, "printk flush: every line's sequence is inside the window");
    crate::test_assert!(oldest_first, "printk flush: the lines come oldest first");
    crate::test_assert!(
        own_rendering,
        "printk flush: every line is its record as the console shows it"
    );
    crate::test_assert!(terminated, "printk flush: every line is newline-terminated");

    // ---- one record, one line ----
    let one = find_record(first..end, b"flush staging: one line").expect("one-line record stored");
    let lines = collect_lines(one, one + 1);
    crate::test_assert_eq!(lines.len(), 1, "printk flush: one record gives one line");
    crate::test_assert_eq!(lines[0].0, one, "printk flush: the line carries its sequence");
    crate::test_assert!(
        lines[0].1.ends_with(b" flush staging: one line\n"),
        "printk flush: the text follows the prefix"
    );

    // ---- a multi-line record: the prefix before every line, no extra
    // line for the trailing newline ----
    let multi =
        find_record(first..end, b"flush staging: first of three").expect("multi-line record stored");
    let lines = collect_lines(multi, multi + 1);
    crate::test_assert_eq!(lines.len(), 1, "printk flush: a multi-line record is one entry");
    let line = &lines[0].1;
    let raw = record(multi).expect("multi-line record copies back out");
    let mut buf = [0u8; PRINTK_PREFIX_MAX];
    let plen = print_prefix(&mut buf, raw.level, false, raw.timestamp, raw.caller_id);
    let body = &line[..line.len() - 1]; // drop the final newline: 3 lines stay 3 pieces
    let pieces: Vec<&[u8]> = body.split(|&b| b == b'\n').collect();
    crate::test_assert_eq!(pieces.len(), 3, "printk flush: three lines in the record");
    crate::test_assert!(
        pieces.iter().all(|piece| piece.starts_with(&buf[..plen])),
        "printk flush: every line of the record carries the prefix"
    );
    crate::test_assert!(
        line.ends_with(b"third\n"),
        "printk flush: the trailing newline adds no empty line"
    );

    // ---- a record without a trailing newline still ends as one line ----
    let bare = find_record(first..end, b"flush staging: no trailing newline")
        .expect("record without newline stored");
    let lines = collect_lines(bare, bare + 1);
    crate::test_assert_eq!(lines.len(), 1, "printk flush: the record gives one line");
    crate::test_assert!(
        lines[0].1.ends_with(b" flush staging: no trailing newline\n"),
        "printk flush: the newline is added"
    );

    // ---- the window is closed at the bottom and open at the top ----
    let lo = one.min(multi).min(bare);
    let hi = one.max(multi).max(bare);
    crate::test_assert!(
        collect_lines(lo, hi).iter().all(|(seq, _)| lo <= *seq && *seq < hi),
        "printk flush: a line's sequence stays inside [lo, hi)"
    );
    crate::test_assert!(
        !collect_lines(lo, hi).iter().any(|(seq, _)| *seq == hi),
        "printk flush: the sequence at the upper bound is left out"
    );
    crate::test_assert!(
        !collect_lines(lo + 1, hi + 1).iter().any(|(seq, _)| *seq == lo),
        "printk flush: the sequence below the lower bound is left out"
    );

    // ---- a sequence that is not a published record is skipped ----
    // Far past the write sequence: its slot holds an older record, whose
    // publication marker names a different sequence.
    let far = ring_next_seq() + 1_000_000;
    let mut raw = RawRecord::EMPTY;
    raw.len = 3;
    raw.text[..3].copy_from_slice(b"abc");
    crate::test_assert!(
        !copy_record_raw(far, &mut raw),
        "printk flush: an unpublished sequence is refused"
    );
    crate::test_assert_eq!(
        &raw.text[..raw.len],
        b"abc".as_slice(),
        "printk flush: a refused copy leaves the output untouched"
    );
    crate::test_assert!(
        collect_lines(far, far + 4).is_empty(),
        "printk flush: unpublished sequences yield no lines"
    );
}
