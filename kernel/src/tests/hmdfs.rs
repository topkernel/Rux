//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! hmdfs (fs/hmdfs.rs): the local device's view of a lower directory.
//!
//! The rows pin the reference layout with no peer and no cloud device:
//! the mount root lists `device_view` (and the two merge views with the
//! `merge` option), `device_view` lists `local` and `cloud`, and the
//! entries that name the lower directory resolve to the lower
//! directory's own inode (a write through the view is the lower's).
//! Plus the option parsing (EINVAL/ERANGE rules), the view directories'
//! mode and owner, statfs (the hmdfs type over the lower's numbers) and
//! a bind mount of a view directory.

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::string::String;
use alloc::sync::Arc;
use crate::fs::dentry::DArc;
use crate::fs::inode::IArc;
use alloc::vec::Vec;

use super::{test_fail, test_group_start, test_pass};

const EINVAL: i32 = 22;
const ERANGE: i32 = 75;
const ENOENT: i32 = 2;
const ENOTDIR: i32 = 20;
const S_IFDIR: u32 = 0o0040000;

fn mkdir(path: &str) {
    let _ = crate::fs::vfs::vfs_mkdir(path, 0o755);
}

/// Write a file through the VFS (created when absent).
fn write_file(path: &str, data: &[u8]) {
    if let Ok(fd) = crate::fs::vfs::file_open(
        path,
        crate::fs::FileFlags::O_WRONLY | crate::fs::FileFlags::O_CREAT,
        0o644,
    ) {
        let _ = crate::fs::vfs::file_write(fd, data, data.len());
        let _ = crate::fs::vfs::file_close(fd);
    }
}

/// Read a whole file through the VFS; None when it cannot be opened.
fn read_file(path: &str) -> Option<Vec<u8>> {
    let fd = crate::fs::vfs::file_open(path, crate::fs::FileFlags::O_RDONLY, 0).ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 128];
    let count = buf.len();
    loop {
        match crate::fs::vfs::file_read(fd, &mut buf, count) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    let _ = crate::fs::vfs::file_close(fd);
    Some(out)
}

/// Sorted entry names of a directory (the dot pair excluded).
fn names(dir: &str) -> Option<Vec<Vec<u8>>> {
    let fd = crate::fs::vfs::file_opendir(dir, 0).ok()?;
    let mut out = Vec::new();
    let mut buf = [0u8; 1024];
    let count = buf.len();
    let mut clean = true;
    loop {
        match crate::fs::vfs::file_getdents64(fd, &mut buf, count) {
            Ok(0) => break,
            Ok(total) => {
                let mut off = 0usize;
                while off + 19 <= total {
                    let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
                    if reclen < 19 || off + reclen > total {
                        clean = false;
                        break;
                    }
                    let name = &buf[off + 19..off + reclen];
                    let name = name.split(|&b| b == 0).next().unwrap_or(&[]).to_vec();
                    if name != b"." && name != b".." {
                        out.push(name);
                    }
                    off += reclen;
                }
                if !clean {
                    break;
                }
            }
            Err(_) => {
                clean = false;
                break;
            }
        }
    }
    let _ = crate::fs::vfs::file_close(fd);
    if clean {
        out.sort();
        Some(out)
    } else {
        None
    }
}

