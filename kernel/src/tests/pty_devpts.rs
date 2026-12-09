//! The slaves of a devpts instance.
//!
//! On the reference a pty slave is a node of the devpts instance its
//! master belongs to: the open of /dev/ptmx finds the instance mounted
//! at "pts" next to the node, makes the pair and a node named by the
//! index in the instance (devpts_pty_new), and the last close of the
//! master takes the name away (devpts_pty_kill). grantpt() stats that
//! node: with an empty instance it failed, and the terminal of the
//! Ubuntu desktop could not start a shell (2026-12-09).
//!
//! The tests go through the open path, with the devpts the boot mounts
//! at /dev/pts.

use alloc::format;
use alloc::vec::Vec;
use crate::fs::dev_t::DevNo;
use crate::fs::file_close;
use crate::fs::pty::{PtyPair, PTY_SLAVE_MAJOR};
use crate::fs::file::get_file_fd;
use crate::fs::vfs::{file_read, file_write, vfs_stat};
use crate::fs::{FileFlags, Stat};
use super::{test_fail, test_group_start, test_pass};

const DEVPTS: &str = "/dev/pts";
const S_IFMT: u32 = 0o170000;
const S_IFCHR: u32 = 0o020000;

fn open(path: &str) -> Result<usize, i32> {
    crate::fs::file_open(path, FileFlags::O_RDWR | FileFlags::O_NOCTTY, 0).map_err(|e| e as i32)
}

fn errno_of(path: &str) -> Option<i32> {
    let mut st = Stat::default();
    match vfs_stat(path, &mut st) {
        Ok(()) => None,
        Err(e) => Some(e),
    }
}

/// The index of the pair behind a master descriptor.
fn index_of(fd: usize) -> Option<u32> {
    let file = get_file_fd(fd)?;
    let pair = crate::fs::edges::file_privdata_arc_ref::<PtyPair>(&file)?;
    Some(pair.index)
}

/// (mode, uid, gid, major, minor) of a path.
fn node_of(path: &str) -> Option<(u32, u32, u32, u32, u32)> {
    let mut st = Stat::default();
    vfs_stat(path, &mut st).ok()?;
    let devno = DevNo::from_user_dev(st.st_rdev);
    Some((st.st_mode, st.st_uid, st.st_gid, devno.major, devno.minor))
}

fn check_is(name: &str, holds: bool) {
    if holds {
        test_pass(name);
    } else {
        test_fail(name, "assertion failed");
    }
}

fn check_errno(name: &str, got: Option<i32>, expected: i32) {
    if got == Some(expected) {
        test_pass(name);
    } else {
        test_fail(name, &format!("got {:?}, expected errno {}", got, expected));
    }
}

/// What a descriptor reads into `out`.
fn read_all(fd: usize, out: &mut Vec<u8>) -> isize {
    let mut buf = [0u8; 64];
    match file_read(fd, &mut buf, 64) {
        Ok(n) => {
            out.extend_from_slice(&buf[..n]);
            n as isize
        }
        // The error is the negative errno already.
        Err(e) => e as isize,
    }
}

/// What a descriptor writes.
fn write_all(fd: usize, bytes: &[u8]) -> isize {
    match file_write(fd, bytes, bytes.len()) {
        Ok(n) => n as isize,
        Err(e) => e as isize,
    }
}

fn check_node(name: &str, index: u32, mode: u32, gid: u32, uid: u32) {
    match node_of(&format!("{}/{}", DEVPTS, index)) {
        Some((st_mode, st_uid, st_gid, major, minor)) => {
            let ok = st_mode & S_IFMT == S_IFCHR
                && st_mode & 0o7777 == mode
                && st_uid == uid
                && st_gid == gid
                && major == PTY_SLAVE_MAJOR
                && minor == index;
            if ok {
                test_pass(name);
            } else {
                test_fail(
                    name,
                    &format!(
                        "mode {:o}, uid {}, gid {}, device {}:{}",
                        st_mode, st_uid, st_gid, major, minor
                    ),
                );
            }
        }
        None => test_fail(name, "the slave has no name in the instance"),
    }
}

