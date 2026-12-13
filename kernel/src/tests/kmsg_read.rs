//! /proc/kmsg: a reader that must not wait, and one that can be ended.
//!
//! Regression (LTP proc01; every scan parked the boot the test ran in
//! until 2026-12-14): the read ignored O_NONBLOCK. A reader caught up
//! with the record ring waited in the poll loop for the next record for
//! ever, with a signal pending as well, so the process could not be
//! killed.

use super::{test_fail, test_group_start, test_pass};
use crate::fs::file::{File, FileFlags};

const GROUP: &str = "kmsg read";
const EAGAIN: isize = crate::errno::constants::EAGAIN as isize;

/// A description carrying the /proc/kmsg stream, as procfs_open builds it.
fn kmsg_file(flags: u32) -> File {
    let file = File::new(FileFlags::new(flags));
    file.set_ops(&crate::printk::PROC_KMSG_OPS);
    file
}

/// Does the bytes read carry `text`? A record is the prefix line and
/// the text of one record.
fn carries(buf: &[u8], text: &[u8]) -> bool {
    buf.windows(text.len()).any(|w| w == text)
}

pub fn test_kmsg_read() {
    test_group_start(GROUP);

    // A reader that must not wait: every call returns one record until
    // the ring is caught up, and then EAGAIN.
    let reader = kmsg_file(FileFlags::O_RDONLY | FileFlags::O_NONBLOCK);
    let mut buf = [0u8; 512];
    let mut records = 0usize;
    let mut ended = 0isize;
    for _ in 0..1_000_000 {
        let n = reader.read_slice(&mut buf);
        if n <= 0 {
            ended = n;
            break;
        }
        records += 1;
    }
    let caught_up = ended == -EAGAIN;

    // A record that arrives afterwards is the next one it gets.
    let mut got = false;
    if caught_up {
        crate::printk::printk_ln(
            crate::printk::loglevel::KERN_NOTICE,
            format_args!("kmsg read: the record after EAGAIN"),
        );
        for _ in 0..64 {
            let n = reader.read_slice(&mut buf);
            if n <= 0 {
                break;
            }
            if carries(&buf[..n as usize], b"the record after EAGAIN") {
                got = true;
                break;
            }
        }
    }

    if caught_up && got {
        test_pass("a reader that must not wait gets EAGAIN");
    } else {
        test_fail(
            GROUP,
            &alloc::format!(
                "caught_up={} got={} ({} records, the read that ended the drain returned {})",
                caught_up, got, records, ended,
            ),
        );
    }
}
