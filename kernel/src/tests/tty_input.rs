//! Canonical-mode input ring of the tty line discipline (fs::tty::TtyInput):
//! line terminators, the VEOF terminator, ring reuse and flushing.
//!
//! The expectations follow the reference's n_tty: every terminator ('\n',
//! VEOL, VEOF) is a queued, marked line end; a read returns at most one
//! line; the VEOF terminator is not copied and yields a read of 0 when
//! nothing precedes it on the line.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use super::{test_fail, test_group_start};
use crate::fs::tty::{TtyInput, EOF_TERM};

/// Queue `s` as one canonical line: the bytes before a trailing '\n' as
/// data, that '\n' as the line terminator.
fn feed_line(inp: &mut TtyInput, s: &[u8]) -> bool {
    let (body, nl) = match s.split_last() {
        Some((b'\n', rest)) => (rest, true),
        _ => (s, false),
    };
    for &c in body {
        if !inp.push(c) {
            return false;
        }
    }
    if nl {
        inp.push_terminator(b'\n')
    } else {
        true
    }
}

/// One canonical read into a 256-byte buffer.
fn read_line(inp: &mut TtyInput) -> (Vec<u8>, bool) {
    let mut buf = [0u8; 256];
    let (n, eof) = inp.read(&mut buf, true);
    (buf[..n].to_vec(), eof)
}

/// Queue `s` as one line and report a failure instead of aborting the suite
/// when the ring refuses it.
fn line(name: &str, inp: &mut TtyInput, s: &[u8]) {
    if !feed_line(inp, s) {
        test_fail(name, "could not queue the line");
    }
}

fn bytes(inp: &mut TtyInput, s: &[u8]) -> bool {
    for &c in s {
        if !inp.push(c) {
            return false;
        }
    }
    true
}

