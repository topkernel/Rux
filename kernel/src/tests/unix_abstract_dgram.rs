//! unix datagram sendto to an abstract address (tests/unix_abstract_dgram.rs).
//!
//! An unbound datagram sender is autobound to an abstract name, and the
//! receiver is handed that name as the sender address so it can reply.
//! The explicit-destination send ran every abstract name through the
//! filesystem resolver, which has no node for "\0xxxxx": each such send
//! failed with ENOENT, so no reply ever reached an autobound client. The
//! query protocol of the OH log daemon (hilog) was one of them. Driven
//! here on two datagram sockets through the same bind/send/recv entry
//! points the syscalls use.

use super::test_group_start;
use crate::fs::file_close;
use crate::net::unix::{
    parse_sockaddr_un, unix_bind, unix_recv, unix_send, unix_socket_create, unix_socket_from_fd,
    UnixAddr,
};

/// A sockaddr_un naming an abstract socket: AF_UNIX, sun_path[0] == 0,
/// the label behind it.
fn abstract_name(label: &[u8]) -> UnixAddr {
    let mut raw = alloc::vec![0u8; 3 + label.len()];
    raw[0] = 1; // AF_UNIX
    raw[3..].copy_from_slice(label);
    match parse_sockaddr_un(&raw) {
        Some(addr) => addr,
        None => UnixAddr { key: alloc::string::String::new() },
    }
}

pub fn test_unix_abstract_dgram() {
    test_group_start("unix: datagram sendto to an abstract address");

    const SOCK_DGRAM: i32 = 2;
    let server = match unix_socket_create(SOCK_DGRAM, 0) {
        Ok(fd) => match unix_socket_from_fd(fd) {
            Some(sock) => (fd, sock),
            None => {
                crate::test_assert!(false, "unixabs: server socket resolves");
                return;
            }
        },
        Err(_) => {
            crate::test_assert!(false, "unixabs: server socket", "socket() failed");
            return;
        }
    };
    let client = match unix_socket_create(SOCK_DGRAM, 0) {
        Ok(fd) => match unix_socket_from_fd(fd) {
            Some(sock) => (fd, sock),
            None => {
                crate::test_assert!(false, "unixabs: client socket resolves");
                let _ = file_close(server.0);
                return;
            }
        },
        Err(_) => {
            crate::test_assert!(false, "unixabs: client socket", "socket() failed");
            let _ = file_close(server.0);
            return;
        }
    };

    let name = abstract_name(b"rux.abstract.dgram.test");
    crate::test_assert!(unix_bind(&server.1, &name).is_ok(), "unixabs: bind to an abstract name");

    // ---- an unbound client sends to the abstract name ---------------------
    let sent = unix_send(&client.1, b"ping".to_vec(), alloc::vec::Vec::new(), None, Some(&name), true, None);
    crate::test_assert!(sent == Ok(4), "unixabs: an unbound client sends to an abstract destination");

    // ---- the server learns the sender's autobound address -----------------
    let mut buf = [0u8; 16];
    let got = unix_recv(&server.1, &mut buf, false);
    crate::test_assert!(
        matches!(&got, Ok(r) if r.len == 4 && &buf[..4] == b"ping"),
        "unixabs: the server receives the datagram"
    );
    let src = match &got {
        Ok(r) => r.src.clone(),
        Err(_) => None,
    };
    crate::test_assert!(
        matches!(&src, Some(s) if s.starts_with('\0') && s.len() > 1),
        "unixabs: the sender is reported by its autobound abstract name"
    );

    // ---- the reply goes back to that address ------------------------------
    let reply_to = UnixAddr {
        key: match &src {
            Some(s) => alloc::string::String::from(&**s),
            None => alloc::string::String::new(),
        },
    };
    let replied = unix_send(&server.1, b"pong".to_vec(), alloc::vec::Vec::new(), None, Some(&reply_to), true, None);
    crate::test_assert!(replied == Ok(4), "unixabs: a reply to the autobound address is accepted");

    let got = unix_recv(&client.1, &mut buf, false);
    crate::test_assert!(
        matches!(&got, Ok(r) if r.len == 4 && &buf[..4] == b"pong"),
        "unixabs: the client receives the reply"
    );

    // ---- an abstract name nobody is bound to ------------------------------
    let nobody = abstract_name(b"rux.abstract.nobody");
    let sent = unix_send(&client.1, b"ping".to_vec(), alloc::vec::Vec::new(), None, Some(&nobody), true, None);
    crate::test_assert!(sent == Err(-111), "unixabs: an abstract name with no socket is ECONNREFUSED");

    let _ = file_close(client.0);
    let _ = file_close(server.0);
}
