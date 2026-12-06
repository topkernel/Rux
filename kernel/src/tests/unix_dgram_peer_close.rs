//! A datagram socket's peer close is not EOF (tests/unix_dgram_peer_close.rs).
//!
//! The reference tells the peer of a released or shut-down socket only for
//! SOCK_STREAM / SOCK_SEQPACKET (unix_release_sock, unix_shutdown). A
//! datagram peer keeps waiting for datagrams: its recv answers EAGAIN and
//! its poll reports nothing. It learns that the peer is gone from its next
//! send, which answers ECONNREFUSED and drops the link (unix_dgram_sendmsg,
//! SOCK_DEAD): the datagrams it had not read are discarded
//! (unix_dgram_disconnected) and a further send without an address answers
//! ENOTCONN. unix_dgram_disconnected is also what a connect() to a
//! different peer runs, and there a peer that was connected back to this
//! socket and is still open is told with one ECONNRESET.
//!
//! Rux set the peer's EOF latch for every socket kind. After one end of a
//! datagram pair closed, the survivor's read returned 0 and its poll
//! reported POLLIN on every call: a level-triggered poller spun on it
//! (guest probe: epoll_pwait = 1, read = 0, again and again).

use super::test_group_start;
use crate::fs::event_notify::poll_events::{POLLERR, POLLHUP, POLLIN, POLLOUT};
use crate::fs::file_close;
use crate::net::unix::{
    unix_bind, unix_connect, unix_recv, unix_send, unix_shutdown, unix_socket_create,
    unix_socket_from_fd, unix_socketpair, UnixAddr, UnixSocket,
};
use alloc::string::ToString;
use alloc::sync::Arc;

const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;
const SOCK_SEQPACKET: i32 = 5;

const EAGAIN: i32 = -11;
const EPIPE: i32 = -32;
const ECONNRESET: i32 = -104;
const ENOTCONN: i32 = -107;
const ECONNREFUSED: i32 = -111;

/// A sockaddr_un naming an abstract socket (same shape as
/// tests/unix_abstract_dgram.rs).
fn abstract_name(label: &str) -> UnixAddr {
    let mut raw = alloc::vec![0u8; 3 + label.len()];
    raw[0] = 1; // AF_UNIX
    raw[3..].copy_from_slice(label.as_bytes());
    match crate::net::unix::parse_sockaddr_un(&raw) {
        Some(addr) => addr,
        None => UnixAddr { key: alloc::string::String::new() },
    }
}

struct End {
    fd: usize,
    sock: Arc<UnixSocket>,
}

fn take(fd: usize) -> Option<End> {
    unix_socket_from_fd(fd).map(|sock| End { fd, sock })
}

fn pair(kind: i32, what: &str) -> Option<(End, End)> {
    let (fa, fb) = unix_socketpair(kind).ok()?;
    match (take(fa), take(fb)) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => {
            crate::test_assert!(false, &alloc::format!("{}: both sockets resolve", what));
            None
        }
    }
}

/// Assert a result value, naming both sides when they differ.
fn expect(got: Result<usize, i32>, want: Result<usize, i32>, what: &str) {
    crate::test_assert!(
        got == want,
        &alloc::format!("{} (got {:?}, want {:?})", what, got, want)
    );
}

/// The poll mask the socket file would report, without waiting.
fn mask(fd: usize, events: u16) -> u16 {
    crate::fs::get_file_fd(fd)
        .map(|f| f.poll_dispatch(events))
        .unwrap_or(0xffff)
}

/// A nonblocking send to the connected destination, or to `dest`.
fn send_to(sock: &Arc<UnixSocket>, data: &[u8], dest: Option<&UnixAddr>) -> Result<usize, i32> {
    unix_send(sock, data.to_vec(), alloc::vec::Vec::new(), None, dest, true, None)
}

fn send(sock: &Arc<UnixSocket>, data: &[u8]) -> Result<usize, i32> {
    send_to(sock, data, None)
}

/// A nonblocking receive that consumes the datagram, reported as its
/// errno-or-length (unix_recv's third argument is `peek`).
fn recv(sock: &Arc<UnixSocket>, buf: &mut [u8]) -> Result<usize, i32> {
    unix_recv(sock, buf, false).map(|r| r.len)
}

