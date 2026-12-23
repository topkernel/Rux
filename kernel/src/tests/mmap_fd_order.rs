//! Boot-time unit tests of the order in which mmap answers the
//! descriptor it is given.
//!
//! A mapping that names a descriptor takes the descriptor before the
//! length is looked at: the reference's ksys_mmap_pgoff reads it with
//! fget once the entry has checked the offset, and do_mmap answers the
//! length and the access mode of the file after that. LTP mmap08 asks
//! with a closed descriptor and a length of zero, and was answered
//! EINVAL.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::errno::constants::{EACCES, EBADF, EINVAL};
use crate::syscall::memory::sys_mmap;

const GROUP: &str = "mmap-fd-order";

const PROT_READ: u64 = 0x1;
const PROT_WRITE: u64 = 0x2;
const MAP_SHARED: u64 = 0x01;
const MAP_ANONYMOUS: u64 = 0x20;
// O_PATH, the value of the three architectures (010000000).
const O_PATH: u32 = 0o10000000;
// The descriptor -1.
const CLOSED: u64 = u64::MAX;

pub fn test_mmap_fd_order() {
    test_group_start(GROUP);

    // A file of a tmpfs, opened four ways. (A mapping of it needs user
    // address space: the guest probe mmap08p holds the rows that map.)
    let mp = "/tmp/mmapfdorder";
    if crate::fs::mount::do_mount("none", mp, "tmpfs", 0, None).is_err() {
        test_skip(GROUP, "the tmpfs did not mount");
        return;
    }
    let path = alloc::format!("{}/file", mp);
    let (Ok(fd_rw), Ok(fd_ro), Ok(fd_wo), Ok(fd_path)) = (
        crate::fs::file_open(&path, 0o2 | 0o100, 0o600),
        crate::fs::file_open(&path, 0o0, 0),
        crate::fs::file_open(&path, 0o1, 0),
        crate::fs::file_open(&path, O_PATH, 0),
    ) else {
        test_skip(GROUP, "the file did not open");
        return;
    };
    // A descriptor that was never opened.
    if crate::fs::get_file_fd(999).is_some() {
        test_skip(GROUP, "descriptor 999 is in use");
        return;
    }

    // The offset, then the descriptor, then the length, then the access
    // mode of the file: each row breaks one rule in turn.
    let rows: [(&str, [u64; 6], i64); 10] = [
        (
            "a closed descriptor with a length of zero is EBADF",
            [0, 0, PROT_WRITE, MAP_SHARED, CLOSED, 0],
            -(EBADF as i64),
        ),
        (
            "a closed descriptor with no mapping type is EBADF",
            [0, 4096, PROT_WRITE, 0, CLOSED, 0],
            -(EBADF as i64),
        ),
        (
            "a closed descriptor with a misaligned offset is EINVAL",
            [0, 4096, PROT_WRITE, MAP_SHARED, CLOSED, 8],
            -(EINVAL as i64),
        ),
        (
            "a descriptor that was never opened, with a length of zero, is EBADF",
            [0, 0, PROT_WRITE, MAP_SHARED, 999, 0],
            -(EBADF as i64),
        ),
        (
            "a descriptor opened with O_PATH, with a length of zero, is EBADF",
            [0, 0, PROT_WRITE, MAP_SHARED, fd_path as u64, 0],
            -(EBADF as i64),
        ),
        (
            "a length of zero on a file opened for reading is EINVAL",
            [0, 0, PROT_WRITE, MAP_SHARED, fd_ro as u64, 0],
            -(EINVAL as i64),
        ),
        (
            "a length of zero on a file opened for writing only is EINVAL",
            [0, 0, PROT_READ, MAP_SHARED, fd_wo as u64, 0],
            -(EINVAL as i64),
        ),
        (
            "a length of zero on an anonymous mapping is EINVAL, whatever the descriptor",
            [0, 0, PROT_WRITE, MAP_SHARED | MAP_ANONYMOUS, CLOSED, 0],
            -(EINVAL as i64),
        ),
        (
            "a shared mapping that writes a file opened for reading is EACCES",
            [0, 4096, PROT_WRITE, MAP_SHARED, fd_ro as u64, 0],
            -(EACCES as i64),
        ),
        (
            "a mapping of a file opened for reading is EACCES when it was opened for writing only",
            [0, 4096, PROT_READ, MAP_SHARED, fd_wo as u64, 0],
            -(EACCES as i64),
        ),
    ];
    for (name, args, want) in rows {
        let got = sys_mmap(args);
        if got == want {
            test_pass(name);
        } else {
            test_fail(name, &alloc::format!("answered {got}"));
        }
    }

    // The descriptors are closed: a later test relies on the low ones
    // being free.
    for fd in [fd_rw, fd_ro, fd_wo, fd_path] {
        crate::fs::file_close(fd);
    }
}
