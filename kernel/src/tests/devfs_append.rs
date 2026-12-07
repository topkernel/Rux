//! Boot-time unit tests for append-mode and in-place writes on devfs
//! (devtmpfs) regular files.
//!
//! `devfs_file_write` used to take the write position from the descriptor
//! alone. An O_APPEND descriptor therefore wrote at position 0 on every
//! write (each `>> file` rewrote the top of the file), and every write
//! stored off+len as the file size, so a write landing inside the file
//! shrank it. Both are checked here on a devtmpfs instance in the live
//! VFS, through the same kernel-side file API the syscall wrappers call.

use super::{test_fail, test_group_start, test_pass};
use crate::fs::vfs::{file_close, file_mkdir, file_open, file_read, file_stat, file_unlink, file_write};

// O_WRONLY | O_CREAT | O_TRUNC ; the same with O_APPEND ; O_RDWR ; O_RDONLY.
const O_WCT: u32 = 0o1 | 0o100 | 0o1000;
const O_WCA: u32 = 0o1 | 0o100 | 0o2000;
const O_RW: u32 = 0o2;
const O_RO: u32 = 0o0;

const MP: &str = "/tmp/devfs-append";
const F: &str = "/tmp/devfs-append/app.txt";

fn read_all(path: &str) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::new();
    if let Ok(fd) = file_open(path, O_RO, 0) {
        let mut b = [0u8; 64];
        let cap = b.len();
        while let Ok(n) = file_read(fd, &mut b, cap) {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&b[..n]);
        }
        let _ = file_close(fd);
    }
    out
}

fn size_of(path: &str) -> i64 {
    let mut st = crate::fs::Stat::default();
    match file_open(path, O_RO, 0) {
        Ok(fd) => {
            let r = file_stat(fd, &mut st);
            let _ = file_close(fd);
            if r.is_ok() {
                st.st_size
            } else {
                -1
            }
        }
        Err(_) => -1,
    }
}

fn check(name: &str, want: &[u8]) {
    let got = read_all(F);
    if got == want {
        test_pass(name);
    } else {
        test_fail(
            name,
            &alloc::format!("got {:?}, want {:?}", alloc::string::String::from_utf8_lossy(&got), alloc::string::String::from_utf8_lossy(want)),
        );
    }
    let name_size = alloc::format!("{} (size)", name);
    if size_of(F) == want.len() as i64 {
        test_pass(&name_size);
    } else {
        test_fail(&name_size, &alloc::format!("st_size {}", size_of(F)));
    }
}

pub fn test_devfs_append() {
    test_group_start("devfs-append");

    match file_mkdir(MP, 0o755) {
        Ok(()) => test_pass("mkdir devfs mountpoint"),
        Err(_) => test_pass("mkdir devfs mountpoint (existing)"),
    }
    match crate::fs::mount::do_mount("none", MP, "devtmpfs", 0, None) {
        Ok(()) => test_pass("devtmpfs mount"),
        Err(e) => {
            test_fail("devtmpfs mount", &alloc::format!("errno {}", -e));
            return;
        }
    }

    // ---- 1. base content -------------------------------------------------
    let mut ok = false;
    if let Ok(fd) = file_open(F, O_WCT, 0o644) {
        ok = file_write(fd, b"line1\n", 6) == Ok(6);
        let _ = file_close(fd);
    }
    if ok {
        test_pass("create + write");
    } else {
        test_fail("create + write", "open/write failed");
        return;
    }

    // ---- 2. each fresh O_APPEND descriptor lands at the current end ------
    for (i, s) in [b"line22\n".as_slice(), b"line333\n"].iter().enumerate() {
        let name = alloc::format!("append descriptor #{}", i + 1);
        match file_open(F, O_WCA, 0o644) {
            Ok(fd) => {
                let r = file_write(fd, s, s.len());
                let _ = file_close(fd);
                if r == Ok(s.len()) {
                    test_pass(&name);
                } else {
                    test_fail(&name, &alloc::format!("{:?}", r));
                }
            }
            Err(e) => test_fail(&name, &alloc::format!("errno {}", -e)),
        }
    }
    check("content after two appends", b"line1\nline22\nline333\n");

    // ---- 3. the same append descriptor, twice in a row -------------------
    let name = "append twice on one descriptor";
    match file_open(F, O_WCA, 0o644) {
        Ok(fd) => {
            let r1 = file_write(fd, b"a\n", 2);
            let r2 = file_write(fd, b"b\n", 2);
            let _ = file_close(fd);
            if r1 == Ok(2) && r2 == Ok(2) {
                test_pass(name);
            } else {
                test_fail(name, &alloc::format!("{:?} {:?}", r1, r2));
            }
        }
        Err(e) => test_fail(name, &alloc::format!("errno {}", -e)),
    }
    check("content after one-descriptor appends", b"line1\nline22\nline333\na\nb\n");

    // ---- 4. a write inside the file keeps the size -----------------------
    if let Ok(fd) = file_open(F, O_RW, 0) {
        let _ = file_write(fd, b"xy", 2);
        let _ = file_close(fd);
    }
    let mut want = b"line1\nline22\nline333\na\nb\n".to_vec();
    want[..2].copy_from_slice(b"xy");
    check("in-place write keeps the size", &want);

    let _ = file_unlink(F);
}
