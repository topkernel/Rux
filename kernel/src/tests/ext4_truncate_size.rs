//! A truncate to the current size of a file keeps that size.
//!
//! A buffered write that extends a file publishes the new size at once;
//! the copy of the size in the inode table follows at writeback. Until
//! 2026-12-09 `ftruncate` to the current size took a shortcut that wrote
//! the lagging inode-table copy back and stored its size into the inode
//! (36864 became 4096). The next flush took the pages past that size
//! for the discards of a truncate, and the file lost its tail while
//! every call reported success. SQLite ends each write-ahead-log
//! checkpoint with such a truncate; its databases on the Ubuntu desktop
//! answered "database disk image is malformed" on the next open.
//!
//! The tests below write the shape of that checkpoint: page 0 written
//! again, pages 1 to 8 written past the end, a truncate to the new
//! size, fsync, close.

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use crate::fs::file_close;
use crate::fs::vfs::{file_read, file_write};
use super::{test_fail, test_group_start, test_pass};

const DIR: &str = "/trunc_size_test";
const PAGE: usize = 4096;
const SIZE: usize = 9 * PAGE;

/// Write one page of `byte` at `offset`: a seek, then a buffered write.
fn put_page(fd: usize, offset: usize, byte: u8) -> Result<(), i32> {
    let at = crate::syscall::file::sys_lseek([fd as u64, offset as u64, 0, 0, 0, 0]);
    if at != offset as i64 {
        return Err(crate::errno::Errno::IOError.as_neg_i32());
    }
    let page = [byte; PAGE];
    match file_write(fd, &page, PAGE) {
        Ok(n) if n == PAGE => Ok(()),
        Ok(_) => Err(crate::errno::Errno::IOError.as_neg_i32()),
        Err(e) => Err(e),
    }
}

/// What a seek to the end answers: the size word of the open file's
/// inode.
fn size_word(fd: usize) -> i64 {
    crate::syscall::file::sys_lseek([fd as u64, 0, 2, 0, 0, 0])
}

fn truncate(fd: usize, len: usize) -> i64 {
    crate::syscall::file::sys_ftruncate([fd as u64, len as u64, 0, 0, 0, 0])
}

/// The size word before and after a truncate to the current size, then
/// the sync and the close. `rewrite_first` writes page 0 again, as the
/// checkpoint does; without it no page below the old size is dirty.
fn truncate_to_current(path: &str, rewrite_first: bool) -> Result<(i64, i64), i32> {
    let fd = crate::fs::file_open(
        path,
        crate::fs::FileFlags::O_RDWR | crate::fs::FileFlags::O_CREAT | crate::fs::FileFlags::O_TRUNC,
        0o644,
    )
    .map_err(|e| e as i32)?;
    let result = (|| {
        put_page(fd, 0, b'A')?;
        if crate::syscall::file::sys_fsync([fd as u64, 0, 0, 0, 0, 0]) != 0 {
            return Err(crate::errno::Errno::IOError.as_neg_i32());
        }
        if rewrite_first {
            put_page(fd, 0, b'a')?;
        }
        for i in 1..9 {
            put_page(fd, i * PAGE, b'A' + i as u8)?;
        }
        let before = size_word(fd);
        if truncate(fd, SIZE) != 0 {
            return Err(crate::errno::Errno::IOError.as_neg_i32());
        }
        let after = size_word(fd);
        if crate::syscall::file::sys_fsync([fd as u64, 0, 0, 0, 0, 0]) != 0 {
            return Err(crate::errno::Errno::IOError.as_neg_i32());
        }
        Ok((before, after))
    })();
    let _ = file_close(fd);
    result
}

/// Read a closed file back: its length and its bytes.
fn read_back(path: &str, len: usize) -> Result<(usize, Vec<u8>), i32> {
    let fd = crate::fs::file_open(path, crate::fs::FileFlags::O_RDONLY, 0).map_err(|e| e as i32)?;
    let mut data = vec![0u8; len];
    let mut seen = 0usize;
    let result = loop {
        match file_read(fd, &mut data[seen..], len - seen) {
            Ok(0) => break Ok(seen),
            Ok(n) => {
                seen += n;
                if seen == len {
                    break Ok(seen);
                }
            }
            Err(e) => break Err(e),
        }
    };
    let _ = file_close(fd);
    result.map(|n| {
        data.truncate(n);
        (n, data)
    })
}

/// The first byte of each page of `data`, for the failure message.
fn marks(data: &[u8]) -> Vec<u8> {
    (0..data.len() / PAGE).map(|p| data[p * PAGE]).collect()
}

fn check_file(name: &str, file: &str, first: u8) {
    match read_back(&format!("{}/{}", DIR, file), SIZE + PAGE) {
        Ok((n, data)) if n == SIZE => {
            let want = [first, b'B', b'I'];
            let got = [data[0], data[PAGE], data[8 * PAGE]];
            if got == want {
                test_pass(name);
            } else {
                test_fail(name, &format!("first bytes of the pages are {:?}", marks(&data)));
            }
        }
        Ok((n, _)) => test_fail(name, &format!("{} bytes after the close", n)),
        Err(e) => test_fail(name, &format!("read {}", e)),
    }
}

fn check_size(name: &str, got: i64) {
    if got == SIZE as i64 {
        test_pass(name);
    } else {
        test_fail(name, &format!("{} bytes, expected {}", got, SIZE));
    }
}

