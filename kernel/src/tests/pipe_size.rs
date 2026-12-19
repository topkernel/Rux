//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Boot-time unit tests of the size a pipe takes (F_SETPIPE_SZ,
//! F_GETPIPE_SZ).
//!
//! A request grants what the reference's round_pipe_size says: a
//! request below one page gets one page, the minimum POSIX requires,
//! the rest is rounded up to a power of two, and a size above 1 << 31
//! is EINVAL. LTP pipe2_04 asks for 0, reads the page size back from
//! the other end of the pipe, and was answered EINVAL.

use super::{test_fail, test_group_start, test_pass};
use crate::errno::constants::EINVAL;
use crate::fs::pipe::{create_pipe, pipe_get_sz, pipe_set_sz, round_pipe_size};

pub fn test_pipe_size() {
    test_group_start("pipe-size");

    // The table alone.
    for (asked, granted) in [
        (0usize, 4096usize),
        (1, 4096),
        (4095, 4096),
        (4096, 4096),
        (4097, 8192),
        (8191, 8192),
        (8192, 8192),
        (9000, 16384),
        (1 << 20, 1 << 20),
        (1 << 31, 1 << 31),
        ((1 << 31) + 1, 0),
        (usize::MAX, 0),
    ] {
        let got = round_pipe_size(asked);
        if got == granted {
            test_pass(&alloc::format!("F_SETPIPE_SZ({asked}) grants {granted}"));
        } else {
            test_fail(
                &alloc::format!("F_SETPIPE_SZ({asked}) grants {granted}"),
                &alloc::format!("got {got}"),
            );
        }
    }

    // Through a pipe: the size set at one end is read at the other.
    for (asked, granted) in [(0usize, 4096usize), (1, 4096), (4097, 8192), (9000, 16384)] {
        let (read_file, write_file) = create_pipe();
        let name = alloc::format!("a pipe asked for {asked} bytes holds {granted}");
        match pipe_set_sz(&read_file, asked) {
            Ok(got) if got == granted && pipe_get_sz(&write_file) == Some(granted) => {
                test_pass(&name)
            }
            Ok(got) => test_fail(&name, &alloc::format!("set {got}, read back {:?}", pipe_get_sz(&write_file))),
            Err(e) => test_fail(&name, &alloc::format!("errno {}", -e)),
        }
    }

    // A size above what a request may grant.
    let (read_file, _write_file) = create_pipe();
    match pipe_set_sz(&read_file, (1 << 31) + 1) {
        Err(e) if e == -EINVAL => test_pass("F_SETPIPE_SZ above 1 << 31 is EINVAL"),
        Err(e) => test_fail("F_SETPIPE_SZ above 1 << 31 is EINVAL", &alloc::format!("errno {}", -e)),
        Ok(got) => test_fail("F_SETPIPE_SZ above 1 << 31 is EINVAL", &alloc::format!("granted {got}")),
    }
}