/// The same receive without consuming (MSG_PEEK).
fn peek(sock: &Arc<UnixSocket>, buf: &mut [u8]) -> Result<usize, i32> {
    unix_recv(sock, buf, true).map(|r| r.len)
}

/// An unbound datagram socket as a server: created, bound to `name`.
fn named_socket(name: &UnixAddr, what: &str) -> Option<End> {
    match unix_socket_create(SOCK_DGRAM, 0).ok().and_then(take) {
        Some(e) => match unix_bind(&e.sock, name) {
            Ok(()) => Some(e),
            Err(err) => {
                crate::test_assert!(false, &alloc::format!("{}: bind, err {}", what, err));
                let _ = file_close(e.fd);
                None
            }
        },
        None => {
            crate::test_assert!(false, &alloc::format!("{}: socket", what));
            None
        }
    }
}

/// A datagram socket connected to `name` (autobound, so the peer has a
/// reply address).
fn connected_client(name: &UnixAddr, what: &str) -> Option<End> {
    match unix_socket_create(SOCK_DGRAM, 0).ok().and_then(take) {
        Some(e) => match unix_connect(&e.sock, name, false) {
            Ok(()) => Some(e),
            Err(err) => {
                crate::test_assert!(false, &alloc::format!("{}: connect, err {}", what, err));
                let _ = file_close(e.fd);
                None
            }
        },
        None => {
            crate::test_assert!(false, &alloc::format!("{}: socket", what));
            None
        }
    }
}

/// The autobind name of a connected client, as its reply address.
fn reply_addr(client: &End) -> UnixAddr {
    UnixAddr { key: client.sock.bound_name.lock().clone().unwrap_or_default() }
}