pub fn test_tty_input() {
    test_group_start("tty_input");

    // 1. A line ends at its '\n', which is returned with the line.
    let mut inp = TtyInput::new();
    line("newline: queue", &mut inp, b"abc\n");
    test_assert_eq!(inp.readable_len(), 4, "newline: readable length includes the terminator");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"abc\n" && !eof, "newline: read returns the line including \\n");
    test_assert_eq!(inp.readable_len(), 0, "newline: line consumed");

    // 2. Several lines queued: one line per read.
    line("lines: queue one", &mut inp, b"one\n");
    line("lines: queue two", &mut inp, b"two\n");
    let (got, _) = read_line(&mut inp);
    test_assert!(got == b"one\n", "lines: first read gets the first line only");
    let (got, _) = read_line(&mut inp);
    test_assert!(got == b"two\n", "lines: second read gets the second line");

    // 3. VEOF on an empty line: a read of 0, exactly once.
    inp.push_terminator(EOF_TERM);
    test_assert_eq!(inp.readable_len(), 1, "eof: the terminator is readable input (poll wakes the reader)");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got.is_empty() && eof, "eof: bare VEOF reads as 0");
    test_assert_eq!(inp.readable_len(), 0, "eof: terminator consumed with the read");

    // 4. VEOF after data: the data is delivered without the terminator,
    //    and the following read is not an EOF.
    bytes(&mut inp, b"partial");
    inp.push_terminator(EOF_TERM);
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"partial" && !eof, "eof: VEOF delivers the pending line, no terminator byte");
    let (n, eof) = inp.read(&mut [0u8; 8], true);
    test_assert!(n == 0 && !eof, "eof: nothing left after the line, no EOF");

    // 5. VEOF followed by more input in the same burst: the EOF keeps its
    //    place, the later input stays for the next reader.
    inp.push_terminator(EOF_TERM);
    line("eof order: queue next line", &mut inp, b"next\n");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got.is_empty() && eof, "eof order: read 1 is the EOF");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"next\n" && !eof, "eof order: read 2 is the line typed after ^D");

    // 6. Data, VEOF, data: line, then EOF, then line.
    bytes(&mut inp, b"a");
    inp.push_terminator(EOF_TERM);
    inp.push_terminator(EOF_TERM);
    line("eof order: queue b", &mut inp, b"b\n");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"a" && !eof, "eof order: line before the first ^D");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got.is_empty() && eof, "eof order: bare ^D between the lines");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"b\n" && !eof, "eof order: line after the last ^D");

    // 7. A NUL typed as data is an ordinary byte; only the marked
    //    terminator slot means EOF.
    line("nul data: queue", &mut inp, b"a\0b\n");
    let (got, eof) = read_line(&mut inp);
    test_assert!(got == b"a\0b\n" && !eof, "nul data: NUL inside a line is data");

    // 8. Uncommitted input (no terminator yet) is not readable; ERASE and
    //    VKILL only retract that tail.
    bytes(&mut inp, b"edit");
    test_assert_eq!(inp.readable_len(), 0, "edit: uncommitted bytes are not readable");
    test_assert!(inp.erase_last(), "edit: ERASE retracts one byte");
    inp.kill_line();
    line("edit: queue x", &mut inp, b"x\n");
    let (got, _) = read_line(&mut inp);
    test_assert!(got == b"x\n", "edit: retracted bytes are gone");

    // 9. A buffer shorter than the line returns its leading bytes.
    line("short buffer: queue", &mut inp, b"abc\n");
    let mut two = [0u8; 2];
    let (n2, _) = inp.read(&mut two, true);
    let got = two[..n2].to_vec();
    test_assert!(got == b"ab", "short buffer: leading bytes");
    let (got, _) = read_line(&mut inp);
    test_assert!(got == b"c\n", "short buffer: rest of the same line");

    // 10. Raw mode: bytes are readable as they are committed, terminator
    //     marks are ignored.
    bytes(&mut inp, b"p\nq");
    inp.commit();
    let (n, eof) = inp.read(&mut [0u8; 8], false);
    test_assert!(n == 3 && !eof, "raw mode: all committed bytes in one read, no line split");

    // 11. Flush drops pending input and its marks; the next line is intact.
    line("flush: queue", &mut inp, b"gone\n");
    inp.flush();
    test_assert_eq!(inp.readable_len(), 0, "flush: nothing readable afterwards");
    line("flush: queue kept", &mut inp, b"kept\n");
    let (got, _) = read_line(&mut inp);
    test_assert!(got == b"kept\n", "flush: later lines are unaffected");

    // 12. Ring reuse: a terminator mark must not survive the reuse of its
    //     slot by ordinary data. Push the ring well past one turn with
    //     64-byte lines, reading each, then a line longer than any earlier
    //     line in the same slots.
    let mut inp = TtyInput::new();
    let mut line64 = [b'x'; 64];
    line64[63] = b'\n';
    let mut all_ok = true;
    for _ in 0..200 {
        all_ok &= feed_line(&mut inp, &line64);
        let (got, _) = read_line(&mut inp);
        all_ok &= got.len() == 64;
    }
    test_assert!(all_ok, "ring reuse: 200 turns of 64-byte lines read back whole");
    let mut long201 = [b'y'; 201];
    long201[200] = b'\n';
    line("ring reuse: queue", &mut inp, &long201);
    let (got, _) = read_line(&mut inp);
    test_assert!(got.len() == 201 && got[200] == b'\n', "ring reuse: no stale terminator inside a long line");

    // 13. Capacity: exactly TTY_INPUT_BUF bytes fit (the counters are
    //     absolute, so a full ring is full, not ambiguous with empty); the
    //     next byte and the next terminator are refused until a read frees
    //     the slots.
    let mut inp = TtyInput::new();
    let full = [b'z'; 4096];
    test_assert!(bytes(&mut inp, &full), "capacity: 4096 bytes are stored");
    test_assert!(!inp.push(b'z'), "capacity: byte 4097 is refused");
    test_assert!(!inp.push_terminator(EOF_TERM), "capacity: terminator on a full ring is refused");
    inp.commit();
    let mut big = [0u8; 4096];
    let (n, _) = inp.read(&mut big, true);
    test_assert_eq!(n, 4096, "capacity: the stored bytes read back");
    test_assert!(inp.push_terminator(EOF_TERM), "capacity: room again after the read");
    let (n, eof) = inp.read(&mut big, true);
    test_assert!(n == 0 && eof, "capacity: the terminator queued after the read reads as EOF");

    test_println!("test: tty_input: done");
}
