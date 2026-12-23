//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! A write made by the kernel is visible by path after the file's first
//! open by path (tests/kernel_write_visible.rs).
//!
//! The log thread writes /var/log/kmsg without a file description: the
//! write is addressed by (filesystem, inode number, offset) and its end
//! refreshes the in-memory inode the inode cache holds under that
//! number. Until 2026-12-24 an open by path that found no cached
//! directory entry read the on-disk inode into a second in-memory
//! inode: the cache kept the first one (an arrival does not replace),
//! the directory entry got the new one, and the close of that file sent
//! the first one out of the cache, since nothing held it. Every later
//! write refreshed an inode no path reached, and /var/log/kmsg showed
//! the bytes of the moment of its first read for the rest of the boot
//! (1380 bytes through nine later writes).
//!
//! The reference has one in-memory inode for one on-disk inode:
//! `iget5_locked` takes the inode its hash holds (`ilookup5`) and reads
//! the disk for a miss alone.
//!
//! The code under test: `ext4_iget` and `icache_get_or_insert`, on the
//! root filesystem, with the kernel-side write entry of the log thread.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::{file_close, file_mkdir, file_open, file_rmdir, file_unlink, FileFlags};
use crate::fs::vfs::{file_read, path_lookup};

const DIR: &str = "/kwrite_test";
const FILE: &str = "/kwrite_test/log";
const FIRST: &[u8] = b"first\n";
const SECOND: &[u8] = b"second\n";
const NAME: &str = "a kernel-side write is visible by path after the first open by path";

fn cleanup() {
    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
}

/// The file's size as an open by path sees it, or None with the error.
fn size_by_path(path: &str) -> Option<u64> {
    let inode = path_lookup(path, 0).ok()?.inode?;
    Some(inode.size.load(core::sync::atomic::Ordering::Acquire))
}

/// The file's bytes through a descriptor opened by path and closed
/// again (what a reader of the file does).
fn read_by_open(path: &str, len: usize) -> Result<Vec<u8>, i32> {
    let fd = file_open(path, FileFlags::O_RDONLY, 0)?;
    let mut buf = vec![0u8; len];
    let read = file_read(fd, &mut buf, len);
    let _ = file_close(fd);
    let n = read?;
    buf.truncate(n);
    Ok(buf)
}

fn check(name: &str, ok: bool, what: &str) {
    if ok {
        test_pass(name);
    } else {
        test_fail(name, what);
    }
}

pub fn test_kernel_write_visible() {
    test_group_start("kernel-side write visible by path");

    let _ = file_unlink(FILE);
    let _ = file_rmdir(DIR);
    if let Err(e) = file_mkdir(DIR, 0o755) {
        test_fail(NAME, &format!("mkdir: {}", e));
        return;
    }
    let Some(fs) = path_lookup("/", 0)
        .ok()
        .and_then(|root| root.inode)
        .and_then(|root| crate::fs::ext4::get_ext4_fs_from_inode(&root).ok())
    else {
        test_skip(NAME, "rootfs not available");
        let _ = file_rmdir(DIR);
        return;
    };

    // The writer without a file description creates the file and writes
    // its first line, the way the log thread does; it keeps no inode.
    let created = crate::fs::ext4::create_file(FILE, 0o644).map(|inode| {
        let ino = inode.ino as u32;
        let wrote = crate::fs::ext4::file::ext4_kernel_write_at(fs, ino, 0, FIRST);
        (ino, wrote)
    });
    let (ino, wrote) = match created {
        Ok(pair) => pair,
        Err(e) => {
            test_fail(NAME, &format!("create_file: {}", e));
            cleanup();
            return;
        }
    };
    if wrote as usize != FIRST.len() {
        test_fail(NAME, &format!("the first kernel-side write returned {}", wrote));
        cleanup();
        return;
    }

    // The first open by path: no directory entry is cached yet.
    match read_by_open(FILE, 64) {
        Ok(bytes) if bytes == FIRST => test_pass("the first open by path reads the first line"),
        Ok(bytes) => {
            test_fail(
                "the first open by path reads the first line",
                &format!("{} bytes read: {:?}", bytes.len(), bytes),
            );
        }
        Err(e) => {
            test_fail("the first open by path reads the first line", &format!("open or read: {}", e));
        }
    }

    // The writer's second line, after that open and close.
    let wrote = crate::fs::ext4::file::ext4_kernel_write_at(fs, ino, FIRST.len() as u64, SECOND);
    let total = (FIRST.len() + SECOND.len()) as u64;
    if wrote as usize != SECOND.len() {
        test_fail(NAME, &format!("the second kernel-side write returned {}", wrote));
        cleanup();
        return;
    }

    check(
        "the file's size by path grew with the second line",
        size_by_path(FILE) == Some(total),
        &format!("size by path {:?}, the write made it {}", size_by_path(FILE), total),
    );
    let mut both = FIRST.to_vec();
    both.extend_from_slice(SECOND);
    match read_by_open(FILE, 64) {
        Ok(bytes) if bytes == both => test_pass("a second open by path reads both lines"),
        Ok(bytes) => test_fail(
            "a second open by path reads both lines",
            &format!("{} bytes read: {:?}", bytes.len(), bytes),
        ),
        Err(e) => test_fail("a second open by path reads both lines", &format!("open or read: {}", e)),
    }
    check(NAME, size_by_path(FILE) == Some(total), "the size by path did not follow the writes");

    cleanup();
}