/// The names of `dir` as a sorted list of '/'-joined strings.
fn names_str(dir: &str) -> Option<String> {
    let list = names(dir)?;
    Some(
        list.iter()
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

fn inode_of(path: &str) -> Option<IArc> {
    crate::fs::vfs::path_lookup(path, 0).ok()?.inode
}

fn lookup_err(path: &str) -> i32 {
    match crate::fs::vfs::path_lookup(path, 0) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

/// (mode, uid, gid) as stat(2) reports them.
fn stat_of(path: &str) -> Option<(u32, u32, u32)> {
    let mut st = crate::fs::Stat::new();
    crate::fs::vfs::vfs_stat(path, &mut st).ok()?;
    Some((st.st_mode, st.st_uid, st.st_gid))
}

/// statfs(2) f_type of the filesystem backing `path`.
fn fstype_of(path: &str) -> Option<u64> {
    let inode = inode_of(path)?;
    let mut buf = crate::syscall::file::Statfs::default();
    crate::syscall::file::fill_statfs_for_inode(&inode, &mut buf);
    Some(buf.f_type)
}

/// `got` is what the lookup and mount helpers return: 0, or the kernel's
/// Errno, which is the negative errno. `want` is the positive constant.
fn errno(got: i32, want: i32, name: &str) {
    if got == -want {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("got {}, want {}", got, -want));
    }
}

fn same<T>(a: &Option<T>, b: &Option<T>, name: &str)
where
    T: PartialEq + alloc::fmt::Debug,
{
    if a == b {
        test_pass(name);
    } else {
        test_fail(name, &alloc::format!("got {:?}, want {:?}", a, b));
    }
}

/// mount_instance() error of (source, data); 0 when it builds a root.
fn mount_err(source: &str, data: Option<&str>) -> i32 {
    match crate::fs::hmdfs::mount_instance(source, data) {
        Ok(_) => 0,
        Err(e) => e,
    }
}

pub fn test_hmdfs() {
    test_group_start("hmdfs");

    let base = "/tmp/hmdfstest";
    let _ = crate::fs::mount::do_mount("none", base, "tmpfs", 0, None);
    let lower = String::from("/tmp/hmdfstest/lower");
    let lower_data = String::from("/tmp/hmdfstest/lower/data");
    mkdir(&lower);
    mkdir(&lower_data);
    write_file("/tmp/hmdfstest/lower/data/f", b"hi");

    // ---- 1. option parsing and lower resolution ------------------------
    errno(mount_err(&lower, None), EINVAL, "hmdfs: no option string is EINVAL");
    errno(mount_err(&lower, Some("user_id=100,ra_pages=512")), EINVAL, "hmdfs: no local_dst is EINVAL");
    errno(mount_err(&lower, Some("local_dst=/x,bogus")), EINVAL, "hmdfs: unknown option is EINVAL");
    errno(mount_err(&lower, Some("local_dst=/x,ra_pages=abc")), EINVAL, "hmdfs: bad ra_pages is EINVAL");
    errno(mount_err(&lower, Some("local_dst=/x,ra_pages=")), EINVAL, "hmdfs: empty ra_pages is EINVAL");
    errno(mount_err(&lower, Some("local_dst=/x,ra_pages=99999999999999999999")), ERANGE, "hmdfs: ra_pages overflow is ERANGE");
    errno(mount_err(&lower, Some("local_dst=/x,user_id=4294967296")), ERANGE, "hmdfs: user_id overflow is ERANGE");
    errno(mount_err(&lower, Some("ra_pages")), EINVAL, "hmdfs: value option without '=' is EINVAL");
    errno(mount_err(&lower, Some(&"a".repeat(4096))), EINVAL, "hmdfs: a page-sized option string is EINVAL");
    errno(mount_err("/tmp/hmdfstest/nope", Some("local_dst=/x")), ENOENT, "hmdfs: missing source is ENOENT");
    errno(mount_err("/tmp/hmdfstest/lower/data/f", Some("local_dst=/x")), ENOTDIR, "hmdfs: file source is ENOTDIR");
    errno(
        mount_err(
            &lower,
            Some("local_dst=/x,cache_dir=/c/,cloud_dir=/d,sensitive,no_offline_stash,no_dentry_cache,merge,cloud_disk,user_id=100,ra_pages=512,,"),
        ),
        0,
        "hmdfs: every option parses",
    );
    errno(mount_err(&lower, Some("local_dst=")), 0, "hmdfs: empty local_dst parses");

    // ---- 2. mount with merge: the view layout --------------------------
    let mp = String::from("/tmp/hmdfstest/m");
    mkdir(&mp);
    let data = alloc::format!("local_dst={mp},user_id=100,ra_pages=512,cache_dir=/tmp/hmdfstest/cache/,cloud_dir=/tmp/hmdfstest/cloud,merge");
    if let Err(e) = crate::fs::mount::do_mount(&lower, &mp, "hmdfs", 0, Some(&data)) {
        test_fail("hmdfs: mount with merge", &alloc::format!("errno {}", -e));
        return;
    }
    test_pass("hmdfs: mount with merge");
    let view = alloc::format!("{mp}/device_view");
    let local = alloc::format!("{view}/local");
    same(&names_str(&mp), &Some(String::from("cloud_merge_view/device_view/merge_view")), "hmdfs: root lists the views");
    same(&names_str(&view), &Some(String::from("cloud/local")), "hmdfs: device_view lists local and cloud");
    same(&names_str(&alloc::format!("{view}/cloud")), &Some(String::new()), "hmdfs: cloud is empty without a cloud device");
    same(&names_str(&local), &names_str(&lower), "hmdfs: local lists the lower directory");
    same(&read_file(&alloc::format!("{local}/data/f")), &Some(b"hi".to_vec()), "hmdfs: local serves the lower file");
    same(&read_file(&alloc::format!("{mp}/merge_view/data/f")), &Some(b"hi".to_vec()), "hmdfs: merge_view serves the lower file");
    same(&read_file(&alloc::format!("{mp}/cloud_merge_view/data/f")), &Some(b"hi".to_vec()), "hmdfs: cloud_merge_view serves the lower file");
    let lower_inode = inode_of(&lower);
    let views_alias = [
        (alloc::format!("{mp}/merge_view"), "merge_view"),
        (alloc::format!("{mp}/cloud_merge_view"), "cloud_merge_view"),
        (local.clone(), "local"),
    ];
    for (path, what) in views_alias.iter() {
        let same_inode = match (inode_of(path), lower_inode.as_ref()) {
            (Some(a), Some(b)) => IArc::ptr_eq(&a, b),
            _ => false,
        };
        if same_inode {
            test_pass(&alloc::format!("hmdfs: {what} is the lower directory's inode"));
        } else {
            test_fail(&alloc::format!("hmdfs: {what} is the lower directory's inode"), "different inode");
        }
    }
    for (path, what) in [
        (alloc::format!("{mp}/nope"), "root"),
        (alloc::format!("{view}/nope"), "device_view"),
        (alloc::format!("{view}/cloud/nope"), "cloud"),
        (alloc::format!("{mp}/merge_view/nope"), "merge_view"),
    ] {
        errno(lookup_err(&path), ENOENT, &alloc::format!("hmdfs: unknown name under {what} is ENOENT"));
    }
    let dv_twice = match (inode_of(&view), inode_of(&view)) {
        (Some(a), Some(b)) => IArc::ptr_eq(&a, &b),
        _ => false,
    };
    if dv_twice {
        test_pass("hmdfs: one inode object per view directory");
    } else {
        test_fail("hmdfs: one inode object per view directory", "two objects");
    }

    // ---- 3. mode and owner of the view directories ---------------------
    same(&stat_of(&mp), &Some((S_IFDIR | 0o750, 1008, 1008)), "hmdfs: root is 0750 1008:1008");
    same(&stat_of(&view), &Some((S_IFDIR | 0o750, 1008, 1008)), "hmdfs: device_view is 0750 1008:1008");
    same(&stat_of(&alloc::format!("{view}/cloud")), &Some((S_IFDIR | 0o770, 1008, 1008)), "hmdfs: cloud is 0770 1008:1008");

    // ---- 4. statfs: the hmdfs type over the lower's type ----------------
    let magic = crate::fs::hmdfs::HMDFS_SUPER_MAGIC;
    same(&fstype_of(&mp), &Some(magic), "hmdfs: statfs of the root is the hmdfs type");
    same(&fstype_of(&view), &Some(magic), "hmdfs: statfs of device_view is the hmdfs type");
    let tmpfs_magic = crate::fs::tmpfs::TMPFS_MAGIC as u64;
    same(&fstype_of(&local), &Some(tmpfs_magic), "hmdfs: statfs of local is the lower's type");

    // ---- 5. writes through the view are the lower's ---------------------
    write_file(&alloc::format!("{local}/data/g"), b"w");
    same(&read_file("/tmp/hmdfstest/lower/data/g"), &Some(b"w".to_vec()), "hmdfs: a file created through local is the lower's");
    same(&read_file(&alloc::format!("{mp}/merge_view/data/g")), &Some(b"w".to_vec()), "hmdfs: merge_view sees the new file");

    // ---- 6. a view directory takes no children --------------------------
    if crate::fs::vfs::vfs_mkdir(&alloc::format!("{view}/newdir"), 0o755).is_err() {
        test_pass("hmdfs: mkdir in a view directory is refused");
    } else {
        test_fail("hmdfs: mkdir in a view directory is refused", "created");
    }
    if crate::fs::vfs::file_open(
        &alloc::format!("{mp}/newfile"),
        crate::fs::FileFlags::O_WRONLY | crate::fs::FileFlags::O_CREAT,
        0o644,
    )
    .is_err()
    {
        test_pass("hmdfs: create in the view root is refused");
    } else {
        test_fail("hmdfs: create in the view root is refused", "created");
    }

    // ---- 7. chmod/chown on a view directory -----------------------------
    if crate::fs::vfs::vfs_chmod(&view, 0o770).is_ok() {
        same(&stat_of(&view), &Some((S_IFDIR | 0o770, 1008, 1008)), "hmdfs: chmod of device_view");
        let _ = crate::fs::vfs::vfs_chmod(&view, 0o750);
    } else {
        test_fail("hmdfs: chmod of device_view", "chmod failed");
    }
    if crate::fs::vfs::vfs_chown(&view, 1000, 1000, false).is_ok() {
        same(&stat_of(&view), &Some((S_IFDIR | 0o750, 1000, 1000)), "hmdfs: chown of device_view");
        let _ = crate::fs::vfs::vfs_chown(&view, 1008, 1008, false);
    } else {
        test_fail("hmdfs: chown of device_view", "chown failed");
    }

    // ---- 8. bind mount of a view directory ------------------------------
    let bind = String::from("/tmp/hmdfstest/bind");
    mkdir(&bind);
    match crate::fs::vfs::vfs_bind_mount(&view, &bind, crate::fs::mount::MntFlags::new(0), false) {
        Ok(()) => {
            test_pass("hmdfs: bind mount of device_view");
            same(&names_str(&bind), &Some(String::from("cloud/local")), "hmdfs: the bind lists local and cloud");
            same(&read_file(&alloc::format!("{bind}/local/data/f")), &Some(b"hi".to_vec()), "hmdfs: the bind serves the lower file");
            same(&fstype_of(&bind), &Some(magic), "hmdfs: statfs through the bind is the hmdfs type");
        }
        Err(e) => test_fail("hmdfs: bind mount of device_view", &alloc::format!("errno {}", -e)),
    }

    // ---- 9. without merge: only device_view -----------------------------
    let mp2 = String::from("/tmp/hmdfstest/m2");
    mkdir(&mp2);
    let data2 = alloc::format!("local_dst={mp2},user_id=100,ra_pages=512");
    match crate::fs::mount::do_mount(&lower, &mp2, "hmdfs", 0, Some(&data2)) {
        Ok(()) => {
            test_pass("hmdfs: mount without merge");
            same(&names_str(&mp2), &Some(String::from("device_view")), "hmdfs: root lists only device_view");
            errno(lookup_err(&alloc::format!("{mp2}/merge_view")), ENOENT, "hmdfs: merge_view is ENOENT without merge");
            errno(lookup_err(&alloc::format!("{mp2}/cloud_merge_view")), ENOENT, "hmdfs: cloud_merge_view is ENOENT without merge");
        }
        Err(e) => test_fail("hmdfs: mount without merge", &alloc::format!("errno {}", -e)),
    }

    // ---- 10. cloud_disk: the root is the lower directory ----------------
    let mp3 = String::from("/tmp/hmdfstest/m3");
    mkdir(&mp3);
    let data3 = alloc::format!("local_dst={mp3},user_id=100,ra_pages=512,cache_dir=/tmp/hmdfstest/cloud/,cloud_disk");
    match crate::fs::mount::do_mount(&lower, &mp3, "hmdfs", 0, Some(&data3)) {
        Ok(()) => {
            test_pass("hmdfs: mount with cloud_disk");
            let same_inode = match (inode_of(&mp3), lower_inode.as_ref()) {
                (Some(a), Some(b)) => IArc::ptr_eq(&a, b),
                _ => false,
            };
            if same_inode {
                test_pass("hmdfs: cloud_disk root is the lower directory's inode");
            } else {
                test_fail("hmdfs: cloud_disk root is the lower directory's inode", "different inode");
            }
            same(&names_str(&mp3), &names_str(&lower), "hmdfs: cloud_disk root lists the lower directory");
        }
        Err(e) => test_fail("hmdfs: mount with cloud_disk", &alloc::format!("errno {}", -e)),
    }

    // ---- 11. instances keep their own icache identity -------------------
    let (fs1, fs2) = (inode_of(&mp).map(|i| i.fs_id), inode_of(&mp2).map(|i| i.fs_id));
    if matches!((fs1, fs2), (Some(a), Some(b)) if a != b && a & 0xffff_ffff_0000_0000 == 0x484d_4453_0000_0000) {
        test_pass("hmdfs: one fs_id per mount instance");
    } else {
        test_fail("hmdfs: one fs_id per mount instance", &alloc::format!("got {:?} {:?}", fs1, fs2));
    }
}
