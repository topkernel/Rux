//! Boot-time unit tests of what a hard link leaves behind: the
//! directory's cached inode, and the one inode behind the names.
//!
//! The entry a link adds is written on disk. The cached copy of the
//! directory's inode was not refreshed after it, so a directory that had
//! grown with the entry (a block appended, or the conversion to an
//! indexed directory) kept its old size in memory, and the lookup, which
//! scans as many blocks as that size says, answered ENOENT for every
//! name past the first block. LTP link05 makes 999 links and then stats
//! each of them.
//!
//! A lookup that missed the dentry cache also made a second VFS inode
//! for the inode number, with a copy of the attributes of that moment:
//! the names of one file each showed a link count of its own. The
//! reference has one in-memory inode for one on-disk inode
//! (`iget5_locked`); INV-ICACHE-IDENTITY (fs/inode.rs) says the same for
//! this port.

use alloc::format;
use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::vfs::file_write;
use crate::fs::{
    file_close, file_link, file_mkdir, file_open, file_rmdir, file_unlink, stat_file_by_path, FileFlags,
    Stat,
};

const GROUP: &str = "link-dir-cache";
const DIR: &str = "/link_dir_cache";

/// The links the test makes: enough to carry the directory past its
/// first block (300 names of 12 to 14 characters).
const LINKS: u32 = 300;

/// What a path stats as; None when the lookup does not find it.
fn stat_of(path: &str) -> Option<Stat> {
    let mut st = Stat::default();
    stat_file_by_path(path, &mut st).ok().map(|()| st)
}

/// A boot before this one may have left the names behind (the test root
/// is read-write and persists).
fn remove_all() {
    for i in 1..=LINKS {
        let _ = file_unlink(&format!("{DIR}/lkfile_{i}"));
    }
    let _ = file_unlink(&format!("{DIR}/lkfile"));
    let _ = file_rmdir(DIR);
}

pub fn test_link_dir_cache() {
    test_group_start(GROUP);

    remove_all();
    if file_mkdir(DIR, 0o755).is_err() {
        test_skip(GROUP, "the directory was not made");
        return;
    }
    let base = format!("{DIR}/lkfile");
    match file_open(
        &base,
        FileFlags::O_WRONLY | FileFlags::O_CREAT | FileFlags::O_TRUNC,
        0o700,
    ) {
        Ok(fd) => {
            let _ = file_close(fd);
        }
        Err(_) => {
            test_skip(GROUP, "the file was not made");
            return;
        }
    }

    let mut refused = 0;
    for i in 1..=LINKS {
        if file_link(&base, &format!("{DIR}/lkfile_{i}")).is_err() {
            refused += 1;
        }
    }
    if refused == 0 {
        test_pass(&format!("{LINKS} links are made"));
    } else {
        test_fail(&format!("{LINKS} links are made"), &format!("{refused} refused"));
    }

    // Every link is found by a lookup through its path once the links
    // are made, the way the test stats them.
    let mut not_found = 0;
    let mut first = 0;
    for i in 1..=LINKS {
        if stat_of(&format!("{DIR}/lkfile_{i}")).is_none() {
            not_found += 1;
            if first == 0 {
                first = i;
            }
        }
    }
    let name = format!("{LINKS} links made past the first block are all found");
    if not_found == 0 {
        test_pass(&name);
    } else {
        test_fail(&name, &format!("{not_found} not found, the first is {first}"));
    }

    // The directory as a lookup sees it: past one block.
    let name = "the directory stat shows it past its first block";
    match stat_of(DIR) {
        Some(st) if st.st_size > 4096 => test_pass(name),
        Some(st) => test_fail(name, &format!("size {}", st.st_size)),
        None => test_fail(name, "the directory is not found"),
    }

    remove_all();
}

pub fn test_link_one_inode() {
    test_group_start("link-one-inode");

    // The file, written through its first name.
    let dir = "/link_one_inode";
    for name in ["b", "c", "a"] {
        let _ = file_unlink(&format!("{dir}/{name}"));
    }
    let _ = file_rmdir(dir);
    if file_mkdir(dir, 0o755).is_err() {
        test_skip("link-one-inode", "the directory was not made");
        return;
    }
    let (a, b, c) = (
        format!("{dir}/a"),
        format!("{dir}/b"),
        format!("{dir}/c"),
    );
    let fd = match file_open(&a, FileFlags::O_RDWR | FileFlags::O_CREAT | FileFlags::O_TRUNC, 0o600) {
        Ok(fd) => fd,
        Err(_) => {
            test_skip("link-one-inode", "the file was not made");
            return;
        }
    };
    let written = |n: usize| file_write(fd, &[7u8; 64], n).ok() == Some(n);
    let links = [
        (&a, &b, "a to b"),
        (&b, &c, "b to c"),
    ];
    for (from, to, what) in links {
        if file_link(from, to).is_err() {
            let _ = file_close(fd);
            test_fail(&format!("the link from {what} is made"), "refused");
            return;
        }
    }

    // The count and the size through every name, after each change.
    let expect = |name: &str, got: Option<u64>, want: u64| match got {
        Some(g) if g == want => test_pass(name),
        Some(g) => test_fail(name, &format!("got {g}, wanted {want}")),
        None => test_fail(name, "the name is not found"),
    };
    for (path, what) in [(&a, "the first name"), (&b, "the first link"), (&c, "the second link")] {
        expect(
            &format!("the link count of the file through {what}, two links made"),
            stat_of(path).map(|st| st.st_nlink as u64),
            3,
        );
    }
    if file_unlink(&c).is_err() {
        let _ = file_close(fd);
        test_fail("a link is removed", "refused");
        return;
    }
    expect(
        "the link count through the first link after the second link was removed",
        stat_of(&b).map(|st| st.st_nlink as u64),
        2,
    );
    if !written(64) {
        let _ = file_close(fd);
        test_fail("bytes are written through the first name", "refused");
        return;
    }
    expect(
        "the size through the first link after bytes were written through the first name",
        stat_of(&b).map(|st| st.st_size as u64),
        64,
    );

    let _ = file_close(fd);
    for path in [&c, &b, &a] {
        let _ = file_unlink(path);
    }
    let _ = file_rmdir(dir);
}
