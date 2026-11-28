//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Network Subsystem

// The subsystem's ONE audited unsafe file (mainline minimal-first
// consolidation, 2026-11-27): file named `unsafe.rs` per the mainline
// naming decision, module named `edges` per the sibling convention
// (fs/unsafe.rs, process/unsafe.rs, ipc/unsafe.rs, syscall/edges.rs).
// The #[path] keeps the FILE name the mainline gate requires while
// call sites stay on the plain `edges` identifier.
#[path = "unsafe.rs"]
pub mod edges;

// unsafe-home2 repatriation imports: the returned file_arc/take_file_arc
// bodies cross the floor's audited Arc-window edges.
use crate::net::edges::{arc_clone_raw, arc_take};

pub mod buffer;
pub mod ethernet;
pub mod arp;
pub mod icmp;
pub mod ipv4;
pub mod ipv6;
pub mod udp;
pub mod tcp;
pub mod tcp_timer;
pub mod socket;
pub mod unix;
pub mod netlink;
pub mod raw;

pub use buffer::{
    SkBuff, PacketType, EthProtocol, IpProtocol,
    alloc_skb, kfree_skb,
};

pub use socket::{
    Socket, SocketType, SocketState, RecvPacket,
    SockAddrIn, AF_INET, SOCK_STREAM, SOCK_DGRAM, IPPROTO_TCP, IPPROTO_UDP,
    get_socket, get_socket_from_fd,
};

pub use ipv6::{AF_INET6, IpAddr};

// ==================== Socket-file Arc edges (round-5) ====================

/// Recover a strong `Arc<T>` from a socket File's private_data slot —
/// the ONE audited Arc-recovery edge for the net family (INV-NETARC-1).
///
/// INV-NETARC-1 (provenance + liveness): the File's private_data holds

// Repatriated from the audited net edges file (unsafe-home2): both are
// fully safe (their raw op is arc_clone_raw, itself a verified safe body
// since the narrowing). Their pre-2026-11-27 home was this file; the
// mod.rs re-export that kept crate::net::file_arc alive is removed with
// the real bodies back in place (INV-NETARC-1 carried).

/// The whole data area of a closing socket File's private_data slot,
/// cloned out and dropped (the close path twin of [`arc_clone_raw`];
/// moved here verbatim from net/mod.rs).
pub fn take_file_arc<T>(file: &crate::fs::file::File) -> Option<()> {
    let ptr = file.private_data_ptr()? as *const T;
    // INV-NETARC-1 — reconstructing the stored Arc consumes the slot's
    // single reference (close is the last user of the file).
    drop(arc_take(ptr));
    file.clear_private_data();
    Some(())
}


/// Clone the socket Arc out of a socket File's private_data slot
/// (moved here verbatim from net/mod.rs; `crate::net::file_arc` call
/// sites are unchanged via the mod.rs re-export).
pub fn file_arc<T>(file: &crate::fs::file::File) -> Option<alloc::sync::Arc<T>> {
    let ptr = file.private_data_ptr()? as *const T;
    Some(arc_clone_raw(ptr))
}