pub fn test_pty_devpts() {
    test_group_start("pty devpts");
    let uid = crate::sched::current()
        .map(|task| {
            let cred = (*task).cred();
            cred.fsuid
        })
        .unwrap_or(0);

    // 1. The open of a master makes the slave in the instance.
    let master = match open("/dev/ptmx") {
        Ok(fd) => fd,
        Err(e) => return test_fail("pty devpts", &format!("open /dev/ptmx: {}", e)),
    };
    let Some(index) = index_of(master) else {
        return test_fail("pty devpts", "the master has no pair");
    };
    check_node(
        "the slave is made in the instance: 136:index, owned by the opener, mode 0600",
        index,
        0o600,
        uid,
        uid,
    );
    let path = format!("{}/{}", DEVPTS, index);

    // 2. A fresh pair is locked (ptmx_open): the slave opens only after
    // unlockpt (TIOCSPTLCK 0), by its name, and carries both directions.
    check_errno("the slave is locked until unlockpt", open(&path).err(), -5);
    {
        let file = get_file_fd(master);
        let pair = file.as_ref().and_then(|file| crate::fs::edges::file_privdata_arc_ref::<PtyPair>(file));
        match pair {
            Some(pair) => pair.set_lock(false),
            None => return test_fail("unlockpt", "the master has no pair"),
        }
    }
    let slave = match open(&path) {
        Ok(fd) => fd,
        Err(e) => {
            test_fail("the slave opens by its name in the instance", &format!("errno {}", e));
            let _ = file_close(master);
            return;
        }
    };
    test_pass("the slave opens by its name in the instance");
    let mut got = Vec::new();
    check_is("the slave writes", write_all(slave, b"hi") == 2);
    check_is("and the master reads it", read_all(master, &mut got) == 2 && got == b"hi");
    check_is("the master writes a line", write_all(master, b"cd\n") == 3);
    got.clear();
    check_is("and the slave reads the line", read_all(slave, &mut got) == 3 && got == b"cd\n");
    let mut st = Stat::default();
    let mut reported = (0, 0);
    if crate::fs::vfs::file_stat(slave, &mut st).is_ok() {
        let devno = DevNo::from_user_dev(st.st_rdev);
        reported = (devno.major, devno.minor);
    }
    check_is(
        "fstat on the slave reports its device",
        reported == (PTY_SLAVE_MAJOR, index),
    );

    // 3. The last close of the master takes the name away; the open slave
    // is at its end.
    let _ = file_close(master);
    check_errno("the name is gone with the master", errno_of(&path), -2);
    got.clear();
    check_is("the slave still open reads its end", read_all(slave, &mut got) == 0);
    let written = write_all(slave, b"x");
    if written == -5 {
        test_pass("and does not write");
    } else {
        test_fail("and does not write", &format!("the write answered {}", written));
    }
    let _ = file_close(slave);

    // 4. The ptmx of the instance is a master of that instance too.
    let inner = match open(&format!("{}/ptmx", DEVPTS)) {
        Ok(fd) => fd,
        Err(e) => return test_fail("the ptmx of the instance opens", &format!("errno {}", e)),
    };
    test_pass("the ptmx of the instance opens");
    if let Some(inner_index) = index_of(inner) {
        check_node(
            "its slave is made in the same instance",
            inner_index,
            0o600,
            uid,
            uid,
        );
        let _ = file_close(inner);
        check_errno(
            "and is gone with it",
            errno_of(&format!("{}/{}", DEVPTS, inner_index)),
            -2,
        );
    } else {
        test_fail("its slave is made in the same instance", "the master has no pair");
        let _ = file_close(inner);
    }
    match node_of(&format!("{}/ptmx", DEVPTS)) {
        Some((st_mode, st_uid, _, major, minor)) => check_is(
            "the ptmx node: device 5:2, mode 0000, owned by the mounting task",
            st_mode & S_IFMT == S_IFCHR && st_mode & 0o7777 == 0 && (major, minor) == (5, 2) && st_uid == 0,
        ),
        None => test_fail("the ptmx node", "it has no name in the instance"),
    }

    // 5. Without an instance next to the node there is no master (ENODEV);
    // the options of the mount describe the nodes.
    if let Err(e) = crate::fs::vfs::vfs_umount(DEVPTS, false, false) {
        test_fail("pty devpts", &format!("unmount {}: {}", DEVPTS, e));
        return;
    }
    check_errno("no instance next to /dev/ptmx: the open answers ENODEV", open("/dev/ptmx").err(), -19);
    let again = crate::fs::mount::do_mount("devpts", DEVPTS, "devpts", 0, Some("gid=5,mode=620,ptmxmode=000"));
    if let Err(e) = again {
        test_fail("pty devpts", &format!("mount devpts with options: {}", e));
        let _ = crate::fs::mount::do_mount("devpts", DEVPTS, "devpts", 0, None);
        return;
    }
    let sized = open("/dev/ptmx");
    match sized {
        Ok(fd) => match index_of(fd) {
            Some(with_options) => {
                check_node(
                    "mode= and gid= of the mount describe the slave",
                    with_options,
                    0o620,
                    5,
                    uid,
                );
                let _ = file_close(fd);
            }
            None => {
                test_fail("mode= and gid= of the mount describe the slave", "the master has no pair");
                let _ = file_close(fd);
            }
        },
        Err(e) => test_fail("mode= and gid= of the mount describe the slave", &format!("errno {}", e)),
    }
    if let Err(e) = crate::fs::mount::do_mount("devpts", DEVPTS, "devpts", 0, Some("mode=abc")) {
        check_is("a malformed option is EINVAL", e == -22);
    } else {
        test_fail("a malformed option is EINVAL", "the mount succeeded");
        let _ = crate::fs::vfs::vfs_umount(DEVPTS, false, false);
    }

    // The instance of the boot again, without options.
    let _ = crate::fs::vfs::vfs_umount(DEVPTS, false, false);
    let _ = crate::fs::mount::do_mount("devpts", DEVPTS, "devpts", 0, None);
}
