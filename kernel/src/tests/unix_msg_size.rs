//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The size of the next message on an AF_UNIX socket
//! (tests/unix_msg_size.rs).
//!
//! systemd sizes the next datagram before it receives it: a receive of
//! zero bytes with MSG_PEEK|MSG_TRUNC, and FIONREAD when that answers 0.
//! Both answered 0 for every AF_UNIX socket until 2026-12-09, which
//! systemd takes for a peer that has gone away: systemd-udevd dropped
//! every udevadm control message for that reason (log level, reload and
//! ping had no effect).
//!
//! The checks are the reference's: af_unix.c __unix_dgram_recvmsg
//! ("err = (flags & MSG_TRUNC) ? skb->len - skip : size") and
//! unix_inq_len. Every wait is non-blocking. Runs on the boot task,
//! which has a descriptor table.

use alloc::sync::Arc;

use super::test_group_start;
use crate::fs::file_close;
use crate::net::unix::{
    unix_inq_len, unix_recv_ctl, unix_send, unix_socket_from_fd, unix_socketpair, UnixSocket,
};

const SOCK_STREAM: i32 = 1;
const SOCK_SEQPACKET: i32 = 5;
const SOCK_DGRAM: i32 = 2;
const MSG_PEEK: u64 = 0x02;
const MSG_TRUNC: u64 = 0x20;
const MSG_DONTWAIT: u64 = 0x40;
const EAGAIN: i64 = -11;

/// recv(fd, NULL, 0, flags): the entry point of systemd's size probe.
fn probe(fd: usize, flags: u64) -> i64 {
    crate::syscall::network::sys_recvfrom([fd as u64, 0, 0, flags, 0, 0])
}

fn send(sock: &Arc<UnixSocket>, bytes: &[u8]) -> Result<usize, i32> {
    unix_send(
        sock,
        bytes.to_vec(),
        alloc::vec::Vec::new(),
        None,
        None,
        true,
        None,
    )
}

