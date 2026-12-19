//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Boot-time unit tests of open(2) on a symbolic link.
//!
//! `open(path, O_DIRECTORY | O_NOFOLLOW)` on a link to a directory:
//! the reference does not follow the link, and a link is not a
//! directory, so the answer is ENOTDIR (`do_open`, LOOKUP_DIRECTORY).
//! Without O_DIRECTORY, O_NOFOLLOW on a link answers ELOOP; without
//! O_NOFOLLOW the link is followed. The removal of a directory tree
//! tells a directory from a link to one with the first call (LTP's
//! `rmobj`: lchown03, mknod07, mknodat02 left their temporary directory
//! behind on the link that loops into its parent).
//!
//! Runs on the boot task (root), so the permission gates pass.

use super::{test_fail, test_group_start, test_pass};
use crate::errno::constants::{ELOOP, ENOTDIR};
use crate::fs::file::FileFlags;

fn expect_errno(name: &str, r: Result<usize, i32>, want: i32) {
    match r {
        Err(e) if e == -want => test_pass(name),
        Err(e) => test_fail(name, &alloc::format!("got errno {}", -e)),
        Ok(fd) => {
            let _ = crate::fs::close_file_fd(fd);
            test_fail(name, "opened");
        }
    }
}

fn expect_fd(name: &str, r: Result<usize, i32>) {
    match r {
        Ok(fd) => {
            let _ = crate::fs::close_file_fd(fd);
            test_pass(name);
        }
        Err(e) => test_fail(name, &alloc::format!("errno {}", -e)),
    }
}

pub fn test_open_nofollow() {
    const MP: &str = "/tmp/nofollowtest";
    const O_DIRECTORY: u32 = FileFlags::O_DIRECTORY;
    const O_NOFOLLOW: u32 = FileFlags::O_NOFOLLOW;

    test_group_start("open-nofollow");

    match crate::fs::mount::do_mount("none", MP, "tmpfs", 0, None) {
        Ok(()) => test_pass("tmpfs mount /tmp/nofollowtest"),
        Err(e) => {
            test_fail("tmpfs mount /tmp/nofollowtest", &alloc::format!("errno {}", -e));
            return;
        }
    }
    let dir = alloc::format!("{}/d", MP);
    let todir = alloc::format!("{}/d/todir", MP);
    let todir2 = alloc::format!("{}/todir2", MP);
    let file = alloc::format!("{}/f", MP);
    let tofile = alloc::format!("{}/tofile", MP);

    let made = [
        ("mkdir d", crate::fs::vfs::vfs_mkdir(&dir, 0o755)),
        ("create f", crate::fs::vfs::file_open(&file, FileFlags::O_CREAT | FileFlags::O_WRONLY, 0o644).map(|fd| {
            let _ = crate::fs::close_file_fd(fd);
        })),
        ("symlink d/todir -> ../d", crate::fs::vfs::vfs_symlink(&todir, "../d")),
        ("symlink todir2 -> d", crate::fs::vfs::vfs_symlink(&todir2, "d")),
        ("symlink tofile -> f", crate::fs::vfs::vfs_symlink(&tofile, "f")),
    ];
    for (what, r) in made {
        match r {
            Ok(()) => test_pass(what),
            Err(e) => {
                test_fail(what, &alloc::format!("errno {}", -e));
                return;
            }
        }
    }

    // The calls of the removal of a directory tree: a link is not a
    // directory, whatever it points to and however it is spelled.
    expect_errno(
        "open(link to a directory, O_DIRECTORY | O_NOFOLLOW) is ENOTDIR",
        crate::fs::vfs::file_opendir(&todir, O_DIRECTORY | O_NOFOLLOW),
        ENOTDIR,
    );
    expect_errno(
        "open(link to a directory through the link, O_DIRECTORY | O_NOFOLLOW) is ENOTDIR",
        crate::fs::vfs::file_opendir(&todir2, O_DIRECTORY | O_NOFOLLOW),
        ENOTDIR,
    );
    expect_errno(
        "open(link to a file, O_DIRECTORY | O_NOFOLLOW) is ENOTDIR",
        crate::fs::vfs::file_opendir(&tofile, O_DIRECTORY | O_NOFOLLOW),
        ENOTDIR,
    );
    expect_errno(
        "open(a file, O_DIRECTORY | O_NOFOLLOW) is ENOTDIR",
        crate::fs::vfs::file_opendir(&file, O_DIRECTORY | O_NOFOLLOW),
        ENOTDIR,
    );

    // Without O_DIRECTORY the link itself is the answer to O_NOFOLLOW.
    expect_errno(
        "open(link to a directory, O_NOFOLLOW) is ELOOP",
        crate::fs::vfs::file_open(&todir, O_NOFOLLOW, 0),
        ELOOP,
    );
    expect_errno(
        "open(link to a file, O_NOFOLLOW) is ELOOP",
        crate::fs::vfs::file_open(&tofile, O_NOFOLLOW, 0),
        ELOOP,
    );

    // Without O_NOFOLLOW the link is followed.
    expect_fd(
        "open(link to a directory, O_DIRECTORY) opens the directory",
        crate::fs::vfs::file_opendir(&todir, O_DIRECTORY),
    );
    expect_fd(
        "open(link to a file) opens the file",
        crate::fs::vfs::file_open(&tofile, 0, 0),
    );
    expect_fd(
        "open(the directory itself, O_DIRECTORY | O_NOFOLLOW) opens it",
        crate::fs::vfs::file_opendir(&dir, O_DIRECTORY | O_NOFOLLOW),
    );
}
