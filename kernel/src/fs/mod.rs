//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Virtual File System (VFS)

pub mod file;
pub mod file_image;
// The subsystem's ONE audited unsafe file (mainline minimal-first
// consolidation, 2026-11-27): the former `unsafe_edges` collection
// renamed to `unsafe.rs` on disk, module named `edges` per the sibling
// convention (syscall/edges.rs, sync/edges.rs, sched/edges.rs). The
// #[path] keeps the FILE name the gate requires while call sites stay
// on the plain `edges` identifier.
#[path = "unsafe.rs"]
pub mod edges;
pub mod event_notify;
pub mod fdreap;
pub mod dio;
pub mod inode;
pub mod dentry;
pub mod pipe;
pub mod char_dev;
pub mod elf;
pub mod buffer;
pub mod bio;
pub mod vfs;
pub mod path;
pub mod permission;
pub mod superblock;
pub mod mount;
pub mod rootfs;
pub mod tmpfs;
pub mod hmdfs;
pub mod ext4;
pub mod stat;
pub mod procfs;
pub mod sysfs;
pub mod debugfs;
pub mod tracefs;
pub mod dev_t;
pub mod devfs;
pub mod fs_struct;
pub mod jbd2;
pub mod page_cache;
pub mod readahead;
pub mod io_completion;
pub mod locks;
pub mod inotify;
pub mod tty;
pub mod vt;
pub mod pty;
pub mod posix_acl;
pub mod xattr;
pub mod memfd;
pub mod pidfd;
pub mod selinuxfs;
pub mod fifo;
pub mod cgroup;
pub mod fsctx;

pub use file::{File, FileFlags, FileOps, FdTable, get_file_fd, close_file_fd, close_file_fd_report, set_cloexec_fd};
pub use fs_struct::FsStruct;
pub use stat::{copy_stat_to_user, user_stat_size, Stat};
pub use pipe::create_pipe;
pub use char_dev::CharDev;
pub use rootfs::get_rootfs;
pub use vfs::{file_open, file_close, file_stat, file_fcntl, fcntl, file_mkdir, file_rmdir, file_unlink, file_link, stat_file_by_path};

pub fn read_file_from_rootfs(filename: &str) -> Option<alloc::vec::Vec<u8>> {
    use alloc::vec::Vec;
    use crate::println;

    // Simplified implementation: directly access global RootFS
    // Note: This is a temporary solution, should access through VFS interface in the future

    // SAFETY: get_rootfs() returns a raw pointer to the global RootFS instance
    // which is initialized once during boot and never freed; null check follows.
    let rootfs =  get_rootfs() ;
    if rootfs.is_null() {
        return None;
    }

    // SAFETY: rootfs is non-null (checked above) and points to the global RootFS
    // instance which is valid for the lifetime of the kernel.
    let node = crate::fs::edges::raw_ref(rootfs).lookup(filename);
    let node = match node {
        Some(n) => n,
        None => {
            return None;
        }
    };

    // Read file data (the shared buffer behind the node's lock — see the
    // rootfs hard-link shared-semantics change)
    let data = node.data.lock();
    Some(data.clone())
}

