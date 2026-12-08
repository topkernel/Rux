//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Every AF_NETLINK socket answers to a port id of its own
//! (tests/netlink_portid.rs).
//!
//! A socket bound with nl_pid 0 gets one from the kernel
//! (netlink_autobind in af_netlink.c): the calling task's pid, or, when
//! another socket of the protocol holds that, a negative value searched
//! downward from -4096. Until 2026-12-09 the second socket of a task kept
//! the task's pid as its port id without an entry in the port id table,
//! so a unicast to that id reached the first socket of the task.
//! systemd-udevd creates and binds one monitor socket per worker in the
//! daemon and hands each idle worker its device by a unicast to that
//! socket: every hand-off landed on the first worker's monitor, the
//! daemon waited for the worker it had chosen, and killed it at the
//! event timeout.
//!
//! Driven here through the same create, bind and unicast entry points the
//! syscalls use, all on the boot task (which has a descriptor table).

use alloc::sync::Arc;

use super::test_group_start;
use crate::fs::file_close;
use crate::net::netlink::{
    netlink_bind, netlink_recv_ext, netlink_send_unicast, netlink_socket_create,
    netlink_socket_from_fd, NetlinkSocket, NETLINK_KOBJECT_UEVENT,
};

const EAGAIN: i32 = -11;
const ECONNREFUSED: i32 = -111;
const EADDRINUSE: i32 = -98;
const SOCK_RAW: i32 = 3;

/// One socket of the boot task: its descriptor and the socket behind it.
struct Nl {
    fd: usize,
    sock: Arc<NetlinkSocket>,
}

fn socket() -> Option<Nl> {
    let fd = netlink_socket_create(SOCK_RAW, NETLINK_KOBJECT_UEVENT).ok()?;
    let sock = netlink_socket_from_fd(fd)?;
    Some(Nl { fd, sock })
}

fn portid(nl: &Nl) -> u32 {
    nl.sock.portid.load(core::sync::atomic::Ordering::Relaxed)
}

/// What the socket has queued: the length of its first message, or None
/// when its queue is empty. The message stays queued.
fn front(nl: &Nl) -> Result<Option<usize>, i32> {
    let mut buf = [0u8; 64];
    match netlink_recv_ext(&nl.sock, &mut buf, true, None, true, false) {
        Ok((_copied, len, _reported)) => Ok(Some(len)),
        Err(e) if e == EAGAIN => Ok(None),
        Err(e) => Err(e),
    }
}

fn send_to(from: &Nl, portid: u32, message: &[u8]) -> Result<usize, i32> {
    netlink_send_unicast(&from.sock, message, portid)
}

pub fn test_netlink_portid() {
    test_group_start("netlink: every socket answers to a port id of its own");

    // Three sockets of one task, each bound with nl_pid 0 — the daemon's
    // monitor and two worker monitors.
    let (a, b, c) = match (socket(), socket(), socket()) {
        (Some(a), Some(b), Some(c)) => (a, b, c),
        _ => {
            crate::tests::test_fail("three netlink sockets", "socket() failed");
            return;
        }
    };
    for nl in [&a, &b, &c] {
        crate::test_assert!(
            netlink_bind(&nl.sock, 0, 0).is_ok(),
            "a socket of the boot task binds with nl_pid 0"
        );
    }
    let (pa, pb, pc) = (portid(&a), portid(&b), portid(&c));
    crate::test_assert!(
        pa != pb && pb != pc && pa != pc,
        "three sockets of one task hold three different port ids"
    );

    // A unicast reaches the socket it names, and no other.
    crate::test_assert_eq!(send_to(&a, pc, b"for c"), Ok(5), "a unicast to the third socket is sent");
    crate::test_assert_eq!(front(&c), Ok(Some(5)), "the third socket has it");
    crate::test_assert_eq!(front(&b), Ok(None), "the second socket does not");
    crate::test_assert_eq!(front(&a), Ok(None), "the sender does not");

    crate::test_assert_eq!(send_to(&c, pb, b"for b"), Ok(5), "a unicast to the second socket is sent");
    crate::test_assert_eq!(front(&b), Ok(Some(5)), "the second socket has it");
    crate::test_assert_eq!(send_to(&b, pa, b"for a"), Ok(5), "a unicast to the first socket is sent");
    crate::test_assert_eq!(front(&a), Ok(Some(5)), "the first socket has it");

    // A socket nobody bound yet is bound by its first send.
    let d = match socket() {
        Some(d) => d,
        None => {
            crate::tests::test_fail("a fourth socket", "socket() failed");
            let _ = file_close(a.fd);
            let _ = file_close(b.fd);
            let _ = file_close(c.fd);
            return;
        }
    };
    crate::test_assert_eq!(send_to(&d, pb, b"late"), Ok(4), "an unbound socket sends");
    crate::test_assert!(
        portid(&d) != pa && portid(&d) != pb && portid(&d) != pc,
        "the unbound socket took a port id of its own at its first send"
    );
    crate::test_assert_eq!(send_to(&a, portid(&d), b"for d"), Ok(5), "a unicast reaches it by that id");
    crate::test_assert_eq!(front(&d), Ok(Some(5)), "the fourth socket has it");

    // A port id no live socket holds is ECONNREFUSED, and a closed
    // socket's port id is one of them.
    crate::test_assert_eq!(
        send_to(&a, 0x7fff_0000, b"x"),
        Err(ECONNREFUSED),
        "a unicast to a port id nobody holds is ECONNREFUSED"
    );
    let _ = file_close(c.fd);
    crate::test_assert_eq!(
        send_to(&a, pc, b"x"),
        Err(ECONNREFUSED),
        "after the close of the third socket its port id answers ECONNREFUSED"
    );

    // A bind that names a port id takes it; a second socket cannot have it.
    let e = match socket() {
        Some(e) => e,
        None => {
            crate::tests::test_fail("a fifth socket", "socket() failed");
            let _ = file_close(a.fd);
            let _ = file_close(b.fd);
            let _ = file_close(d.fd);
            return;
        }
    };
    crate::test_assert!(netlink_bind(&e.sock, 0x1234_5678, 0).is_ok(), "a bind names a port id");
    crate::test_assert_eq!(portid(&e), 0x1234_5678, "the socket holds the port id it named");
    let f = match socket() {
        Some(f) => f,
        None => {
            crate::tests::test_fail("a sixth socket", "socket() failed");
            let _ = file_close(a.fd);
            let _ = file_close(b.fd);
            let _ = file_close(d.fd);
            let _ = file_close(e.fd);
            return;
        }
    };
    crate::test_assert_eq!(
        netlink_bind(&f.sock, 0x1234_5678, 0),
        Err(EADDRINUSE),
        "a port id a live socket holds is EADDRINUSE for another"
    );
    crate::test_assert_eq!(send_to(&f, 0x1234_5678, b"for e"), Ok(5), "the sixth socket reaches the fifth by its id");
    crate::test_assert_eq!(front(&e), Ok(Some(5)), "the fifth socket has it");

    for nl in [&a, &b, &d, &e, &f] {
        let _ = file_close(nl.fd);
    }
}
