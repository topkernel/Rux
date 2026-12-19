//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Boot-time unit tests of pwrite(2) on a descriptor opened with
//! O_APPEND.
//!
//! The reference resolves the position of a write made on an appending
//! descriptor to the end of the file, whatever offset the caller passed
//! (generic_write_checks, IOCB_APPEND). LTP pwrite04 writes at offset 0
//! of such a descriptor over 2048 bytes and requires the file to grow
//! to 3072. On an ext4 file the syscall took a path of its own that
//! wrote at the offset, so the file stayed at 2048.

use super::{test_fail, test_group_start, test_pass};
use crate::fs::file::{FileFlags, get_file_fd_safe};

fn size_of(path: &str) -> Option<u64> {
    let vpath = crate::fs::vfs::path_lookup(path, 0).ok()?;
    let inode = vpath.inode?;
    Some(inode.size.load(core::sync::atomic::Ordering::Acquire))
}

fn open_or_fail(name: &str, path: &str, flags: u32) -> Option<usize> {
    match crate::fs::vfs::file_open(path, flags, 0o644) {
        Ok(fd) => Some(fd),
        Err(e) => {
            test_fail(name, &alloc::format!("open failed with errno {}", -e));
            None
        }
    }
}

fn check(name: &str, ok: bool, what: &str) {
    if ok {
        test_pass(name);
    } else {
        test_fail(name, what);
    }
}

pub fn test_pwrite_append() {
    const MP: &str = "/tmp/pwriteappend";
    const K1: usize = 1024;
    const K2: usize = 2048;

    test_group_start("pwrite-append");

    match crate::fs::mount::do_mount("none", MP, "tmpfs", 0, None) {
        Ok(()) => test_pass("tmpfs mount /tmp/pwriteappend"),
        Err(e) => {
            test_fail("tmpfs mount /tmp/pwriteappend", &alloc::format!("errno {}", -e));
            return;
        }
    }
    let path = alloc::format!("{}/f", MP);

    // 2048 bytes through a descriptor without O_APPEND.
    let Some(fd) = open_or_fail("open f, O_CREAT | O_RDWR | O_TRUNC", &path, FileFlags::O_CREAT | FileFlags::O_RDWR | FileFlags::O_TRUNC)
    else {
        return;
    };
    let file = get_file_fd_safe(fd).expect("a descriptor just opened");
    let data = [0x11u8; K2];
    check(
        "pwrite of 2048 bytes at offset 0 writes 2048",
        file.write_at(0, data.as_ptr(), K2) == K2 as isize,
        "short write",
    );
    check("the file is 2048 bytes", size_of(&path) == Some(K2 as u64), "other size");
    drop(file);
    let _ = crate::fs::close_file_fd(fd);

    // The offset of a write on an appending descriptor is the end of the
    // file.
    let Some(fd) = open_or_fail("open f, O_RDWR | O_APPEND", &path, FileFlags::O_RDWR | FileFlags::O_APPEND)
    else {
        return;
    };
    let file = get_file_fd_safe(fd).expect("a descriptor just opened");
    let more = [0x22u8; K1];
    check(
        "pwrite of 1024 bytes at offset 0 on an appending descriptor writes 1024",
        file.write_at(0, more.as_ptr(), K1) == K1 as isize,
        "short write",
    );
    check(
        "the file grew to 3072 bytes",
        size_of(&path) == Some((K1 + K2) as u64),
        "other size",
    );
    let mut byte = [0u8; 1];
    check("the byte at offset 0 is read", file.read_at(0, byte.as_mut_ptr(), 1) == 1, "read");
    check(
        "the byte at offset 0 is the one written first",
        byte[0] == 0x11,
        &alloc::format!("byte 0 is {:#x}", byte[0]),
    );
    check(
        "the byte at offset 3071 is read",
        file.read_at((K1 + K2 - 1) as u64, byte.as_mut_ptr(), 1) == 1,
        "read",
    );
    check(
        "the byte at offset 3071 is the appended one",
        byte[0] == 0x22,
        &alloc::format!("byte 3071 is {:#x}", byte[0]),
    );
    drop(file);
    let _ = crate::fs::close_file_fd(fd);

    // Without O_APPEND the offset is where the bytes go.
    let Some(fd) = open_or_fail("open f, O_RDWR", &path, FileFlags::O_RDWR) else {
        return;
    };
    let file = get_file_fd_safe(fd).expect("a descriptor just opened");
    let over = [0x33u8; 1];
    check(
        "pwrite of one byte at offset 0 without O_APPEND writes it there",
        file.write_at(0, over.as_ptr(), 1) == 1,
        "short write",
    );
    check(
        "the file is still 3072 bytes",
        size_of(&path) == Some((K1 + K2) as u64),
        "other size",
    );
    check(
        "the byte at offset 0 is the new one",
        file.read_at(0, byte.as_mut_ptr(), 1) == 1 && byte[0] == 0x33,
        &alloc::format!("byte 0 is {:#x}", byte[0]),
    );
    drop(file);
    let _ = crate::fs::close_file_fd(fd);
}
