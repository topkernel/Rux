//! Delayed-allocation reservations of ext4.
//!
//! A buffered write reserves the blocks its writeback will allocate, so
//! that a full filesystem answers ENOSPC at write(2) and not at
//! writeback. A reservation ends when writeback has made its blocks
//! real, when a truncate drops them, or when the inode is deleted. The
//! reservations are counted per filesystem, and the write-time gate
//! compares that count with the same filesystem's free space.
//!
//! Before 2026-12-08 the count did not come down on the writeback path
//! that made the blocks real one at a time (an inode that had reached
//! the disk with its new size first takes that path), and it was one
//! number for every filesystem. After some minutes of activity every
//! extending write on a small filesystem answered ENOSPC with most of
//! it free: on the OH image a 64 MB scratch disk with 57 MB free and
//! no dirty page refused `echo hello > file`.

use alloc::format;
use crate::fs::file_close;
use crate::fs::vfs::file_write;
use super::{test_fail, test_group_start, test_pass, test_skip};

const DIR: &str = "/da_res_test";
const PROBE: &str = "/da_res_test/probe";
const PAGE: usize = 4096;

fn root_fs() -> Option<&'static crate::fs::ext4::Ext4FileSystem> {
    crate::fs::vfs::path_lookup("/", 0)
        .ok()
        .and_then(|root| root.inode)
        .and_then(|root| crate::fs::ext4::get_ext4_fs_from_inode(&root).ok())
}

