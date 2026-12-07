//! Stub device readiness (tests/stub_devices.rs).
//!
//! /dev/bbox, /dev/tun, /dev/fuse, /dev/xpm, /dev/dec and
//! /dev/sched_rtg_ctrl are node-only stubs: a read returns EOF, a write is
//! swallowed, and the node is never poll-ready. They used to share the
//! /dev/null operations, whose poll mask is always readable. hiview's event
//! server polls /dev/bbox for kernel fault events and reads only what poll
//! reports: with the always-ready mask every epoll_wait reported the node,
//! the read returned EOF, one "the data length=0 is invalid" warning was
//! logged and the next wait returned at once: 160k rounds a second, a CPU
//! burned for the whole boot and the hilog buffer flushed by the warnings.
//! The reference driver (hievent_poll) reports POLLIN only while its ring
//! holds an event.

use super::test_group_start;
use crate::fs::event_notify::poll_events::{POLLIN, POLLOUT};
use crate::fs::vfs::{file_read, file_write};

const STUBS: [&str; 6] = [
    "/dev/bbox",
    "/dev/tun",
    "/dev/fuse",
    "/dev/xpm",
    "/dev/dec",
    "/dev/sched_rtg_ctrl",
];

pub fn test_stub_devices() {
    test_group_start("devfs: stub devices are never poll-ready");

    // ---- /dev/null keeps its always-ready mask -------------------------
    match crate::fs::file_open("/dev/null", 0o2 /* O_RDWR */, 0) {
        Ok(fd) => {
            let ready = crate::fs::get_file_fd(fd)
                .map(|f| f.poll_dispatch(POLLIN | POLLOUT))
                .unwrap_or(0);
            crate::test_assert!(
                ready & (POLLIN | POLLOUT) == POLLIN | POLLOUT,
                "null: poll is always readable and writable"
            );
            // SAFETY: fd is a valid descriptor from file_open above.
            unsafe { crate::fs::close_file_fd(fd); }
        }
        Err(_) => crate::test_assert!(false, "null: open /dev/null failed"),
    }

    // ---- every stub reports no readiness, reads EOF, swallows writes ---
    for path in STUBS {
        let name = &path[5..];
        match crate::fs::file_open(path, 0o2 /* O_RDWR */ | 0o4000 /* O_NONBLOCK */, 0) {
            Ok(fd) => {
                let (ready, is_stub) = crate::fs::get_file_fd(fd)
                    .map(|f| {
                        let stub = f.get_ops().is_some_and(|o| {
                            core::ptr::eq(o as *const _, &crate::fs::devfs::STUBDEV_OPS as *const _)
                        });
                        (f.poll_dispatch(POLLIN | POLLOUT), stub)
                    })
                    .unwrap_or((POLLIN | POLLOUT, false));
                crate::test_assert!(is_stub, &alloc::format!("{}: opens on the stub ops", name));
                crate::test_assert!(
                    ready == 0,
                    &alloc::format!("{}: poll reports no readiness (POLLIN|POLLOUT -> 0)", name)
                );
                // A second round: nothing was produced in between, the
                // verdict must not change (a level-triggered poller stays
                // parked).
                let again = crate::fs::get_file_fd(fd)
                    .map(|f| f.poll_dispatch(POLLIN))
                    .unwrap_or(POLLIN);
                crate::test_assert!(again == 0, &alloc::format!("{}: still not readable", name));
                let mut rbuf = [0u8; 16];
                match file_read(fd, &mut rbuf, 16) {
                    Ok(0) => crate::test_assert!(true, &alloc::format!("{}: read returns EOF", name)),
                    r => crate::test_assert!(
                        false,
                        &alloc::format!("{}: read returns EOF, got {:?}", name, r)
                    ),
                }
                let wbuf = b"swallowed";
                match file_write(fd, wbuf, wbuf.len()) {
                    Ok(n) if n == wbuf.len() => {
                        crate::test_assert!(true, &alloc::format!("{}: write is swallowed", name))
                    }
                    r => crate::test_assert!(
                        false,
                        &alloc::format!("{}: write is swallowed, got {:?}", name, r)
                    ),
                }
                // SAFETY: fd is a valid descriptor from file_open above.
                unsafe { crate::fs::close_file_fd(fd); }
            }
            Err(e) => crate::test_assert!(false, &alloc::format!("{}: open failed, err {}", name, e)),
        }
    }
}