pub fn test_ext4_truncate_size() {
    test_group_start("ext4 truncate to the current size");

    let _ = crate::fs::file_unlink(format!("{}/{}", DIR, "again").as_str());
    let _ = crate::fs::file_unlink(format!("{}/{}", DIR, "tail").as_str());
    let _ = crate::fs::file_unlink(format!("{}/{}", DIR, "append").as_str());
    let _ = crate::fs::file_unlink(format!("{}/{}", DIR, "settled").as_str());
    if crate::fs::file_mkdir(DIR, 0o755).is_err()
        && crate::fs::vfs::path_lookup(DIR, 0).is_err()
    {
        test_fail("ext4 truncate to the current size", "cannot create the scratch directory");
        return;
    }

    // 1. The checkpoint's shape, page 0 written again.
    let path = format!("{}/{}", DIR, "again");
    match truncate_to_current(&path, true) {
        Ok((before, after)) => {
            check_size("eight pages written past the end extend the file", before);
            check_size("a truncate to the current size leaves the size alone", after);
            check_file("the file keeps its pages after the sync and the close", "again", b'a');
        }
        Err(e) => test_fail("ext4 truncate to the current size", &format!("setup {}", e)),
    }

    // 2. The same without the write to page 0.
    let path = format!("{}/{}", DIR, "tail");
    match truncate_to_current(&path, false) {
        Ok((before, after)) => {
            check_size("the tail written past the end extends the file", before);
            check_size("the truncate leaves that size alone too", after);
            check_file("that file keeps its pages as well", "tail", b'A');
        }
        Err(e) => test_fail("ext4 truncate to the current size", &format!("setup {}", e)),
    }

    // 3. A write appended after the truncate lands at the end of the
    // file and not on top of its first page.
    let path = format!("{}/{}", DIR, "append");
    let appended = (|| -> Result<i64, i32> {
        let fd = crate::fs::file_open(
            &path,
            crate::fs::FileFlags::O_RDWR | crate::fs::FileFlags::O_CREAT | crate::fs::FileFlags::O_TRUNC,
            0o644,
        )
        .map_err(|e| e as i32)?;
        let result = (|| {
            for i in 0..9 {
                put_page(fd, i * PAGE, b'A' + i as u8)?;
            }
            if truncate(fd, SIZE) != 0 {
                return Err(crate::errno::Errno::IOError.as_neg_i32());
            }
            // Where a program that appends puts its next write.
            let end = crate::syscall::file::sys_lseek([fd as u64, 0, 2, 0, 0, 0]);
            if end < 0 {
                return Err(end as i32);
            }
            let page = [b'J'; PAGE];
            match file_write(fd, &page, PAGE) {
                Ok(n) if n == PAGE => Ok(end),
                Ok(_) => Err(crate::errno::Errno::IOError.as_neg_i32()),
                Err(e) => Err(e),
            }
        })();
        let _ = file_close(fd);
        result
    })();
    match appended {
        Ok(end) => {
            check_size("a write after the truncate starts at the end of the file", end);
            match read_back(&path, SIZE + PAGE) {
                Ok((n, data)) if n == SIZE + PAGE => {
                    if [data[PAGE], data[9 * PAGE]] == [b'B', b'J'] {
                        test_pass("the appended page follows the file and overwrites nothing");
                    } else {
                        test_fail(
                            "the appended page follows the file and overwrites nothing",
                            &format!("first bytes of the pages are {:?}", marks(&data)),
                        );
                    }
                }
                Ok((n, _)) => test_fail(
                    "the appended page follows the file and overwrites nothing",
                    &format!("{} bytes after the close", n),
                ),
                Err(e) => test_fail(
                    "the appended page follows the file and overwrites nothing",
                    &format!("read {}", e),
                ),
            }
        }
        Err(e) => test_fail("ext4 truncate to the current size", &format!("setup {}", e)),
    }

    // 4. The shortcut still answers for a file whose copies agree.
    let path = format!("{}/{}", DIR, "settled");
    let settled = (|| -> Result<(i64, i64), i32> {
        let fd = crate::fs::file_open(
            &path,
            crate::fs::FileFlags::O_RDWR | crate::fs::FileFlags::O_CREAT | crate::fs::FileFlags::O_TRUNC,
            0o644,
        )
        .map_err(|e| e as i32)?;
        let result = (|| {
            put_page(fd, 0, b'A')?;
            if crate::syscall::file::sys_fsync([fd as u64, 0, 0, 0, 0, 0]) != 0 {
                return Err(crate::errno::Errno::IOError.as_neg_i32());
            }
            let rc = truncate(fd, PAGE);
            Ok((rc, size_word(fd)))
        })();
        let _ = file_close(fd);
        result
    })();
    match settled {
        Ok((rc, size)) => {
            if rc == 0 && size == PAGE as i64 {
                test_pass("a truncate to the current size of a settled file succeeds");
            } else {
                test_fail(
                    "a truncate to the current size of a settled file succeeds",
                    &format!("rc {}, size word {}", rc, size),
                );
            }
        }
        Err(e) => test_fail("ext4 truncate to the current size", &format!("setup {}", e)),
    }

    for name in ["again", "tail", "append", "settled"] {
        let _ = crate::fs::file_unlink(format!("{}/{}", DIR, name).as_str());
    }
    let _ = crate::fs::file_rmdir(DIR);
}