pub fn test_unix_dgram_peer_close() {
    test_group_start("unix: a datagram socket's peer close is not EOF");
    let mut buf = [0u8; 64];

    // ---- A. nothing queued on either side, the closing socket is freed:
    //          the survivor is not told; its send is refused once and
    //          drops the link
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram peer close") {
        let _ = file_close(b.fd);
        drop(b);
        crate::test_assert!(
            mask(a.fd, POLLIN) == 0,
            "dgram: the surviving end is not readable after the peer closed"
        );
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram: recv on the surviving end is EAGAIN, not EOF");
        crate::test_assert!(
            mask(a.fd, POLLIN | POLLOUT | POLLERR | POLLHUP) & (POLLIN | POLLERR | POLLHUP) == 0,
            "dgram: the surviving end reports no POLLIN, POLLERR or POLLHUP"
        );
        crate::test_assert!(
            mask(a.fd, POLLOUT) & POLLOUT != 0,
            "dgram: the surviving end still reports POLLOUT"
        );
        expect(send(&a.sock, b"to the dead end"), Err(ECONNREFUSED),
                "dgram: a send to the closed peer is ECONNREFUSED");
        expect(send(&a.sock, b"again"), Err(ENOTCONN),
                "dgram: the refused send dropped the link, the next send is ENOTCONN");
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram: the surviving end is still EAGAIN after the refused send");
        crate::test_assert!(
            mask(a.fd, POLLIN) == 0,
            "dgram: the surviving end is still not readable"
        );
        let _ = file_close(a.fd);
    }

    // ---- B. the closing socket's object is still referenced (its close
    //          ran, the last Arc is held here): same answer
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram closing object") {
        let _ = file_close(b.fd);
        expect(send(&a.sock, b"to the closing end"), Err(ECONNREFUSED),
                "dgram closing object: a send to the closing peer is ECONNREFUSED");
        expect(send(&a.sock, b"again"), Err(ENOTCONN),
                "dgram closing object: the next send is ENOTCONN");
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram closing object: recv on the surviving end is EAGAIN");
        drop(b);
        let _ = file_close(a.fd);
    }

    // ---- C. unread data on the CLOSING side: the survivor is not told
    //          (the reference runs unix_dgram_disconnected from connect()
    //          and sendmsg only, never from release)
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram unread on closing side") {
        crate::test_assert!(
            send(&a.sock, b"lost with the closing end").is_ok(),
            "dgram unread: the datagram reaches the closing end's queue"
        );
        let _ = file_close(b.fd);
        drop(b);
        crate::test_assert!(
            mask(a.fd, POLLIN | POLLERR | POLLHUP) == 0,
            "dgram unread: the surviving end reports no readiness and no error"
        );
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram unread: recv on the surviving end is EAGAIN (no reset, no EOF)");
        expect(send(&a.sock, b"after"), Err(ECONNREFUSED),
                "dgram unread: the send is ECONNREFUSED");
        let _ = file_close(a.fd);
    }

    // ---- D. unread data on the SURVIVING side stays readable until its
    //          refused send discards it (unix_dgram_disconnected purges
    //          the sender's own queue)
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram unread on survivor") {
        crate::test_assert!(
            send(&b.sock, b"one").is_ok() && send(&b.sock, b"two").is_ok(),
            "dgram survivor queue: two datagrams reach the surviving end"
        );
        let _ = file_close(b.fd);
        drop(b);
        expect(peek(&a.sock, &mut buf), Ok(3),
                "dgram survivor queue: a queued datagram is still there after the peer closed");
        expect(recv(&a.sock, &mut buf), Ok(3),
                "dgram survivor queue: a queued datagram is still readable after the peer closed");
        crate::test_assert!(
            mask(a.fd, POLLIN) & POLLIN != 0,
            "dgram survivor queue: the second datagram is still queued"
        );
        expect(send(&a.sock, b"after"), Err(ECONNREFUSED),
                "dgram survivor queue: the send is ECONNREFUSED");
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram survivor queue: the refused send discarded the unread datagram");
        crate::test_assert!(
            mask(a.fd, POLLIN) == 0,
            "dgram survivor queue: nothing is readable any more"
        );
        let _ = file_close(a.fd);
    }

    // ---- E. a named socket's client is not told when the server closes
    let server_name = abstract_name("rux.dgram.peer.server");
    if let Some(server) = named_socket(&server_name, "dgram named server") {
        if let Some(client) = connected_client(&server_name, "dgram named client") {
            crate::test_assert!(
                send(&client.sock, b"request").is_ok(),
                "dgram named: the request reaches the server"
            );
            let _ = file_close(server.fd);
            drop(server);
            crate::test_assert!(
                mask(client.fd, POLLIN | POLLERR | POLLHUP) == 0,
                "dgram named: the client reports no readiness after the server closed"
            );
            expect(recv(&client.sock, &mut buf), Err(EAGAIN),
                    "dgram named: the client's recv is EAGAIN, not EOF");
            expect(send(&client.sock, b"request"), Err(ECONNREFUSED),
                    "dgram named: the client's send is ECONNREFUSED");
            let _ = file_close(client.fd);
        }
    }

    // ---- F. a named socket is not told when its client closes with the
    //          request still queued: the request stays readable
    let server_name = abstract_name("rux.dgram.peer.server2");
    if let Some(server) = named_socket(&server_name, "dgram named server 2") {
        if let Some(client) = connected_client(&server_name, "dgram named client 2") {
            crate::test_assert!(
                send(&client.sock, b"request").is_ok(),
                "dgram named request: the request reaches the server"
            );
            let _ = file_close(client.fd);
            drop(client);
            crate::test_assert!(
                mask(server.fd, POLLIN | POLLERR | POLLHUP) & (POLLERR | POLLHUP) == 0,
                "dgram named request: the server is not told the client closed"
            );
            expect(recv(&server.sock, &mut buf), Ok(7),
                    "dgram named request: the queued request is still readable");
            expect(recv(&server.sock, &mut buf), Err(EAGAIN),
                    "dgram named request: then EAGAIN, not EOF");
            let _ = file_close(server.fd);
        }
    }

    // ---- G. shutdown(SHUT_WR) on a datagram socket touches that socket
    //          alone
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram shutdown") {
        crate::test_assert!(
            unix_shutdown(&a.sock, 1).is_ok(),
            "dgram shutdown: SHUT_WR is accepted"
        );
        expect(send(&a.sock, b"after SHUT_WR"), Err(EPIPE),
                "dgram shutdown: the shut socket's own send is EPIPE");
        crate::test_assert!(
            mask(b.fd, POLLIN | POLLERR | POLLHUP) == 0,
            "dgram shutdown: the peer reports no readiness"
        );
        expect(recv(&b.sock, &mut buf), Err(EAGAIN),
                "dgram shutdown: the peer's recv is EAGAIN, not EOF");
        // The peer's datagram still arrives at the shut socket's read side.
        crate::test_assert!(
            send(&b.sock, b"still received").is_ok(),
            "dgram shutdown: the peer's datagram is accepted"
        );
        expect(recv(&a.sock, &mut buf), Ok(14),
                "dgram shutdown: SHUT_WR leaves the read side open");
        let _ = file_close(a.fd);
        let _ = file_close(b.fd);
    }

    // ---- H. shutdown(SHUT_RDWR) on a datagram socket: the peer is not
    //          told either
    if let Some((a, b)) = pair(SOCK_DGRAM, "dgram shutdown both") {
        crate::test_assert!(
            unix_shutdown(&b.sock, 2).is_ok(),
            "dgram shutdown both: SHUT_RDWR is accepted"
        );
        crate::test_assert!(
            mask(a.fd, POLLIN | POLLERR | POLLHUP) == 0,
            "dgram shutdown both: the peer reports no readiness"
        );
        expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                "dgram shutdown both: the peer's recv is EAGAIN, not EOF");
        let _ = file_close(a.fd);
        let _ = file_close(b.fd);
    }

    // ---- I. connect() to a different peer: unix_dgram_disconnected on
    //          the socket that reconnects
    let name1 = abstract_name("rux.dgram.peer.one");
    let name2 = abstract_name("rux.dgram.peer.two");
    if let Some(s1) = named_socket(&name1, "dgram reconnect server 1") {
        if let Some(s2) = named_socket(&name2, "dgram reconnect server 2") {
            // I1. A client of a named socket reconnects: what it had not
            //     read is discarded, the old server is not told (it was
            //     never connected back to the client).
            if let Some(client) = connected_client(&name1, "dgram reconnect client") {
                let back = reply_addr(&client);
                crate::test_assert!(
                    send_to(&s1.sock, b"first", Some(&back)).is_ok()
                        && send_to(&s1.sock, b"second", Some(&back)).is_ok(),
                    "dgram reconnect: two datagrams reach the client"
                );
                crate::test_assert!(
                    mask(client.fd, POLLIN) & POLLIN != 0,
                    "dgram reconnect: the client has mail"
                );
                crate::test_assert!(
                    unix_connect(&client.sock, &name1, false).is_ok(),
                    "dgram reconnect: connecting to the same peer again is accepted"
                );
                expect(recv(&client.sock, &mut buf), Ok(5),
                        "dgram reconnect: the same peer keeps the queued datagram");
                crate::test_assert!(
                    unix_connect(&client.sock, &name2, false).is_ok(),
                    "dgram reconnect: connecting to the other peer is accepted"
                );
                expect(recv(&client.sock, &mut buf), Err(EAGAIN),
                        "dgram reconnect: the unread datagram was discarded");
                crate::test_assert!(
                    mask(client.fd, POLLIN | POLLERR | POLLHUP) == 0,
                    "dgram reconnect: the client reports no readiness"
                );
                crate::test_assert!(
                    mask(s1.fd, POLLIN | POLLERR) & POLLERR == 0,
                    "dgram reconnect: the old server is not told"
                );
                crate::test_assert!(
                    send(&client.sock, b"hello").is_ok(),
                    "dgram reconnect: the client's send goes to the new peer"
                );
                expect(recv(&s2.sock, &mut buf), Ok(5),
                        "dgram reconnect: the new peer receives it");
                let _ = file_close(client.fd);
                drop(back);
            }
            // I2. A socketpair end reconnects by name while it still holds
            //     an unread datagram: the old peer is told with one
            //     ECONNRESET, and gets no EOF.
            if let Some((a, b)) = pair(SOCK_DGRAM, "dgram reconnect pair") {
                crate::test_assert!(
                    send(&b.sock, b"unread").is_ok(),
                    "dgram reconnect pair: the datagram reaches the reconnecting end"
                );
                crate::test_assert!(
                    unix_connect(&a.sock, &name2, false).is_ok(),
                    "dgram reconnect pair: the pair end connects to the named socket"
                );
                crate::test_assert!(
                    mask(b.fd, POLLIN | POLLERR) & POLLERR != 0,
                    "dgram reconnect pair: the old peer reports POLLERR"
                );
                expect(recv(&b.sock, &mut buf), Err(ECONNRESET),
                        "dgram reconnect pair: the old peer's recv reports ECONNRESET once");
                expect(recv(&b.sock, &mut buf), Err(EAGAIN),
                        "dgram reconnect pair: then EAGAIN, not EOF");
                crate::test_assert!(
                    mask(b.fd, POLLIN | POLLERR | POLLHUP) == 0,
                    "dgram reconnect pair: the old peer is quiet afterwards"
                );
                expect(recv(&a.sock, &mut buf), Err(EAGAIN),
                        "dgram reconnect pair: the reconnecting end's unread datagram was discarded");
                crate::test_assert!(
                    send(&a.sock, b"hello").is_ok(),
                    "dgram reconnect pair: its send goes to the named socket"
                );
                expect(recv(&s2.sock, &mut buf), Ok(5),
                        "dgram reconnect pair: the named socket receives it");
                let _ = file_close(a.fd);
                let _ = file_close(b.fd);
            }
            // I3. Nothing unread on the reconnecting end: the old peer is
            //     not told.
            if let Some((a, b)) = pair(SOCK_DGRAM, "dgram reconnect pair, empty") {
                crate::test_assert!(
                    unix_connect(&a.sock, &name2, false).is_ok(),
                    "dgram reconnect empty: the pair end connects to the named socket"
                );
                crate::test_assert!(
                    mask(b.fd, POLLIN | POLLERR | POLLHUP) == 0,
                    "dgram reconnect empty: the old peer is not told"
                );
                expect(recv(&b.sock, &mut buf), Err(EAGAIN),
                        "dgram reconnect empty: the old peer's recv is EAGAIN");
                let _ = file_close(a.fd);
                let _ = file_close(b.fd);
            }
            let _ = file_close(s1.fd);
            let _ = file_close(s2.fd);
        }
    }

    // ---- J. connection-mode sockets keep drain-then-EOF: clean close
    if let Some((a, b)) = pair(SOCK_STREAM, "stream EOF") {
        let _ = file_close(b.fd);
        expect(recv(&a.sock, &mut buf), Ok(0),
                "stream: the surviving end reads EOF after the peer closed");
        crate::test_assert!(
            mask(a.fd, POLLIN | POLLHUP) & (POLLIN | POLLHUP) == POLLIN | POLLHUP,
            "stream: the surviving end reports POLLIN and POLLHUP"
        );
        let _ = file_close(a.fd);
    }

    // ---- K. connection-mode sockets: unread data on the closing side is
    //          a reset first, EOF after
    if let Some((a, b)) = pair(SOCK_STREAM, "stream reset") {
        crate::test_assert!(
            send(&a.sock, b"unread").is_ok(),
            "stream reset: the bytes reach the closing end's queue"
        );
        let _ = file_close(b.fd);
        expect(recv(&a.sock, &mut buf), Err(ECONNRESET),
                "stream reset: the surviving end's recv reports ECONNRESET");
        expect(recv(&a.sock, &mut buf), Ok(0),
                "stream reset: then EOF");
        let _ = file_close(a.fd);
    }

    // ---- L. SOCK_SEQPACKET behaves like the stream case
    if let Some((a, b)) = pair(SOCK_SEQPACKET, "seqpacket EOF") {
        let _ = file_close(b.fd);
        drop(b);
        expect(recv(&a.sock, &mut buf), Ok(0),
                "seqpacket: the surviving end reads EOF after the peer closed");
        crate::test_assert!(
            mask(a.fd, POLLIN | POLLHUP) & (POLLIN | POLLHUP) == POLLIN | POLLHUP,
            "seqpacket: the surviving end reports POLLIN and POLLHUP"
        );
        expect(send(&a.sock, b"after"), Err(EPIPE),
                "seqpacket: a send to the closed peer is EPIPE");
        let _ = file_close(a.fd);
    }
}
