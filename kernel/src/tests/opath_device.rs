//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! An `O_PATH` descriptor names a path and opens nothing
//! (tests/opath_device.rs) — also when the path is a device node that has
//! no driver.
//!
//! Until 2026-12-08 the open path asked every device node for its driver
//! before it looked at `O_PATH`, and a node without one answered ENXIO to
//! an `O_PATH` open too. The service manager of Ubuntu 24.04 binds its
//! inaccessible node (a character device 0:0) over `/dev/kmsg` and then
//! opens the same path `O_PATH` again to make the bind read-only: every
//! service with `ProtectKernelLogs=yes` died with 226/NAMESPACE ("Failed to
//! set up mount namespacing: /dev/kmsg: No such device or address").
//!
//! The reference (fs/open.c, do_dentry_open) returns for `O_PATH` before
//! the file operations are taken and before ->open() runs; ->open() is
//! where chrdev_open answers ENXIO for a device number without a driver.
//!
//! The node is made on a tmpfs, as tests/tmpfs_mknod.rs does: a char node
//! there reaches its driver through the device registry by device number,
//! and a number nothing registered is a node without a driver. Runs on the
//! boot task (root), so the CAP_MKNOD gate passes.

use alloc::sync::Arc;
use crate::fs::inode::IArc;

use super::test_group_start;
use crate::fs::dev_t::DevNo;
use crate::fs::file::FileFlags;
use crate::fs::inode::InodeMode;
use crate::fs::vfs::{file_open, file_read, path_lookup};

const MOUNT: &str = "/tmp/opath-node";
const NODE: &str = "/tmp/opath-node/node";
const DEVNO: DevNo = DevNo::new(240, 191);

/// Does the descriptor name `path`: the same inode object, a char device?
fn names(fd: usize, path: &str) -> bool {
    let file = match crate::fs::get_file_fd(fd) {
        Some(f) => f,
        None => return false,
    };
    let looked_up = match path_lookup(path, 0) {
        Ok(p) => p,
        Err(_) => return false,
    };
    match (file.get_inode(), looked_up.inode) {
        (Some(a), Some(b)) => IArc::ptr_eq(a, &b) && a.mode.is_char_device(),
        _ => false,
    }
}

/// Does the descriptor carry no file operations?
fn no_ops(fd: usize) -> bool {
    crate::fs::get_file_fd(fd).is_some_and(|f| f.get_ops().is_none())
}

pub fn test_opath_device() {
    test_group_start("open: an O_PATH descriptor of a device node without a driver");

    // The premise: nothing answers this device number.
    crate::test_assert!(
        crate::fs::devfs::registry::get_char_device_ops(DEVNO).is_none(),
        "the device number 240:191 has no driver"
    );
    if let Err(e) = crate::fs::mount::do_mount("none", MOUNT, "tmpfs", 0, None) {
        crate::tests::test_fail("the tmpfs is mounted", &alloc::format!("do_mount: {}", -e));
        return;
    }
    let made = crate::fs::vfs::vfs_mknod(
        NODE,
        InodeMode::S_IFCHR | 0o600,
        DEVNO.to_user_dev(),
    );
    if let Err(e) = made {
        crate::tests::test_fail("the node is made", &alloc::format!("vfs_mknod: {}", -e));
        return;
    }

    // --- an ordinary open reaches for the device and fails ---
    for (flags, how) in [
        (FileFlags::O_RDONLY, "O_RDONLY"),
        (FileFlags::O_RDONLY | FileFlags::O_NONBLOCK, "O_RDONLY|O_NONBLOCK"),
        (FileFlags::O_RDWR, "O_RDWR"),
    ] {
        match file_open(NODE, flags, 0) {
            Ok(fd) => {
                let _ = crate::fs::close_file_fd(fd);
                crate::test_assert!(
                    false,
                    &alloc::format!("{how}: an ordinary open of the node fails with ENXIO (it succeeded)")
                );
            }
            Err(e) => crate::test_assert_eq!(
                e,
                crate::errno::Errno::NoSuchDeviceOrAddress.as_neg_i32(),
                &alloc::format!("{how}: an ordinary open of the node fails with ENXIO")
            ),
        }
    }

    // --- O_PATH names the node and opens nothing ---
    for (flags, how) in [
        (FileFlags::O_PATH | FileFlags::O_CLOEXEC, "O_PATH|O_CLOEXEC"),
        (
            FileFlags::O_PATH | FileFlags::O_CLOEXEC | FileFlags::O_NOFOLLOW,
            "O_PATH|O_CLOEXEC|O_NOFOLLOW",
        ),
    ] {
        match file_open(NODE, flags, 0) {
            Ok(fd) => {
                crate::test_assert!(true, &alloc::format!("{how}: the open succeeds"));
                crate::test_assert!(
                    names(fd, NODE),
                    &alloc::format!("{how}: the descriptor names the device node")
                );
                crate::test_assert!(
                    no_ops(fd),
                    &alloc::format!("{how}: the descriptor carries no file operations")
                );
                let mut buf = [0u8; 1];
                match file_read(fd, &mut buf, 1) {
                    Err(e) => crate::test_assert_eq!(
                        e,
                        crate::errno::Errno::BadFileNumber.as_neg_i32(),
                        &alloc::format!("{how}: a read on the descriptor is EBADF")
                    ),
                    Ok(n) => crate::test_assert!(
                        false,
                        &alloc::format!("{how}: a read on the descriptor is EBADF, it returned {n}")
                    ),
                }
                let _ = crate::fs::close_file_fd(fd);
            }
            Err(e) => crate::test_assert!(
                false,
                &alloc::format!("{how}: the open succeeds (errno {})", -e)
            ),
        }
    }

    // --- a node with a driver: the same descriptor, no contact with it ---
    match file_open("/dev/null", FileFlags::O_PATH | FileFlags::O_CLOEXEC, 0) {
        Ok(fd) => {
            crate::test_assert!(names(fd, "/dev/null"), "/dev/null: the O_PATH descriptor names the node");
            crate::test_assert!(no_ops(fd), "/dev/null: the O_PATH descriptor carries no file operations");
            let _ = crate::fs::close_file_fd(fd);
        }
        Err(e) => crate::test_assert!(
            false,
            &alloc::format!("/dev/null: the O_PATH open succeeds (errno {})", -e)
        ),
    }

    // --- the node is gone again ---
    match crate::fs::vfs::vfs_unlink(NODE) {
        Ok(()) => crate::test_assert!(path_lookup(NODE, 0).is_err(), "the node is removed again"),
        Err(e) => crate::test_assert!(
            false,
            &alloc::format!("the node is removed again (vfs_unlink: {})", -e)
        ),
    }
}
