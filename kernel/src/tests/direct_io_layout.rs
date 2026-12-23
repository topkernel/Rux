//! Boot-time unit test of the layout a direct read or write of a file of
//! the block device needs.
//!
//! The reference's iomap_dio_bio_iter takes the position, the length and
//! the buffer in multiples of the logical block size of the device (512
//! bytes for the disks this port boots from), and for a vector every
//! buffer and every entry but the last (iov_iter_is_aligned); anything
//! else is EINVAL. LTP diotest4 asks for one byte and for a buffer off
//! the boundary, and both were served as plain I/O.
//!
//! The tables here are the rule alone. Whether a descriptor is direct,
//! and the read at the end of the file that answers 0 first, are
//! LTP diotest4's rows.

use super::{test_fail, test_group_start, test_pass};
use crate::syscall::io::direct_io_vector_layout;

const GROUP: &str = "direct-io-layout";

/// Two buffers on block boundaries.
const A: usize = 0x10_0000;
const B: usize = 0x10_1000;

fn on_block(pos: usize, buf: usize, count: usize) -> bool {
    direct_io_vector_layout(&[(buf, count)]) && (pos & 511 == 0)
}

pub fn test_direct_io_layout() {
    test_group_start(GROUP);

    // One request: where it starts, its buffer and its count.
    for (pos, buf, count, ok) in [
        (0usize, A, 4096usize, true),
        (512, A + 512, 512, true),
        (65536, B, 1 << 20, true),
        (0, A, 1, false),
        (0, A, 4095, false),
        (1, A, 4096, false),
        (0, A + 1, 4096, false),
        (0, A + 511, 4096, false),
        (512, A, 4096, true),
    ] {
        let name = alloc::format!("a direct request at {pos} for {count} bytes into {buf:#x} is {}", if ok { "taken" } else { "EINVAL" });
        if on_block(pos, buf, count) == ok {
            test_pass(&name);
        } else {
            test_fail(&name, "");
        }
    }

    // A vector: every buffer, and every entry but the last.
    for (entries, ok) in [
        (alloc::vec![(A, 4096)], true),
        (alloc::vec![(A, 512), (B, 512)], true),
        (alloc::vec![(A, 4096), (B, 4096), (A, 512)], true),
        (alloc::vec![(A, 1), (B, 4096)], false),
        (alloc::vec![(A, 4096), (B, 1)], false),
        (alloc::vec![(A, 4096), (B + 1, 4096)], false),
        (alloc::vec![(A + 1, 4096)], false),
    ] {
        let name = alloc::format!(
            "a direct vector {:?} is {}",
            entries,
            if ok { "taken" } else { "EINVAL" }
        );
        if direct_io_vector_layout(&entries) == ok {
            test_pass(&name);
        } else {
            test_fail(&name, "");
        }
    }
}
