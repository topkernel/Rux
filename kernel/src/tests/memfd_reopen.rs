//! Boot-time unit tests of the dentry a memfd file carries.
//!
//! The reference's memfd is an unlinked file of the internal tmpfs
//! instance with a dentry of its own (`alloc_file_pseudo`), and
//! /proc/<pid>/fd/<n> jumps to it: the file can be opened again through
//! that path, and the two descriptors share the content and the seals.
//! LTP memfd_create01 opens it with O_RDWR | O_CREAT | O_TRUNC to shrink
//! the file; without the dentry that open answered EACCES.
//!
//! The rows here are the ones a boot task can reach: the dentry, its
//! inode and the path it names. The walk through /proc/<pid>/fd/<n> is
//! held by the guest probe `mfdopen` and by LTP memfd_create01.

use alloc::sync::Arc;
use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::file::get_file_fd;
use crate::fs::file_close;
use crate::fs::inode::Inode;
use crate::fs::memfd::{self, MFD_ALLOW_SEALING};

const GROUP: &str = "memfd-reopen";

pub fn test_memfd_reopen() {
    test_group_start(GROUP);

    let Ok(fd) = memfd::memfd_create(b"reopen-test", MFD_ALLOW_SEALING) else {
        test_skip(GROUP, "the memfd was not made");
        return;
    };
    let Some(file) = get_file_fd(fd) else {
        let _ = file_close(fd);
        test_skip(GROUP, "the descriptor was not found");
        return;
    };

    let name = "a memfd file carries a dentry";
    let Some(dentry) = file.get_dentry().cloned() else {
        test_fail(name, "no dentry");
        let _ = file_close(fd);
        return;
    };
    test_pass(name);

    let same = match (dentry.get_inode(), file.get_inode()) {
        (Some(a), Some(b)) => Arc::ptr_eq(&a, b),
        _ => false,
    };
    if same {
        test_pass("the dentry's inode is the file's inode");
    } else {
        test_fail("the dentry's inode is the file's inode", "two inodes, or none");
    }
    if dentry.parent_arc().is_none() {
        test_pass("the dentry has no parent: the file is unlinked");
    } else {
        test_fail("the dentry has no parent: the file is unlinked", "has a parent");
    }
    let path = file.path();
    if path == "/memfd:reopen-test (deleted)" {
        test_pass("the path of the file is /memfd:<name> (deleted)");
    } else {
        test_fail("the path of the file is /memfd:<name> (deleted)", &path);
    }

    let _ = file_close(fd);
}