/// One datagram-like pair (DGRAM or SEQPACKET): the size probe and FIONREAD
/// against the reference's answers.
fn record_sockets(kind: i32, kind_name: &str, seqpacket: bool) {
    let (a, b) = match unix_socketpair(kind) {
        Ok(pair) => pair,
        Err(e) => {
            crate::tests::test_fail(
                "the size probe on an AF_UNIX record socket",
                &alloc::format!("{} socketpair failed: {}", kind_name, e),
            );
            return;
        }
    };
    let (sa, sb) = match (unix_socket_from_fd(a), unix_socket_from_fd(b)) {
        (Some(sa), Some(sb)) => (sa, sb),
        _ => {
            let _ = file_close(a);
            let _ = file_close(b);
            crate::tests::test_fail("the size probe on an AF_UNIX record socket", "socket resolve failed");
            return;
        }
    };

    // --- an empty queue ---
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT),
        EAGAIN,
        &alloc::format!("{}: the size probe on an empty queue is EAGAIN", kind_name)
    );
    crate::test_assert_eq!(
        unix_inq_len(&sa),
        Ok(0),
        &alloc::format!("{}: FIONREAD on an empty queue is 0", kind_name)
    );

    // --- one record ---
    crate::test_assert_eq!(send(&sb, b"four"), Ok(4), &alloc::format!("{}: a record is sent", kind_name));
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC),
        4,
        &alloc::format!("{}: the size probe answers the record's length", kind_name)
    );
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC),
        4,
        &alloc::format!("{}: the size probe leaves the record queued", kind_name)
    );
    crate::test_assert_eq!(
        probe(a, MSG_PEEK),
        0,
        &alloc::format!("{}: the size probe without MSG_TRUNC answers 0", kind_name)
    );
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(4), &alloc::format!("{}: FIONREAD counts the record", kind_name));

    // --- a second, longer record behind it ---
    crate::test_assert_eq!(send(&sb, &[7u8; 276]), Ok(276), "the second record is sent");
    // The reference's unix_inq_len: a datagram socket names its first
    // record, a seqpacket socket sums what is queued.
    crate::test_assert_eq!(
        unix_inq_len(&sa),
        Ok(if seqpacket { 280 } else { 4 }),
        &alloc::format!("{}: FIONREAD with two records", kind_name)
    );
    crate::test_assert_eq!(probe(a, MSG_PEEK | MSG_TRUNC), 4, "the size probe names the first record");

    // --- a receive of zero bytes consumes a record ---
    crate::test_assert_eq!(probe(a, 0), 0, &alloc::format!("{}: a zero-length receive answers 0", kind_name));
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC),
        276,
        &alloc::format!("{}: the next record is at the front now", kind_name)
    );
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(276), &alloc::format!("{}: the zero-length receive consumed the first record", kind_name));

    // --- the next record, then the empty queue again ---
    let mut buf = [0u8; 512];
    let got = unix_recv_ctl(&sa, &mut buf, true, None, false);
    crate::test_assert!(
        matches!(&got, Ok(r) if r.len == 276 && buf[..276] == [7u8; 276] && !r.truncated),
        &alloc::format!("{}: the second record is received whole", kind_name)
    );
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(0), &alloc::format!("{}: the queue is empty again", kind_name));
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT),
        EAGAIN,
        &alloc::format!("{}: the size probe on the drained queue is EAGAIN", kind_name)
    );

    // --- a record longer than the buffer: the receive reports the whole length ---
    crate::test_assert_eq!(send(&sb, &[9u8; 600]), Ok(600), "a long record is sent");
    let got = unix_recv_ctl(&sa, &mut buf[..100], true, None, false);
    crate::test_assert!(
        matches!(&got, Ok(r) if r.len == 100 && r.orig_len == 600 && r.truncated),
        &alloc::format!("{}: a short receive reports 100 of 600 bytes", kind_name)
    );

    // --- a zero-length record is a record ---
    crate::test_assert_eq!(send(&sb, b""), Ok(0), &alloc::format!("{}: a zero-length record is sent", kind_name));
    crate::test_assert_eq!(probe(a, MSG_PEEK | MSG_TRUNC), 0, &alloc::format!("{}: the size probe answers 0 for it", kind_name));
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT),
        0,
        &alloc::format!("{}: the zero-length record is still queued", kind_name)
    );
    crate::test_assert_eq!(probe(a, 0), 0, &alloc::format!("{}: the zero-length receive consumes it", kind_name));
    crate::test_assert_eq!(
        probe(a, MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT),
        EAGAIN,
        &alloc::format!("{}: nothing is left after it", kind_name)
    );

    let _ = file_close(a);
    let _ = file_close(b);
}

/// A stream socket has no records: FIONREAD counts the bytes queued.
fn stream_bytes() {
    let (a, b) = match unix_socketpair(SOCK_STREAM) {
        Ok(pair) => pair,
        Err(e) => {
            crate::tests::test_fail("FIONREAD on a stream socket", &alloc::format!("socketpair failed: {}", e));
            return;
        }
    };
    let (sa, sb) = match (unix_socket_from_fd(a), unix_socket_from_fd(b)) {
        (Some(sa), Some(sb)) => (sa, sb),
        _ => {
            let _ = file_close(a);
            let _ = file_close(b);
            crate::tests::test_fail("FIONREAD on a stream socket", "socket resolve failed");
            return;
        }
    };
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(0), "FIONREAD on an empty stream socket is 0");
    crate::test_assert_eq!(send(&sb, b"abc"), Ok(3), "the stream sends three bytes");
    crate::test_assert_eq!(send(&sb, b"de"), Ok(2), "the stream sends two more");
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(5), "FIONREAD on a stream socket sums the bytes queued");
    crate::test_assert_eq!(probe(a, 0), 0, "a zero-length receive on a stream answers 0 at once");
    crate::test_assert_eq!(unix_inq_len(&sa), Ok(5), "the zero-length receive leaves the stream alone");
    let _ = file_close(a);
    let _ = file_close(b);
}

pub fn test_unix_msg_size() {
    test_group_start("unix: the size of the next message");

    record_sockets(SOCK_DGRAM, "datagram", false);
    record_sockets(SOCK_SEQPACKET, "seqpacket", true);
    stream_bytes();
}
