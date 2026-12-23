//! Boot-time unit test of what a rename leaves in the directories' cached
//! inodes.
//!
//! A rename brings an entry into its destination directory, and the
//! cached copy of that directory's inode was not refreshed after it: a
//! directory that grew with the entry (a block appended, or the
//! conversion to an indexed directory once the first block is full) kept
//! its old size in memory, and the lookup, which scans as many blocks as
//! that size says, did not find the name the rename had just brought in.
//! The wrappers of create, mkdir, symlink, unlink and link refresh the
//! directory; rename did not refresh either of its two.

use alloc::format;
use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::{
    file_close, file_mkdir, file_open, file_rmdir, file_unlink, stat_file_by_path, FileFlags, Stat,
};
use crate::fs::vfs::vfs_rename;

const GROUP: &str = "rename-dir-cache";
const DIR: &str = "/rename_dir_cache";
const SRC: &str = "/rename_dir_cache_src";

/// The names made before the rename: they fill the first block of the
/// directory exactly (205 names of 8 to 10 characters: 4088 bytes beside
/// "." and ".."), so that the entry the rename brings in is the one that
/// makes the directory grow.
const FILLS: u32 = 205;
/// The name the rename brings in.
const BROUGHT: u32 = 300;

fn stat_of(path: &str) -> Option<Stat> {
    let mut st = Stat::default();
    stat_file_by_path(path, &mut st).ok().map(|()| st)
}

/// A boot before this one may have left the names behind (the test root
/// is read-write and persists).
fn remove_all() {
    for i in 1..=FILLS {
        let _ = file_unlink(&format!("{DIR}/rkfile_{i}"));
    }
    let _ = file_unlink(&format!("{DIR}/rkfile_{BROUGHT}"));
    let _ = file_rmdir(DIR);
    let _ = file_unlink(&format!("{SRC}/moved"));
    let _ = file_rmdir(SRC);
}

pub fn test_rename_dir_cache() {
    test_group_start(GROUP);

    remove_all();
    if file_mkdir(DIR, 0o755).is_err() || file_mkdir(SRC, 0o755).is_err() {
        test_skip(GROUP, "the directories were not made");
        return;
    }
    let mut refused = 0;
    for i in 0..=FILLS {
        let path = if i == 0 { format!("{SRC}/moved") } else { format!("{DIR}/rkfile_{i}") };
        match file_open(&path, FileFlags::O_WRONLY | FileFlags::O_CREAT | FileFlags::O_TRUNC, 0o600) {
            Ok(fd) => {
                let _ = file_close(fd);
            }
            Err(_) => refused += 1,
        }
    }
    if refused != 0 {
        test_skip(GROUP, "the files were not made");
        return;
    }
    // The directory as a lookup saw it before the rename: one block.
    let full = stat_of(DIR).map(|st| st.st_size).unwrap_or(0);
    let moved = format!("{DIR}/rkfile_{BROUGHT}");
    let name = "the rename into the full directory is made";
    match vfs_rename(&format!("{SRC}/moved"), &moved) {
        Ok(()) if full == 4096 => test_pass(name),
        Ok(()) => test_fail(name, &format!("the directory was {full} bytes, not one block")),
        Err(e) => test_fail(name, &format!("errno {}", -e)),
    }

    // The name the rename brought in is found by a lookup, and the
    // directory as stat shows it grew.
    let name = "the name a rename brought into the full directory is found";
    match stat_of(&moved) {
        Some(_) => test_pass(name),
        None => test_fail(name, "ENOENT"),
    }
    let name = "the destination of the rename stats past its first block";
    match stat_of(DIR) {
        Some(st) if st.st_size > 4096 => test_pass(name),
        Some(st) => test_fail(name, &format!("size {}", st.st_size)),
        None => test_fail(name, "the directory is not found"),
    }

    // The source directory still is one, and the name left it.
    let name = "the name left the source directory of the rename";
    match stat_of(&format!("{SRC}/moved")) {
        Some(_) => test_fail(name, "still there"),
        None => test_pass(name),
    }
    remove_all();
}