/// Write `pages` pages and `tail` extra bytes into a new file, one page
/// per call; the descriptor stays open.
fn write_new(path: &str, pages: usize, tail: usize) -> Result<usize, i32> {
    let fd = crate::fs::file_open(
        path,
        crate::fs::FileFlags::O_WRONLY | crate::fs::FileFlags::O_CREAT | crate::fs::FileFlags::O_TRUNC,
        0o644,
    )
    .map_err(|e| e as i32)?;
    let page = [0x5au8; PAGE];
    let put = |buf: &[u8]| -> Result<(), i32> {
        match file_write(fd, buf, buf.len()) {
            Ok(n) if n == buf.len() => Ok(()),
            Ok(_) => Err(crate::errno::Errno::IOError.as_neg_i32()),
            Err(e) => Err(e),
        }
    };
    let result = (|| {
        for _ in 0..pages {
            put(&page)?;
        }
        if tail > 0 {
            put(&page[..tail])?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(fd),
        Err(e) => {
            let _ = file_close(fd);
            Err(e)
        }
    }
}

fn fsync(fd: usize) -> i64 {
    crate::syscall::file::sys_fsync([fd as u64, 0, 0, 0, 0, 0])
}

/// Write every dirty page of the system, as sync(2) does.
fn flush_all() {
    crate::fs::page_cache::get_page_cache().flush_all_dirty();
}

/// Run one ext4 entry point. A deleted inode is freed by the entry
/// point after the one that removed its last link (the free cannot run
/// in the drop context of the inode), so a measurement taken right
/// after an unlink would still count that file.
fn reap() {
    let _ = crate::fs::file_mkdir(PROBE, 0o755);
    let _ = crate::fs::file_rmdir(PROBE);
}

/// Nothing else may settle during a measurement: write every dirty page
/// and let the pending deletes run, then read the count.
fn baseline(fs: &crate::fs::ext4::Ext4FileSystem) -> u64 {
    flush_all();
    reap();
    fs.da_reserved_blocks()
}

/// The count of reserved blocks is the same after the scenario as
/// before it.
fn settled(fs: &crate::fs::ext4::Ext4FileSystem, name: &str, before: u64) {
    let after = fs.da_reserved_blocks();
    if after == before {
        test_pass(name);
    } else {
        test_fail(name, &format!("{} blocks reserved before, {} after", before, after));
    }
}

/// Read the file back: every byte is the pattern and the size is right.
fn content_is_right(path: &str, len: usize) -> Result<bool, i32> {
    let fd = crate::fs::file_open(path, crate::fs::FileFlags::O_RDONLY, 0).map_err(|e| e as i32)?;
    let mut buf = [0u8; PAGE];
    let mut seen = 0usize;
    let mut ok = true;
    loop {
        let want = buf.len();
        match crate::fs::vfs::file_read(fd, &mut buf, want) {
            Ok(0) => break,
            Ok(n) => {
                ok &= buf[..n].iter().all(|&b| b == 0x5a);
                seen += n;
            }
            Err(e) => {
                let _ = file_close(fd);
                return Err(e);
            }
        }
    }
    let _ = file_close(fd);
    Ok(ok && seen == len)
}

fn check_content(name: &str, path: &str, len: usize) {
    match content_is_right(path, len) {
        Ok(true) => test_pass(name),
        Ok(false) => test_fail(name, "content or size"),
        Err(e) => test_fail(name, &format!("read {}", e)),
    }
}

pub fn test_ext4_write_reservation() {
    test_group_start("ext4 write reservation");

    let Some(fs) = root_fs() else {
        test_skip("ext4 write reservation", "rootfs is not ext4");
        return;
    };
    for name in ["fsync", "writeback", "metadata", "truncate", "unlink"] {
        let _ = crate::fs::file_unlink(format!("{}/{}", DIR, name).as_str());
    }
    let _ = crate::fs::file_rmdir(PROBE);
    // The scratch directory may be left behind by an aborted earlier
    // run of the suite (the image persists between boots).
    if crate::fs::file_mkdir(DIR, 0o755).is_err()
        && crate::fs::vfs::path_lookup(DIR, 0).is_err()
    {
        test_fail("ext4 write reservation", "cannot create the scratch directory");
        return;
    }

    // 1. fsync writes the data back: nothing stays reserved.
    let path = format!("{}/fsync", DIR);
    let before = baseline(fs);
    match write_new(&path, 3, 100) {
        Ok(fd) => {
            let mid = fs.da_reserved_blocks();
            if mid == before + 4 {
                test_pass("a buffered write reserves the blocks of its range");
            } else {
                test_fail(
                    "a buffered write reserves the blocks of its range",
                    &format!("{} before, {} after three pages and 100 bytes", before, mid),
                );
            }
            let rc = fsync(fd);
            let _ = file_close(fd);
            if rc != 0 {
                test_fail("a file flushed by fsync leaves no reservation", &format!("fsync {}", rc));
            } else {
                settled(fs, "a file flushed by fsync leaves no reservation", before);
            }
            check_content("the fsynced file reads back", &path, 3 * PAGE + 100);
        }
        Err(e) => test_fail("a file flushed by fsync leaves no reservation", &format!("write {}", e)),
    }
    let _ = crate::fs::file_unlink(&path);

    // 2. close, then the system-wide writeback.
    let path = format!("{}/writeback", DIR);
    let before = baseline(fs);
    match write_new(&path, 3, 0) {
        Ok(fd) => {
            let _ = file_close(fd);
            flush_all();
            settled(fs, "the system-wide writeback leaves no reservation", before);
        }
        Err(e) => test_fail("the system-wide writeback leaves no reservation", &format!("write {}", e)),
    }
    let _ = crate::fs::file_unlink(&path);

    // 3. The inode reaches the disk before its data: a metadata change
    //    on the still-dirty file, then the writeback.
    let path = format!("{}/metadata", DIR);
    let before = baseline(fs);
    match write_new(&path, 3, 0) {
        Ok(fd) => {
            let rc = crate::syscall::file::sys_fchmod([fd as u64, 0o600, 0, 0, 0, 0]);
            let _ = file_close(fd);
            if rc != 0 {
                test_fail("a writeback after a metadata change leaves no reservation", &format!("fchmod {}", rc));
            } else {
                flush_all();
                settled(fs, "a writeback after a metadata change leaves no reservation", before);
            }
            check_content("the file reads back after fchmod and writeback", &path, 3 * PAGE);
        }
        Err(e) => test_fail("a writeback after a metadata change leaves no reservation", &format!("write {}", e)),
    }
    let _ = crate::fs::file_unlink(&path);

    // 4. truncate of a file with dirty pages: the kept pages are written
    //    first, the cut tail is gone; nothing stays reserved.
    let path = format!("{}/truncate", DIR);
    let before = baseline(fs);
    match write_new(&path, 4, 0) {
        Ok(fd) => {
            match crate::fs::vfs::vfs_ftruncate(fd, (2 * PAGE) as i64) {
                Err(e) => test_fail("a truncate leaves no reservation", &format!("ftruncate {}", e)),
                Ok(()) => settled(fs, "a truncate leaves no reservation", before),
            }
            let _ = fsync(fd);
            let _ = file_close(fd);
            flush_all();
            settled(fs, "the kept pages settle after the truncate", before);
            check_content("the kept pages read back after the truncate", &path, 2 * PAGE);
        }
        Err(e) => test_fail("a truncate leaves no reservation", &format!("write {}", e)),
    }
    let _ = crate::fs::file_unlink(&path);

    // 5. unlink of a file with dirty pages, then the next entry point.
    let path = format!("{}/unlink", DIR);
    let before = baseline(fs);
    match write_new(&path, 3, 0) {
        Ok(fd) => {
            let _ = file_close(fd);
            match crate::fs::file_unlink(&path) {
                Err(e) => test_fail("unlink releases the reservations of the inode", &format!("unlink {}", e)),
                Ok(()) => {
                    reap();
                    settled(fs, "unlink releases the reservations of the inode", before);
                }
            }
        }
        Err(e) => test_fail("unlink releases the reservations of the inode", &format!("write {}", e)),
    }

    // 6. The gate counts THIS filesystem's reservations only. A second
    //    filesystem object (the same disk, nothing but the reservation
    //    bookkeeping is touched) holds 32 reserved blocks; with 16 free
    //    blocks estimated here, a one-block reserve here must pass.
    let before = baseline(fs);
    let other = crate::fs::ext4::Ext4FileSystem::new(fs.device);
    let name = "reservations of another filesystem are not counted here";
    match crate::fs::ext4::file::da_reserve_blocks(&other, 99, 0, 32, 1 << 20) {
        Err(e) => test_fail(name, &format!("reserve on the other filesystem {}", e)),
        Ok(()) => {
            match crate::fs::ext4::file::da_reserve_blocks(fs, 0xf000_0001, 0, 1, 16) {
                Ok(()) => test_pass(name),
                Err(e) => test_fail(
                    name,
                    &format!("a one-block reserve with 16 free answered {} while another filesystem holds 32", e),
                ),
            }
            crate::fs::ext4::file::da_release_all(fs, 0xf000_0001);
            crate::fs::ext4::file::da_release_all(&other, 99);
            if other.da_reserved_blocks() == 0 {
                test_pass("the released reservations of the other filesystem are gone");
            } else {
                test_fail(
                    "the released reservations of the other filesystem are gone",
                    &format!("{} still reserved", other.da_reserved_blocks()),
                );
            }
            settled(fs, "the reservation checks leave nothing behind", before);
        }
    }

    let _ = crate::fs::file_rmdir(DIR);
}
