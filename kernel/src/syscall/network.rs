//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Network-related system calls
//!
//! Includes: socket, bind, listen, accept, connect, sendto, recvfrom

use super::*;

/// sys_socket - Create socket
///
/// # Arguments
/// - args[0]: domain - protocol family (AF_INET=2)
/// - args[1]: type - socket type (SOCK_STREAM=1, SOCK_DGRAM=2)
/// - args[2]: protocol - protocol type (IPPROTO_TCP=6, IPPROTO_UDP=17)
///
/// # Returns
/// Returns file descriptor on success, negative error code on failure
pub fn sys_socket(args: SyscallArgs) -> i64 {
    let domain = args[0] as i32;
    let type_ = args[1] as i32;
    let protocol = args[2] as i32;

    // Delegate to the VFS-based socket layer which properly allocates
    // a process file descriptor and registers the socket in the fd table.
    match crate::net::socket::sys_socket_create(domain, type_, protocol) {
        Ok(fd) => fd as i64,
        Err(e) => e as i64,
    }
}

/// Copy a 16-byte sockaddr_in from user memory via the exception-table path
/// so an unmapped page yields EFAULT instead of a kernel page fault.
/// Returns None on copy failure.
fn copy_sockaddr_in_from_user(addr_ptr: *const u8) -> Option<[u8; 16]> {
    let mut buf = [0u8; 16];
    let uncopied = crate::arch::uaccess_safe::copy_in(&mut buf, addr_ptr as usize);
    if uncopied > 0 { None } else { Some(buf) }
}

/// Copy a 28-byte sockaddr_in6 from user memory (exception-table path).
fn copy_sockaddr_in6_from_user(addr_ptr: *const u8) -> Option<[u8; 28]> {
    let mut buf = [0u8; 28];
    let uncopied = crate::arch::uaccess_safe::copy_in(&mut buf, addr_ptr as usize);
    if uncopied > 0 { None } else { Some(buf) }
}

/// P1 IPv6: a parsed user sockaddr, family-normalized.
#[derive(Debug, Clone, Copy)]
enum ParsedSockAddr {
    /// sockaddr_in (or a v4-mapped sockaddr_in6 — normalized here)
    V4 { addr: u32, port: u16 },
    /// sockaddr_in6 with a pure (non-v4-mapped) v6 address
    V6 { addr: crate::net::ipv6::Ipv6Addr, port: u16 },
}

impl ParsedSockAddr {
}

/// P1 IPv6: parse a sockaddr_in OR sockaddr_in6 from user memory.
/// v4-mapped (::ffff:x.x.x.x) contents normalize to the v4 shape so the
/// protocol layers keep their u32 fast path; pure v6 stays v6.
/// Unix/netlink families are NOT handled here (callers dispatch earlier).
fn parse_sockaddr_inet(addr_ptr: *const u8) -> Result<ParsedSockAddr, i64> {
    use crate::net::socket::{AF_INET, AF_INET6};

    let raw = match copy_sockaddr_in_from_user(addr_ptr) {
        Some(b) => b,
        None => return Err(-(errno::EFAULT as i64)),
    };
    let family = u16::from_le_bytes([raw[0], raw[1]]);

    if family == AF_INET6 as u16 {
        let raw6 = match copy_sockaddr_in6_from_user(addr_ptr) {
            Some(b) => b,
            None => return Err(-(errno::EFAULT as i64)),
        };
        let port = u16::from_be_bytes([raw6[2], raw6[3]]);
        let mut addr6 = [0u8; 16];
        addr6.copy_from_slice(&raw6[8..24]);
        // v4-mapped normalization (::ffff:a.b.c.d -> v4).
        if let Some(v4) = crate::net::ipv6::v6_to_v4_mapped(&addr6) {
            return Ok(ParsedSockAddr::V4 { addr: v4, port });
        }
        return Ok(ParsedSockAddr::V6 { addr: addr6, port });
    }

    if family == AF_INET as u16 {
        let port = u16::from_be_bytes([raw[2], raw[3]]);
        let addr = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
        return Ok(ParsedSockAddr::V4 { addr, port });
    }

    Err(-(errno::EAFNOSUPPORT as i64))
}

/// P0-2: parse a sendto destination for a raw/packet socket from user
/// memory — sockaddr_in (AF_INET raw) or sockaddr_ll (AF_PACKET).
fn parse_raw_send_dest(
    sock: &crate::net::raw::RawSocket,
    addr_ptr: *const u8,
) -> Result<crate::net::raw::RawDest, i64> {
    use crate::net::raw::{RawDest, RawKind};

    if addr_ptr.is_null() {
        return Err(-(errno::EINVAL as i64));
    }
    match sock.kind {
        RawKind::Inet => {
            let raw = match copy_sockaddr_in_from_user(addr_ptr) {
                Some(b) => b,
                None => return Err(-(errno::EFAULT as i64)),
            };
            let family = u16::from_le_bytes([raw[0], raw[1]]);
            if family != 2 {
                return Err(-(errno::EAFNOSUPPORT as i64));
            }
            let ip = u32::from_be_bytes([raw[4], raw[5], raw[6], raw[7]]);
            Ok(RawDest::Inet(ip))
        }
        RawKind::Packet => {
            const SOCKADDR_LL_LEN: usize = 20;
            if !crate::arch::uaccess::access_ok(addr_ptr as usize, SOCKADDR_LL_LEN) {
                return Err(-(errno::EFAULT as i64));
            }
            let mut sll = [0u8; SOCKADDR_LL_LEN];
            if crate::arch::uaccess_safe::copy_in(&mut sll, addr_ptr as usize) != 0
            {
                return Err(-(errno::EFAULT as i64));
            }
            let family = u16::from_le_bytes([sll[0], sll[1]]);
            if family != 17 {
                return Err(-(errno::EAFNOSUPPORT as i64));
            }
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&sll[12..18]);
            let wire_proto = u16::from_be_bytes([sll[2], sll[3]]);
            Ok(RawDest::Packet {
                mac,
                proto: if wire_proto != 0 { Some(wire_proto) } else { None },
            })
        }
    }
}

/// P0-2: parse a bind sockaddr_ll for an AF_PACKET socket.
fn parse_sockaddr_ll(addr_ptr: *const u8) -> Result<(i32, i32), i64> {
    const SOCKADDR_LL_LEN: usize = 20;
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, SOCKADDR_LL_LEN) {
        return Err(-(errno::EFAULT as i64));
    }
    let mut sll = [0u8; SOCKADDR_LL_LEN];
    // access_ok(SOCKADDR_LL_LEN) validated above.
    if crate::arch::uaccess_safe::copy_in(&mut sll, addr_ptr as usize) != 0 {
        return Err(-(errno::EFAULT as i64));
    }
    let family = u16::from_le_bytes([sll[0], sll[1]]);
    if family != 17 {
        return Err(-(errno::EAFNOSUPPORT as i64));
    }
    // sll_protocol is network order; normalize to host order.
    let wire = u16::from_be_bytes([sll[2], sll[3]]);
    let ifindex = i32::from_le_bytes([sll[4], sll[5], sll[6], sll[7]]);
    Ok((ifindex, wire as i32))
}

/// sys_bind - Bind socket to address
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr structure
/// - args[2]: addrlen - address length
///
/// # Returns
/// Returns 0 on success, negative error code on failure
pub fn sys_bind(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let addr_ptr = args[1] as *const u8;
    let _addrlen = args[2] as u32;

    // Check address pointer validity
    if addr_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }

    // Validate user pointer
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, 16) {
        return -(errno::EFAULT as i64);
    }

    // Linux bind(2) checks the fd BEFORE any address parsing: a fd that is
    // not open at all is EBADF, an open-but-not-a-socket fd is ENOTSOCK
    // (LTP bind01: "sockfd is not a valid file descriptor" → EBADF).
    match crate::sched::get_current_fdtable() {
        Some(ft) => {
            if ft.get_file(fd as usize).is_none() {
                return -(errno::EBADF as i64);
            }
        }
        None => return -(errno::EBADF as i64),
    }

    // Read sockaddr_in structure (simplified implementation)
    // struct sockaddr_in {
    //     sa_family_t sin_family;  // 2 bytes
    //     in_port_t sin_port;      // 2 bytes (network byte order)
    //     struct in_addr sin_addr; // 4 bytes
    //     char sin_zero[8];        // 8 bytes
    // };
    let sockaddr = match copy_sockaddr_in_from_user(addr_ptr) {
        Some(b) => b,
        None => return -(errno::EFAULT as i64),
    };
    let sin_family = u16::from_le_bytes([sockaddr[0], sockaddr[1]]);

    // P0-1: AF_UNIX — sockaddr_un (family + sun_path[108]) against the
    // unix name table. Dispatched before the inet privileged-port check
    // (sin_port is path bytes for unix sockets).
    if sin_family == crate::net::unix::AF_UNIX as u16 {
        const SOCKADDR_UN_LEN: usize = crate::net::unix::SOCKADDR_UN_LEN;
        let want = ((_addrlen as usize).min(SOCKADDR_UN_LEN)).max(2);
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
            return -(errno::EFAULT as i64);
        }
        let mut ubuf = [0u8; SOCKADDR_UN_LEN];
        if crate::arch::uaccess_safe::UserSlice::new(addr_ptr as usize, want)
            .copy_in(&mut ubuf[..want]) != 0
        {
            return -(errno::EFAULT as i64);
        }
        let uaddr = match crate::net::unix::parse_sockaddr_un(&ubuf[..want]) {
            Some(a) => a,
            None => return -(errno::EINVAL as i64),
        };
        return match crate::net::unix::unix_socket_from_fd(fd as usize) {
            Some(sock) => match crate::net::unix::unix_bind(&sock, &uaddr) {
                Ok(()) => 0,
                Err(e) => e as i64,
            },
            None => {
                // A REAL socket of another family given an AF_UNIX address
                // is a family mismatch → EAFNOSUPPORT (LTP bind01 binds a
                // TCP socket with a sockaddr_un). Non-sockets fell through
                // the EBADF/ENOTSOCK split above... they are open files:
                // ENOTSOCK.
                if crate::net::socket::get_socket_from_fd(fd as usize).is_some()
                    || crate::net::netlink::netlink_socket_from_fd(fd as usize).is_some()
                    || crate::net::raw::raw_socket_from_fd(fd as usize).is_some()
                {
                    return -(errno::EAFNOSUPPORT as i64);
                }
                -(errno::ENOTSOCK as i64)
            }
        };
    }

    // P0-2: AF_NETLINK bind — sockaddr_nl { family, pid, groups }; the
    // port id is adopted when the caller picks one, and the groups mask
    // is the socket's multicast SUBSCRIPTION (Linux netlink_bind →
    // netlink_update_subscription_socket_bit; sd-device-monitor selects
    // MONITOR_GROUP_KERNEL/UDEV exactly here — netlink_multicast_send
    // filters delivery on this mask).
    if sin_family == crate::net::netlink::AF_NETLINK as u16 {
        return match crate::net::netlink::netlink_socket_from_fd(fd as usize) {
            Some(sock) => {
                if _addrlen >= 12
                    && crate::arch::uaccess::access_ok(addr_ptr as usize, 12)
                {
                    let mut nl = [0u8; 12];
                    // addr_ptr validated with access_ok(12) above.
                    if crate::arch::uaccess_safe::copy_in(&mut nl, addr_ptr as usize) == 0 {
                        let nl_pid = u32::from_le_bytes([nl[4], nl[5], nl[6], nl[7]]);
                        let groups = u32::from_le_bytes([nl[8], nl[9], nl[10], nl[11]]);
                        // review F11: adopt a chosen nl_pid (portid-routed
                        // unicast); a taken port id is EADDRINUSE.
                        return match crate::net::netlink::netlink_bind(&sock, nl_pid, groups) {
                            Ok(()) => 0,
                            Err(e) => e as i64,
                        };
                    }
                }
                0
            }
            None => -(errno::ENOTSOCK as i64),
        };
    }

    // P0-2: AF_PACKET bind — sockaddr_ll { family, protocol, ifindex }.
    if sin_family == 17 {
        if let Some(rsock) = crate::net::raw::raw_socket_from_fd(fd as usize) {
            return match parse_sockaddr_ll(addr_ptr) {
                Ok((ifindex, proto)) => {
                    crate::net::raw::raw_bind(&rsock, ifindex, proto);
                    0
                }
                Err(e) => e,
            };
        }
        return -(errno::ENOTSOCK as i64);
    }

    // P1 IPv6: parse AF_INET or AF_INET6 (v4-mapped normalizes to v4).
    let parsed = match parse_sockaddr_inet(addr_ptr) {
        Ok(p) => p,
        Err(e) => return e,
    };
    // Linux inet_bind/inet6_bind reject an address shorter than the family
    // struct with EINVAL (LTP bind01 "invalid salen" binds with salen=3).
    match &parsed {
        ParsedSockAddr::V4 { .. } if _addrlen < 16 => {
            return -(errno::EINVAL as i64);
        }
        ParsedSockAddr::V6 { .. } if _addrlen < 28 => {
            return -(errno::EINVAL as i64);
        }
        _ => {}
    }
    let (sin_port, _sin_addr) = match parsed {
        ParsedSockAddr::V4 { addr, port } => (port, addr),
        ParsedSockAddr::V6 { port, .. } => (port, 0),
    };

    // Linux inet_bind: a unicast address that is not assigned to any local
    // interface fails with EADDRNOTAVAIL (LTP bind01 "non-local address"
    // binds 10.255.254.253). Wildcard, loopback, our own address, and
    // multicast/broadcast remain bindable.
    match parsed {
        ParsedSockAddr::V4 { addr, .. } => {
            let is_any = addr == 0;
            let is_loopback = (addr >> 24) == 127;
            let is_local = addr == crate::net::arp::get_local_ip();
            let is_mcast = (addr >> 28) == 0xE;
            let is_broadcast = addr == 0xFFFF_FFFF;
            if !(is_any || is_loopback || is_local || is_mcast || is_broadcast) {
                return -(errno::EADDRNOTAVAIL as i64);
            }
        }
        ParsedSockAddr::V6 { addr, .. } => {
            let unspecified = addr == [0u8; 16];
            let loopback = addr == [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
            if !(unspecified || loopback) {
                return -(errno::EADDRNOTAVAIL as i64);
            }
        }
    }

    // Permission check: privileged ports (< 1024) require CAP_NET_BIND_SERVICE.
    // Port 0 means "assign an ephemeral port" and must NOT be rejected.
    if sin_port != 0 && sin_port < 1024 && !crate::security::capable(crate::security::CAP_NET_BIND_SERVICE) {
        return -(errno::EACCES as i64);
    }

    // Determine socket type via the VFS socket layer first, then delegate to
    // the correct protocol table.  This avoids accidentally binding a TCP fd
    // when the caller created a UDP socket (or vice-versa), because the TCP
    // and UDP tables use independent fd spaces.
    if let Some(socket) = crate::net::socket::get_socket_from_fd(fd as usize) {
        // P1 IPv6: pure v6 binds take the v6 entry point (AF_INET6 sockets
        // reporting v4-mapped/v4 addresses keep the v4 path).
        let result = match parsed {
            ParsedSockAddr::V6 { addr, port } => {
                if !socket.is_ipv6() {
                    // A v4 socket cannot bind a pure v6 address.
                    return -(errno::EAFNOSUPPORT as i64);
                }
                socket.bind6(addr, port)
            }
            ParsedSockAddr::V4 { addr, port } => socket.bind(addr, port),
        };
        match result {
            Ok(()) => 0,
            Err(e) => e as i64,
        }
    } else {
        // W3: fd resolves but is not a socket -> ENOTSOCK
        -(errno::ENOTSOCK as i64)
    }
}

/// sys_listen - Listen on socket
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: backlog - pending connection queue length
///
/// # Returns
/// Returns 0 on success, negative error code on failure
pub fn sys_listen(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let backlog = args[1] as i32;

    // Linux sockfd_lookup runs BEFORE any protocol dispatch: a fd that is
    // not open at all is EBADF, an open non-socket is ENOTSOCK (LTP
    // listen01 case 1 passes a never-opened fd and expects EBADF).
    match crate::sched::get_current_fdtable() {
        Some(ft) => {
            if ft.get_file(fd).is_none() {
                return -(errno::EBADF as i64);
            }
        }
        None => return -(errno::EBADF as i64),
    }

    // Resolve through the per-process fd table (review NET-C3): the old
    // code indexed the global TCP table with the process fd, so listen()
    // hit EBADF (or another process's socket) for every real socket.
    // P0-1: AF_UNIX listeners.
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        return match crate::net::unix::unix_listen(&usock, backlog) {
            Ok(()) => 0,
            Err(e) => e as i64,
        };
    }
    if let Some(socket) = crate::net::socket::get_socket_from_fd(fd) {
        if socket.sock_type != crate::net::socket::SocketType::Tcp {
            return -(errno::EOPNOTSUPP as i64);
        }
        match socket.listen(backlog) {
            Ok(()) => 0,
            Err(e) => e as i64,
        }
    } else {
        // W3: fd resolves but is not a socket -> ENOTSOCK
        -(errno::ENOTSOCK as i64)
    }
}

/// W3: resolve a socket fd to (Arc<Socket>, nonblock-view of its file).

// ==================== user-memory helpers (SUM=0 safe) ====================
//
// Raw dereferences of user pointers must not appear in syscall code: with
// sstatus.SUM=0 in the kernel they page-fault into KernelPanic. These
// helpers route through the exception-table copy paths.

/// Write a sockaddr_in { AF_INET, port, addr, zero-pad } bounded by the
/// CALLER's buffer (`limit` = the *addrlen / msg_namelen the user passed
/// in): exactly move_addr_to_user — copy min(limit, 16) BYTES of the
/// kernel sockaddr, then store the full family size 16 into *addrlen.
/// The old helper wrote all 16 bytes regardless of the caller's buffer
/// length, clobbering caller memory past a short sockaddr object AND
/// undoing recvfrom's explicit clamp. A NULL addrlen_ptr (recvfrom's
/// NULL-fromlen case) stores no length word. Callers must access_ok both
/// pointers for 16 bytes; failures are dropped.
fn put_sockaddr_in(
    addr_user: usize,
    addrlen_user: usize,
    limit: usize,
    port: u16,
    addr: u32,
) {
    let mut sa = [0u8; 16];
    sa[0..2].copy_from_slice(&2u16.to_ne_bytes()); // sin_family = AF_INET
    sa[2..4].copy_from_slice(&port.to_be_bytes());
    sa[4..8].copy_from_slice(&addr.to_be_bytes());
    // sin_zero stays zeroed
    let n = limit.min(16);
    if n > 0 {
        let _ = crate::arch::uaccess_safe::UserSlice::new(addr_user, n)
            .copy_out(&sa[..n]);
    }
    if addrlen_user != 0 {
        let _ = crate::arch::uaccess_safe::UserPtr::<u32>::new(addrlen_user).write(16u32);
    }
}

/// P1 IPv6: write a sockaddr_in6 { AF_INET6, port, 0 flowinfo, addr,
/// scope_id } bounded by the CALLER's buffer (see put_sockaddr_in): copy
/// min(limit, 28) bytes, store the full 28 into *addrlen. Callers must
/// access_ok-validate both pointers for 28 / 4 bytes. Link-local
/// addresses report the single-interface scope id 2 (eth0, the reference
/// kernel's ifindex convention); everything else 0.
fn put_sockaddr_in6(
    addr_user: usize,
    addrlen_user: usize,
    limit: usize,
    port: u16,
    addr: crate::net::ipv6::Ipv6Addr,
) {
    let scope_id: u32 = if crate::net::ipv6::is_link_local(&addr) { 2 } else { 0 };
    let mut sa = [0u8; 28];
    sa[0..2].copy_from_slice(&10u16.to_ne_bytes()); // sin6_family = AF_INET6
    sa[2..4].copy_from_slice(&port.to_be_bytes());
    // sin6_flowinfo (4..8) stays zeroed
    sa[8..24].copy_from_slice(&addr);
    sa[24..28].copy_from_slice(&scope_id.to_ne_bytes());
    let n = limit.min(28);
    if n > 0 {
        let _ = crate::arch::uaccess_safe::UserSlice::new(addr_user, n)
            .copy_out(&sa[..n]);
    }
    if addrlen_user != 0 {
        let _ = crate::arch::uaccess_safe::UserPtr::<u32>::new(addrlen_user).write(28u32);
    }
}

/// P1 IPv6: write a source/peer address honoring the socket's family —
/// AF_INET sockets get sockaddr_in; AF_INET6 sockets get sockaddr_in6
/// (v4 sources are reported v4-mapped). `limit` is the caller's buffer
/// length in bytes (clamped inside each helper); `addrlen_ptr` may be
/// null, in which case no length word is written.
fn put_sockaddr_family(
    socket: &crate::net::socket::Socket,
    addr_user: usize,
    addrlen_user: usize,
    limit: usize,
    port: u16,
    src: crate::net::ipv6::IpAddr,
) {
    if socket.is_ipv6() {
        put_sockaddr_in6(addr_user, addrlen_user, limit, port, src.as_v6());
    } else {
        put_sockaddr_in(
            addr_user,
            addrlen_user,
            limit,
            port,
            src.as_v4().unwrap_or(0),
        );
    }
}

/// Read one usize field of a user iovec/msghdr through get_user.
/// `addr` is the raw user address (usize, as stored in msghdr/iovec fields).
/// An unreadable field reads as 0 (callers already range-check).
fn get_user_usize(addr: usize) -> usize {
    crate::arch::uaccess_safe::UserPtr::<usize>::new(addr).read().unwrap_or(0)
}

/// P0-1 (SCM_RIGHTS) / P2 (SCM_CREDENTIALS): parse the cmsg buffer of a
/// user msghdr and resolve every SCM_RIGHTS (SOL_SOCKET/SCM_RIGHTS)
/// payload fd into an Arc<File> from the CURRENT (sending) process's fd
/// table, and report whether an SCM_CREDENTIALS cmsg was present (the
/// kernel fills in the sender's own {pid,uid,gid} — the payload values
/// are ignored, matching Linux's kernel-overrides behavior). Returns
/// EBADF for unknown fds, EFAULT/EINVAL on malformed control data.
fn parse_unix_cmsgs(
    msg_ptr: *const u8,
) -> Result<(alloc::vec::Vec<alloc::sync::Arc<crate::fs::file::File>>, bool), i64> {
    use crate::arch::uaccess::access_ok;

    // msghdr layout (64-bit): msg_control @32, msg_controllen @40.
    // SAFETY: msg_ptr was access_ok(64)-validated by the caller.
    let control = crate::arch::uaccess_safe::UserPtr::<usize>::new(msg_ptr as usize + 32)
        .read()
        .unwrap_or(0);
    let controllen = crate::arch::uaccess_safe::UserPtr::<usize>::new(msg_ptr as usize + 40)
        .read()
        .unwrap_or(0);
    let mut files = alloc::vec::Vec::new();
    let mut want_cred = false;
    if control == 0 || controllen == 0 {
        return Ok((files, want_cred));
    }
    // Bound the control buffer — a handful of fds needs tens of bytes; a
    // wild controllen must not drive a kernel-heap allocation.
    const MAX_CONTROL: usize = 1024;
    if controllen > MAX_CONTROL {
        return Err(-(errno::EINVAL as i64));
    }
    if !access_ok(control, controllen) {
        return Err(-(errno::EFAULT as i64));
    }
    let mut cbuf = alloc::vec![0u8; controllen];
    // SAFETY: control/controllen validated with access_ok above.
    if crate::arch::uaccess_safe::UserSlice::new(control, controllen)
        .copy_in(&mut cbuf[..controllen]) != 0
    {
        return Err(-(errno::EFAULT as i64));
    }
    let fdtable = match crate::sched::get_current_fdtable() {
        Some(t) => t,
        None => return Err(-(errno::EBADF as i64)),
    };
    // Walk cmsghdrs: { usize cmsg_len; i32 cmsg_level; i32 cmsg_type; }
    // aligned to 8 (CMSG_ALIGN(sizeof(size_t))).
    let mut off = 0usize;
    while off + 16 <= controllen {
        let cmsg_len = usize::from_ne_bytes(cbuf[off..off + 8].try_into().unwrap());
        if cmsg_len < 16 || off + cmsg_len > controllen {
            break; // malformed tail — stop walking
        }
        let level = i32::from_ne_bytes(cbuf[off + 8..off + 12].try_into().unwrap());
        let ctype = i32::from_ne_bytes(cbuf[off + 12..off + 16].try_into().unwrap());
        if level == crate::net::unix::SOL_SOCKET && ctype == crate::net::unix::SCM_RIGHTS {
            let data = &cbuf[off + 16..off + cmsg_len];
            for chunk in data.chunks_exact(4) {
                let fd = i32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                if fd < 0 {
                    return Err(-(errno::EBADF as i64));
                }
                match fdtable.get_file(fd as usize) {
                    Some(f) => files.push(f),
                    None => return Err(-(errno::EBADF as i64)),
                }
            }
        } else if level == crate::net::unix::SOL_SOCKET
            && ctype == crate::net::unix::SCM_CREDENTIALS
            && cmsg_len >= 28
        {
            // struct ucred is 12 bytes of payload.
            want_cred = true;
        }
        off += (cmsg_len + 7) & !7;
    }
    Ok((files, want_cred))
}

/// P0-1 (SCM_RIGHTS) / P2 (SCM_CREDENTIALS): install the files attached
/// to a received message into the CURRENT (receiving) process's fd table
/// and write an SCM_RIGHTS cmsg into the user msghdr's msg_control,
/// followed by an SCM_CREDENTIALS cmsg when the segment carries one.
/// Returns the number of control bytes written (0 when there is no
/// room — the fds are then closed, mirroring Linux's
/// drop-on-no-control-buffer), or EFAULT/EMFILE.
fn deliver_unix_cmsgs(
    msg_ptr: *mut u8,
    files: &[alloc::sync::Arc<crate::fs::file::File>],
    cred: Option<crate::net::unix::UnixCred>,
) -> Result<usize, i64> {
    // Contract: msg_ptr was access_ok(64)-validated by the recvmsg entry;
    // every user access below goes through the typed exception-table
    // family (uaccess_safe).
    use crate::arch::uaccess::access_ok;
    use crate::arch::uaccess_safe as ua;

    if files.is_empty() && cred.is_none() {
        return Ok(0);
    }
    // 39th (u2v7 profile): cred-only delivery is the hilogd storm's
    // consumer-side hot shape (24k SCM_CREDENTIALS cmsgs/s, UNIXRD-RM
    // cmsg phase 3.35 us/op = 68% of the per-op wall). The staged path
    // below allocates three heap objects per call (new_fds Vec, the
    // cmsg staging Vec with a grow, and a .concat() payload Vec) and
    // touches the fd table — none of that is needed when there are no
    // SCM_RIGHTS fds. The fast path writes the identical 32-byte chain
    // (16-byte cmsg header + 12-byte struct ucred + 4 alignment pad,
    // cmsg_len = 28) from the stack with one copy_to_user. Semantics
    // match the staged path byte-for-byte: controllen = 32 on success;
    // no room -> msg_controllen zeroed + Ok(0); EFAULT on a bad
    // control buffer.
    if files.is_empty() {
        let c = match cred {
            Some(c) => c,
            None => return Ok(0),
        };
        let mut cmsg = [0u8; 32];
        const CRED_CMSG_LEN: usize = 28; // hdr(16) + struct ucred(12)
        cmsg[0..8].copy_from_slice(&CRED_CMSG_LEN.to_ne_bytes());
        cmsg[8..12].copy_from_slice(&crate::net::unix::SOL_SOCKET.to_ne_bytes());
        cmsg[12..16].copy_from_slice(&crate::net::unix::SCM_CREDENTIALS.to_ne_bytes());
        cmsg[16..20].copy_from_slice(&c.pid.to_ne_bytes());
        cmsg[20..24].copy_from_slice(&c.uid.to_ne_bytes());
        cmsg[24..28].copy_from_slice(&c.gid.to_ne_bytes());
        // msg_ptr was access_ok(64)-validated by the recvmsg entry.
        let control = ua::read_user::<usize>(msg_ptr as usize + 32).unwrap_or(0);
        let controllen = ua::read_user::<usize>(msg_ptr as usize + 40).unwrap_or(0);
        if control == 0 || controllen < cmsg.len() {
            // No control-buffer room: zero msg_controllen so the caller's
            // CMSG walk never sees stale user-memory cmsg_len values.
            let _ = ua::write_user::<usize>(msg_ptr as usize + 40, 0);
            return Ok(0);
        }
        if !access_ok(control, cmsg.len()) {
            return Err(-(errno::EFAULT as i64));
        }
        // control/cmsg.len() validated with access_ok above.
        if ua::copy_out(control, &cmsg[..cmsg.len()]) != 0 {
            return Err(-(errno::EFAULT as i64));
        }
        // SAFETY: msg_ptr validated by the caller.
        let _ = ua::write_user::<usize>(msg_ptr as usize + 40, cmsg.len());
        return Ok(cmsg.len());
    }
    let fdtable = match crate::sched::get_current_fdtable() {
        Some(t) => t,
        None => return Err(-(errno::EBADF as i64)),
    };
    let mut new_fds = alloc::vec::Vec::new();
    let mut unwind = |new_fds: &mut alloc::vec::Vec<i32>, e: i64| -> i64 {
        for nfd in new_fds.drain(..) {
            let _ = fdtable.close_fd(nfd as usize);
        }
        e
    };
    for f in files {
        let fd = match fdtable.alloc_fd() {
            Some(f) => f,
            None => {
                return Err(unwind(&mut new_fds, -(errno::EMFILE as i64)));
            }
        };
        if fdtable.install_fd(fd, f.clone()).is_err() {
            return Err(unwind(&mut new_fds, -(errno::EMFILE as i64)));
        }
        new_fds.push(fd as i32);
    }

    // msg_ptr was access_ok(64)-validated by the caller.
    let control = ua::read_user::<usize>(msg_ptr as usize + 32).unwrap_or(0);
    let controllen = ua::read_user::<usize>(msg_ptr as usize + 40).unwrap_or(0);

    // Build the cmsg chain: [SCM_RIGHTS (if any fds)] [SCM_CREDENTIALS].
    let mut cmsg = alloc::vec::Vec::new();
    let mut write_cmsg = |buf: &mut alloc::vec::Vec<u8>, ctype: i32, payload: &[u8]| {
        let cmsg_len = 16 + payload.len();
        let aligned = (cmsg_len + 7) & !7;
        let start = buf.len();
        buf.resize(start + aligned, 0);
        buf[start..start + 8].copy_from_slice(&cmsg_len.to_ne_bytes());
        buf[start + 8..start + 12].copy_from_slice(&crate::net::unix::SOL_SOCKET.to_ne_bytes());
        buf[start + 12..start + 16].copy_from_slice(&ctype.to_ne_bytes());
        buf[start + 16..start + 16 + payload.len()].copy_from_slice(payload);
    };
    let mut rights_len = 0usize;
    if !new_fds.is_empty() {
        let start = cmsg.len();
        let mut payload = alloc::vec![0u8; new_fds.len() * 4];
        for (i, fd) in new_fds.iter().enumerate() {
            payload[i * 4..i * 4 + 4].copy_from_slice(&fd.to_ne_bytes());
        }
        write_cmsg(&mut cmsg, crate::net::unix::SCM_RIGHTS, &payload);
        rights_len = cmsg.len() - start;
    }
    if let Some(c) = cred {
        let payload = [
            c.pid.to_ne_bytes(),
            c.uid.to_ne_bytes(),
            c.gid.to_ne_bytes(),
        ]
        .concat();
        write_cmsg(&mut cmsg, crate::net::unix::SCM_CREDENTIALS, &payload);
    }

    if control == 0 || controllen < cmsg.len() {
        // No control buffer room: the fds cannot be reported — close them
        // and zero msg_controllen (Linux semantics: the caller's CMSG walk
        // must not see stale user-memory cmsg_len values).
        for nfd in new_fds {
            let _ = fdtable.close_fd(nfd as usize);
        }
        // SAFETY: msg_ptr validated by the caller.
        let _ = ua::write_user::<usize>(msg_ptr as usize + 40, 0);
        return Ok(0);
    }
    if !access_ok(control, cmsg.len()) {
        for nfd in new_fds {
            let _ = fdtable.close_fd(nfd as usize);
        }
        return Err(-(errno::EFAULT as i64));
    }
    // control/cmsg.len() validated with access_ok above.
    if ua::copy_out(control, &cmsg[..cmsg.len()]) != 0 {
        for nfd in new_fds {
            let _ = fdtable.close_fd(nfd as usize);
        }
        return Err(-(errno::EFAULT as i64));
    }
    let _ = rights_len;
    // Update msg_controllen to the cmsg size actually written.
    // SAFETY: msg_ptr validated by the caller.
    let _ = ua::write_user::<usize>(msg_ptr as usize + 40, cmsg.len());
    Ok(cmsg.len())
}

/// Write an SCM_CREDENTIALS cmsg with the credentials the message was
/// sent with into the caller's msg_control buffer and update
/// msg_controllen — the SO_PASSCRED delivery for AF_NETLINK receives.
/// Returns the number of control bytes written (0 when the caller
/// provided no room).
///
/// Contract: `msg_ptr` must have been access_ok-validated for at least
/// 64 bytes by the recvmsg entry (the msghdr header size).
fn deliver_netlink_cred_cmsg(msg_ptr: *mut u8, cred: crate::net::unix::UnixCred) -> Result<usize, i64> {
    // Contract: msg_ptr was access_ok(64)-validated by the recvmsg entry;
    // every user access below goes through the typed exception-table
    // family (uaccess_safe).
    use crate::arch::uaccess::access_ok;
    use crate::arch::uaccess_safe as ua;

    // One cmsg: { len: usize, level: SOL_SOCKET(1), type: SCM_CREDENTIALS(2) }
    // + struct ucred { pid: i32, uid: u32, gid: u32 } = 16 + 12 = 28 bytes.
    let payload = [cred.pid.to_ne_bytes(), cred.uid.to_ne_bytes(), cred.gid.to_ne_bytes()].concat();
    let cmsg_len = 16 + payload.len();
    let mut cmsg = alloc::vec![0u8; cmsg_len];
    cmsg[0..8].copy_from_slice(&cmsg_len.to_ne_bytes());
    cmsg[8..12].copy_from_slice(&crate::net::unix::SOL_SOCKET.to_ne_bytes());
    cmsg[12..16].copy_from_slice(&crate::net::unix::SCM_CREDENTIALS.to_ne_bytes());
    cmsg[16..].copy_from_slice(&payload);

    // msg_ptr was validated by the caller.
    let control = ua::read_user::<usize>(msg_ptr as usize + 32).unwrap_or(0);
    let controllen = ua::read_user::<usize>(msg_ptr as usize + 40).unwrap_or(0);
    if control == 0 || controllen < cmsg.len() {
        // No room: nothing to report — zero msg_controllen so the caller's
        // CMSG walk does not see stale user-memory cmsg_len values (same
        // discipline as the AF_UNIX path above).
        let _ = ua::write_user::<usize>(msg_ptr as usize + 40, 0);
        return Ok(0);
    }
    if !access_ok(control, cmsg.len()) {
        return Err(-(errno::EFAULT as i64));
    }
    // control/cmsg.len() validated with access_ok above.
    if ua::copy_out(control, &cmsg[..cmsg.len()]) != 0 {
        return Err(-(errno::EFAULT as i64));
    }
    let _ = ua::write_user::<usize>(msg_ptr as usize + 40, cmsg.len());
    Ok(cmsg.len())
}

/// IP_PKTINFO / IP_RECVTTL delivery for an IPv4 UDP receive (reference
/// ip_cmsg_recv → ip_cmsg_recv_pktinfo / ip_cmsg_recv_ttl): write the
/// cmsg chain the socket asked for into the caller's msg_control and set
/// msg_controllen to the bytes written. A cmsg that does not fit is
/// dropped and flagged MSG_CTRUNC, like the reference. Also writes the
/// message's msg_flags (the caller's `base_flags` plus MSG_CTRUNC).
///
/// Contract: `msg_ptr` must have been access_ok-validated for at least
/// 64 bytes by the recvmsg entry (the msghdr header size).
fn deliver_udp_ip_cmsgs(
    msg_ptr: *mut u8,
    dst_addr: u32,
    ttl: u8,
    pktinfo: bool,
    recvttl: bool,
    base_flags: u32,
) -> Result<usize, i64> {
    use crate::arch::uaccess::access_ok;
    use crate::arch::uaccess_safe as ua;

    // cmsg level/type values (uapi linux/in.h): IPPROTO_IP with the
    // IP_PKTINFO / IP_TTL kinds.
    const IPPROTO_IP_LEVEL: i32 = 0;
    const IP_PKTINFO_KIND: i32 = 8;
    const IP_TTL_KIND: i32 = 2;

    // One cmsg: { usize cmsg_len; i32 cmsg_level; i32 cmsg_type } + payload.
    fn push(cmsg: &mut alloc::vec::Vec<u8>, level: i32, kind: i32, payload: &[u8]) {
        let len = 16 + payload.len();
        let start = cmsg.len();
        cmsg.resize(start + len, 0);
        cmsg[start..start + 8].copy_from_slice(&(len as usize).to_ne_bytes());
        cmsg[start + 8..start + 12].copy_from_slice(&level.to_ne_bytes());
        cmsg[start + 12..start + 16].copy_from_slice(&kind.to_ne_bytes());
        cmsg[start + 16..start + len].copy_from_slice(payload);
        // CMSG_SPACE: the next header starts 8-byte aligned.
        cmsg.resize(start + ((len + 7) & !7), 0);
    }

    // struct in_pktinfo { int ipi_ifindex; struct in_addr ipi_spec_dst;
    //                     struct in_addr ipi_addr; } — addresses in network
    // order. The datagram's destination doubles as the source address a
    // reply should use (the reference fills ipi_spec_dst from the route's
    // preferred source, which for a local address is that address); the
    // interface is the loopback (index 1) for 127/8, the single NIC
    // otherwise.
    let mut pktinfo_msg = alloc::vec::Vec::new();
    if pktinfo {
        let ifindex: i32 = if (dst_addr >> 24) == 127 { 1 } else { 2 };
        let mut payload = [0u8; 12];
        payload[0..4].copy_from_slice(&ifindex.to_ne_bytes());
        payload[4..8].copy_from_slice(&dst_addr.to_be().to_ne_bytes());
        payload[8..12].copy_from_slice(&dst_addr.to_be().to_ne_bytes());
        push(&mut pktinfo_msg, IPPROTO_IP_LEVEL, IP_PKTINFO_KIND, &payload);
    }
    let mut ttl_msg = alloc::vec::Vec::new();
    if recvttl {
        push(&mut ttl_msg, IPPROTO_IP_LEVEL, IP_TTL_KIND, &(ttl as i32).to_ne_bytes());
    }

    // msg_ptr was validated by the caller.
    let control = ua::read_user::<usize>(msg_ptr as usize + 32).unwrap_or(0);
    let controllen = ua::read_user::<usize>(msg_ptr as usize + 40).unwrap_or(0);

    let mut out = alloc::vec::Vec::new();
    let mut truncated = false;
    for part in [pktinfo_msg, ttl_msg] {
        if part.is_empty() {
            continue;
        }
        if control == 0 || out.len() + part.len() > controllen {
            truncated = true;
            continue;
        }
        out.extend_from_slice(&part);
    }
    if !out.is_empty() {
        if !access_ok(control, out.len()) {
            return Err(-(errno::EFAULT as i64));
        }
        // control/out.len() validated with access_ok above.
        if ua::copy_out(control, &out) != 0 {
            return Err(-(errno::EFAULT as i64));
        }
    }
    let _ = ua::write_user::<u32>(msg_ptr as usize + 48, base_flags | if truncated { MSG_CTRUNC as u32 } else { 0 });
    let _ = ua::write_user::<usize>(msg_ptr as usize + 40, out.len());
    Ok(out.len())
}

fn socket_file_of(fd: usize) -> Option<(alloc::sync::Arc<crate::net::socket::Socket>, bool)> {
    let fdtable = crate::sched::get_current_fdtable()?;
    let file = fdtable.get_file(fd)?;
    socket_file_ref(&file)
}

/// Leg-52 lever A: the file-resolved arm of `socket_file_of` (one lookup
/// at the ladder head, none inside).
fn socket_file_ref(file: &alloc::sync::Arc<crate::fs::file::File>) -> Option<(alloc::sync::Arc<crate::net::socket::Socket>, bool)> {
    let nonblock = (file.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0;
    let socket = crate::net::socket::socket_of_arc(file)?;
    Some((socket, nonblock))
}

/// Resolve a socket fd with Linux errno semantics: EBADF when the fd is not
/// open at all, ENOTSOCK when it is open but not a socket. `socket_file_of`
/// conflates the two into ENOTSOCK (LTP sendmmsg02/recvmmsg01 pass fd=-1
/// and expect EBADF).
fn socket_file_of_checked(fd: i32) -> Result<(alloc::sync::Arc<crate::net::socket::Socket>, bool), i64> {
    // Leg-52 lever A: one fdtable lookup for both classifications.
    let fdtable = match crate::sched::get_current_fdtable() {
        Some(t) => t,
        None => return Err(-(errno::EBADF as i64)),
    };
    let file = match fdtable.get_file(fd as usize) {
        Some(f) => f,
        None => return Err(-(errno::EBADF as i64)),
    };
    match socket_file_ref(&file) {
        Some(s) => Ok(s),
        None => Err(-(errno::ENOTSOCK as i64)),
    }
}

/// Common accept engine (sys_accept / sys_accept4).
///
/// W3: blocking semantics — with no pending connection, a BLOCKING socket
/// sleeps on the listener's wait queue (the RX path wakes it when a child
/// establishes) instead of returning EAGAIN; O_NONBLOCK / SOCK_NONBLOCK
/// differentiates. `addr_ptr`/`addrlen_ptr` receive the peer address
/// (Linux writes it on success; NULL skips).
fn sys_accept_common(fd: usize, flags: i32, addr_ptr: *mut u8, addrlen_ptr: *mut u32) -> i64 {
    use crate::net::socket::SOCK_NONBLOCK_FLAG;

    // P0-1: AF_UNIX listener — same blocking contract as the TCP path.
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        if !matches!(
            usock.kind,
            crate::net::unix::UnixKind::Stream | crate::net::unix::UnixKind::Seqpacket
        ) {
            return -(errno::EOPNOTSUPP as i64);
        }
        if *usock.state.lock() != crate::net::unix::UnixState::Listening {
            return -(errno::EINVAL as i64);
        }
        let file_nonblock = {
            let fdtable = match crate::sched::get_current_fdtable() {
                Some(t) => t,
                None => return -(errno::EBADF as i64),
            };
            match fdtable.get_file(fd) {
                Some(f) => (f.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0,
                None => return -(errno::EBADF as i64),
            }
        };
        let nonblock = file_nonblock || (flags & SOCK_NONBLOCK_FLAG) != 0;
        let deadline = usock.rcvtimeo_deadline();
        loop {
            match crate::net::unix::unix_accept(&usock) {
                Ok(child) => {
                    let new_fd = match crate::net::unix::unix_install_accepted(&child, flags) {
                        Ok(fd) => fd,
                        Err(e) => return e as i64,
                    };
                    // Write the peer (client) address on success.
                    if !addr_ptr.is_null() && !addrlen_ptr.is_null() {
                        if crate::arch::uaccess::access_ok(
                            addr_ptr as usize,
                            crate::net::unix::SOCKADDR_UN_LEN,
                        ) && crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4)
                        {
                            // The child's peer is the connecting client.
                            let peer_name = crate::net::unix::unix_peer_bound_name(&child);
                            // pointers validated with access_ok; the
                            // writer is the exception-table copy path.
                            crate::net::unix::put_sockaddr_un(
                                addr_ptr,
                                addrlen_ptr,
                                peer_name.as_deref(),
                            );
                        }
                    }
                    return new_fd as i64;
                }
                Err(e) if e != -11 => return e as i64,
                Err(_) => {}
            }
            if nonblock {
                return -(errno::EAGAIN as i64);
            }
            // Blocking: wait on the listener's queue (client connect wakes).
            let s = usock.clone();
            if let Err(e) = crate::net::unix::unix_accept_wait(&s, deadline) {
                return e as i64;
            }
        }
    }

    let (socket, file_nonblock) = match socket_file_of(fd) {
        Some(s) => s,
        None => {
            // Distinguish EBADF (fd not open at all — Linux sockfd_lookup)
            // from ENOTSOCK (fd open but not a socket). LTP accept01 case 1
            // passes a never-opened fd and expects EBADF.
            match crate::sched::get_current_fdtable() {
                Some(ft) => match ft.get_file(fd) {
                    None => return -(errno::EBADF as i64),
                    // O_PATH descriptors reject every operation that
                    // actually uses the file (Linux f_op check) — accept
                    // included — with EBADF (LTP accept03 case 2). The
                    // new-mount-API fscontext fd (fsopen) is the one
                    // O_PATH-MARKED file that is NOT a path fd on the
                    // reference: it is an anon-inode file, so accept
                    // answers ENOTSOCK there (LTP accept03 fsopen face).
                    // open_tree(no-clone) fds ARE path fds and keep EBADF.
                    Some(f) => {
                        if f.flags().bits()
                            & crate::fs::file::FileFlags::O_PATH
                            != 0
                            && crate::fs::fsctx::fsctx_of(&f).is_none()
                        {
                            return -(errno::EBADF as i64);
                        }
                        return -(errno::ENOTSOCK as i64);
                    }
                },
                _ => return -(errno::ENOTSOCK as i64),
            }
        }
    };
    if socket.sock_type != crate::net::socket::SocketType::Tcp {
        return -(errno::EOPNOTSUPP as i64);
    }
    if *socket.state.lock() != crate::net::socket::SocketState::Listening {
        return -(errno::EINVAL as i64);
    }
    let tcp_fd = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
    if tcp_fd < 0 {
        return -(errno::EBADF as i64);
    }

    // W3: nonblocking when the file says so OR accept4 passed SOCK_NONBLOCK.
    let nonblock = file_nonblock || (flags & SOCK_NONBLOCK_FLAG) != 0;
    // SO_RCVTIMEO bounds the accept wait (Linux applies sk_rcvtimeo).
    let deadline = socket.rcvtimeo_deadline();

    loop {
        // Loopback delivery is backlog-based: drain once from syscall context
        // so each accept() attempt advances the handshake one step even if the
        // NetRx softirq has not fired yet (safe now that loopback TX only
        // queues — no RX re-entry).
        crate::net::ethernet::ethernet_poll();
        let ret = crate::net::tcp::tcp_accept(tcp_fd);
        if ret >= 0 {
            // tcp_accept returned a protocol-table index; wrap it into a
            // process fd (Socket + File) so the caller can use it.
            let new_fd = match crate::net::socket::socket_create_accepted(ret, flags) {
                Ok(fd) => fd,
                Err(e) => return e as i64,
            };
            // Linux accept(): write the peer address (and length) on success.
            // P1 IPv6: v6 children report sockaddr_in6.
            if !addr_ptr.is_null() && !addrlen_ptr.is_null() {
                // SAFETY: validated below via access_ok before any write.
                let want = if crate::net::tcp::tcp_is_v6(ret) { 28 } else { 16 };
                if crate::arch::uaccess::access_ok(addr_ptr as usize, want)
                    && crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4)
                {
                    // For an accepted connection the peer is the CHILD's
                    // remote endpoint, not the listener's.
                    let (paddr, pport) = crate::net::tcp::tcp_remote_endpoint(ret);
                    let (paddr6, _) = crate::net::tcp::tcp_remote_endpoint6(ret);
                    // move_addr_to_user: the caller's *addrlen bounds the
                    // COPY (a short sockaddr object must not be overrun);
                    // *addrlen is then set to the full family size. An
                    // unreadable length word skips the write (accept keeps
                    // its fd — the reference kernel would EFAULT-and-close,
                    // an unwind this layer cannot express).
                    // addrlen_ptr validated with access_ok(4) above;
                    // read_user is the exception-table copy path.
                    let limit = match crate::arch::uaccess_safe::read_user::<u32>(
                        addrlen_ptr as usize,
                    ) {
                        Some(v) if (v as i32) >= 0 => (v as usize).min(128),
                        _ => want,
                    };
                    // SAFETY: addr_ptr/addrlen_ptr validated with access_ok;
                    // put_sockaddr_* use the exception-table copy path.
                    if want == 28 {
                        put_sockaddr_in6(addr_ptr as usize, addrlen_ptr as usize, limit, pport, paddr6);
                    } else {
                        put_sockaddr_in(addr_ptr as usize, addrlen_ptr as usize, limit, pport, paddr);
                    }
                }
            }
            return new_fd as i64;
        }
        if ret != -11 {
            return ret as i64;
        }
        // EAGAIN: no completed connection.
        if nonblock {
            return -(errno::EAGAIN as i64);
        }
        // W3: blocking — wait for the RX path to establish a child.
        if let Err(e) = crate::net::socket::socket_accept_wait_round(&socket, deadline) {
            return e as i64;
        }
    }
}

/// sys_accept - Accept connection
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr structure (output)
/// - args[2]: addrlen - pointer to address length (input/output)
///
/// # Returns
/// Returns new socket file descriptor on success, negative error code on failure
pub fn sys_accept(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let addr_ptr = args[1] as *mut u8;
    let addrlen_ptr = args[2] as *mut u32;
    sys_accept_common(fd, 0, addr_ptr, addrlen_ptr)
}

/// sys_connect - Connect to remote address
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr structure
/// - args[2]: addrlen - address length
///
/// # Returns
/// Returns 0 on success, negative error code on failure
pub fn sys_connect(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let addr_ptr = args[1] as *const u8;
    let addrlen = args[2] as u32;

    // Check address pointer validity
    if addr_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }

    // Validate user pointer
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, 16) {
        return -(errno::EFAULT as i64);
    }

    // move_addr_to_kernel (Linux): no sockaddr can be larger than
    // sockaddr_storage — reject oversized lengths before dispatch.
    if addrlen > 128 {
        return -(errno::EINVAL as i64);
    }

    // Linux sockfd_lookup runs before any address parsing: a fd that is
    // not open at all is EBADF (LTP connect01 case 1 passes a
    // never-opened fd and expects EBADF), an open non-socket is ENOTSOCK.
    match crate::sched::get_current_fdtable() {
        Some(ft) => {
            if ft.get_file(fd as usize).is_none() {
                return -(errno::EBADF as i64);
            }
        }
        None => return -(errno::EBADF as i64),
    }

    // Read sockaddr_in structure via the exception-table copy path
    let sockaddr = match copy_sockaddr_in_from_user(addr_ptr) {
        Some(b) => b,
        None => return -(errno::EFAULT as i64),
    };
    let sin_family = u16::from_le_bytes([sockaddr[0], sockaddr[1]]);

    // P0-1: AF_UNIX connect — resolve the name in the unix table.
    if sin_family == crate::net::unix::AF_UNIX as u16 {
        const SOCKADDR_UN_LEN: usize = crate::net::unix::SOCKADDR_UN_LEN;
        let want = ((addrlen as usize).min(SOCKADDR_UN_LEN)).max(2);
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
            return -(errno::EFAULT as i64);
        }
        let mut ubuf = [0u8; SOCKADDR_UN_LEN];
        if crate::arch::uaccess_safe::UserSlice::new(addr_ptr as usize, want)
            .copy_in(&mut ubuf[..want]) != 0
        {
            return -(errno::EFAULT as i64);
        }
        let uaddr = match crate::net::unix::parse_sockaddr_un(&ubuf[..want]) {
            Some(a) => a,
            None => return -(errno::EINVAL as i64),
        };
        return match crate::net::unix::unix_file_of(fd as usize) {
            Some((sock, nonblock)) => {
                match crate::net::unix::unix_connect(&sock, &uaddr, nonblock) {
                    Ok(()) => 0,
                    Err(e) => {
                        // OH bring-up: throttled unix-connect-failure trace
                        // — param/hilog clients retry forever against a
                        // missing node and hilog never reaches console.
                        static UCONN_SEEN: crate::sync::spinlock::Spinlock<
                            Option<alloc::vec::Vec<alloc::string::String>>,
                        > = crate::sync::spinlock::Spinlock::new(None);
                        let mut print_it = false;
                        {
                            let mut seen = UCONN_SEEN.lock_irqsave();
                            let list = seen.get_or_insert_with(alloc::vec::Vec::new);
                            if list.len() < 32
                                && !list.iter().any(|p| p.as_str() == uaddr.key.as_str())
                            {
                                list.push(alloc::string::String::from(uaddr.key.as_str()));
                                print_it = true;
                            }
                        }
                        if print_it {
                            crate::pr_info!(
                                "unix connect fail({}) '{}':{} (pid {})",
                                e,
                                uaddr.key,
                                uaddr.key.len(),
                                crate::process::current_pid()
                            );
                        }
                        e as i64
                    }
                }
            }
            None => -(errno::ENOTSOCK as i64),
        };
    }

    // AF_NETLINK connect — netlink_connect records the peer's port id
    // and its destination multicast group (group number N as the bit
    // mask 1 << (N-1)); nothing is verified beyond the address family
    // and the length.
    if sin_family == crate::net::netlink::AF_NETLINK as u16 {
        const SOCKADDR_NL_LEN: usize = crate::net::netlink::SOCKADDR_NL_LEN;
        let want = (addrlen as usize).min(SOCKADDR_NL_LEN);
        if (addrlen as usize) < SOCKADDR_NL_LEN {
            return -(errno::EINVAL as i64);
        }
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
            return -(errno::EFAULT as i64);
        }
        let mut nbuf = [0u8; SOCKADDR_NL_LEN];
        if crate::arch::uaccess_safe::UserSlice::new(addr_ptr as usize, want).copy_in(&mut nbuf[..want])
            != 0
        {
            return -(errno::EFAULT as i64);
        }
        let nl_pid = u32::from_le_bytes([nbuf[4], nbuf[5], nbuf[6], nbuf[7]]);
        let nl_groups = u32::from_le_bytes([nbuf[8], nbuf[9], nbuf[10], nbuf[11]]);
        return match crate::net::netlink::netlink_socket_from_fd(fd as usize) {
            Some(nlsock) => {
                let group_mask = if nl_groups == 0 {
                    0
                } else {
                    1u32.checked_shl(nl_groups - 1).unwrap_or(0)
                };
                nlsock.peer_portid.store(nl_pid, core::sync::atomic::Ordering::Release);
                nlsock.dst_group.store(group_mask, core::sync::atomic::Ordering::Release);
                0
            }
            None => -(errno::ENOTSOCK as i64),
        };
    }

    // P1 IPv6: parse AF_INET or AF_INET6 (v4-mapped normalizes to v4).
    // Length validation first, exactly like the Linux protocol connect
    // paths (tcp_v4_connect / tcp_v6_connect check addr_len before the
    // family matches): an inet connect needs at least sockaddr_in (16)
    // / sockaddr_in6 (24) bytes — a shorter length is EINVAL even when
    // the family field parses (LTP connect01 "invalid salen": len=3).
    if sin_family == crate::net::socket::AF_INET as u16 {
        if (addrlen as usize) < 16 {
            return -(errno::EINVAL as i64);
        }
    } else if sin_family == crate::net::socket::AF_INET6 as u16 {
        if (addrlen as usize) < 24 {
            return -(errno::EINVAL as i64);
        }
    }
    let parsed = match parse_sockaddr_inet(addr_ptr) {
        Ok(p) => p,
        Err(e) => return e,
    };

    // Resolve through the per-process fd table — never index the global
    // protocol tables with a process fd (review NET-C3).
    if let Some(socket) = crate::net::socket::get_socket_from_fd(fd as usize) {
        // O_NONBLOCK differentiates EINPROGRESS from a blocking wait for
        // an in-flight handshake (same file-flags source as recv/send).
        let nonblock = crate::sched::get_current_fdtable()
            .and_then(|ft| ft.get_file(fd as usize))
            .map(|f| (f.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0)
            .unwrap_or(false);
        let result = match parsed {
            ParsedSockAddr::V6 { addr, port } => {
                if !socket.is_ipv6() {
                    return -(errno::EAFNOSUPPORT as i64);
                }
                socket.connect6(addr, port)
            }
            ParsedSockAddr::V4 { addr, port } => socket.connect(addr, port, nonblock),
        };
        let r = match result {
            Ok(()) => 0,
            Err(e) => e as i64,
        };
        r
    } else {
        // W3: fd resolves but is not a socket -> ENOTSOCK
        -(errno::ENOTSOCK as i64)
    }
}

/// Parse (nl_pid, nl_groups) — offsets 4 and 8 — of a sockaddr_nl
/// DESTINATION supplied as a sendmsg msg_name / sendto addr. Returns
/// (0, 0) when no full 12-byte sockaddr_nl is supplied (rtnetlink
/// requests send with no or a pid-only destination). Used to route
/// netlink sends: a nonzero group destination is a monitor multicast
/// (libudev header + property blob, no nlmsghdr), not an rtnetlink
/// request; a nonzero nl_pid with groups == 0 is a user-to-user
/// UNICAST to the socket bound at that port id (review F11).
fn parse_netlink_dest(addr_ptr: *const u8, addrlen: u32) -> (u32, u32) {
    if addr_ptr.is_null() || addrlen < 12 {
        return (0, 0);
    }
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, 12) {
        return (0, 0);
    }
    let mut nl = [0u8; 12];
    // addr_ptr validated with access_ok(12) above.
    if crate::arch::uaccess_safe::copy_in(&mut nl, addr_ptr as usize) != 0 {
        return (0, 0);
    }
    // struct sockaddr_nl { sa_family_t nl_family; u16 pad;
    //                      u32 nl_pid; u32 nl_groups; }
    if u16::from_le_bytes([nl[0], nl[1]]) != crate::net::netlink::AF_NETLINK as u16 {
        return (0, 0);
    }
    (
        u32::from_le_bytes([nl[4], nl[5], nl[6], nl[7]]),
        u32::from_le_bytes([nl[8], nl[9], nl[10], nl[11]]),
    )
}

pub fn sys_sendto(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf_ptr = args[1] as *const u8;
    let len = args[2] as usize;
    let _flags = args[3] as i32;
    let addr_ptr = args[4] as *const u8;
    let _addrlen = args[5] as u32;

    // Entry fd classification (sendto(2)): not-open is EBADF, open but
    // not a socket is ENOTSOCK (LTP sendto01 cases 1-2; the ENOTSOCK
    // side falls out of the family probes + get_socket_from_fd below).
    // Leg-52 lever A: resolve the descriptor ONCE here and pass &file
    // through the family ladder — the old shape did a fresh get_file per
    // family probe (unix + netlink + raw x2 + generic = up to 6 lookups
    // per call), the single biggest contributor to the 132-144M
    // get_file/boot REST volume (perf-report 8.10.22).
    // SAFETY: fdtable read only; the Arc is dropped at function exit.
    let file = match crate::fs::get_file_fd(fd) {
        Some(f) => f,
        None => return -(errno::EBADF as i64),
    };
    // Destination length contract (move_addr_to_kernel): a tolen that
    // is negative or larger than sockaddr_storage is EINVAL (LTP
    // sendto01 "invalid to buffer length" passes -1).
    if !addr_ptr.is_null() && (_addrlen as u64) > 128 {
        return -(errno::EINVAL as i64);
    }
    // Check buffer pointer validity
    if buf_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }

    // Validate user buffer pointer
    if !crate::arch::uaccess::access_ok(buf_ptr as usize, len) {
        return -(errno::EFAULT as i64);
    }

    if len == 0 {
        return 0;
    }

    // Validate optional address pointer
    if !addr_ptr.is_null() && !crate::arch::uaccess::access_ok(addr_ptr as usize, 16) {
        return -(errno::EFAULT as i64);
    }

    // P0-1: AF_UNIX sendto — stage the payload and route through the unix
    // send engine (sendto cannot carry cmsg data; SCM_RIGHTS is sendmsg).
    // perf-ipc: the stage is handed to the engine OWNED (the enqueue moves
    // it into the segment — one copy total), and the reserve is no longer
    // zero-filled (copy_from_user overwrites every staged byte before any
    // read; a faulting copy returns EFAULT with the buffer discarded).
    //
    // R37 (review-func): DGRAM/SEQPACKET payloads must NEVER be silently
    // truncated — a unix datagram is all-or-nothing (the reference
    // unix_dgram_sendmsg delivers the whole record or fails; there is no
    // partial send). The old RW_CHUNK cap here staged only the first 64KB
    // of a larger datagram and reported a successful partial send: the
    // receiver got a corrupted record, and sendto/sendmsg disagreed (the
    // sendmsg path in this file already stages up to 4*RW_CHUNK whole).
    // DGRAM now stages the entire record bounded at the same 4*RW_CHUNK
    // ceiling, EMSGSIZE above it; STREAM keeps the partial-send staging
    // (POSIX-legal for byte streams).
    if let Some((usock, file_nonblock)) = crate::net::unix::unix_file_of_file(&file) {
        const UNIX_STAGE_MAX: usize = crate::syscall::io::RW_CHUNK.saturating_mul(4);
        let stage = match usock.kind {
            crate::net::unix::UnixKind::Dgram | crate::net::unix::UnixKind::Seqpacket => {
                if len > UNIX_STAGE_MAX {
                    return -(errno::EMSGSIZE as i64);
                }
                len
            }
            _ => len.min(crate::syscall::io::RW_CHUNK),
        };
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        // Capacity is exactly stage; resize zero-fills and the copy
        // overwrites every byte or the call returns EFAULT.
        kbuf.resize(stage, 0);
        // buf_ptr validated with access_ok(len) above; stage <= len;
        // copy_in is the exception-table copy path.
        if crate::arch::uaccess_safe::copy_in(&mut kbuf[..stage], buf_ptr as usize) != 0 {
            return -(errno::EFAULT as i64);
        }
        let dest = if !addr_ptr.is_null() {
            const SOCKADDR_UN_LEN: usize = crate::net::unix::SOCKADDR_UN_LEN;
            let want = ((_addrlen as usize).min(SOCKADDR_UN_LEN)).max(2);
            if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
                return -(errno::EFAULT as i64);
            }
            let mut ubuf = [0u8; SOCKADDR_UN_LEN];
            // validated with access_ok above.
            if crate::arch::uaccess_safe::UserSlice::new(addr_ptr as usize, want)
                .copy_in(&mut ubuf[..want]) != 0
            {
                return -(errno::EFAULT as i64);
            }
            crate::net::unix::parse_sockaddr_un(&ubuf[..want])
        } else {
            None
        };
        let nonblock = file_nonblock || (_flags & MSG_DONTWAIT) != 0;
        let deadline = usock.sndtimeo_deadline();
        return match crate::net::unix::unix_send(
            &usock,
            kbuf,
            alloc::vec::Vec::new(),
            None,
            dest.as_ref(),
            nonblock,
            deadline,
        ) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
    }

    // P0-2: AF_NETLINK — either rtnetlink request(s) (no group
    // destination; execution queues the responses for the matching
    // recv) or a MONITOR MULTICAST to a nonzero nl_groups destination
    // (see sys_sendmsg's netlink branch).
    if let Some((nlsock, _)) = crate::net::netlink::netlink_file_of_file(&file) {
        let stage = len.min(crate::syscall::io::RW_CHUNK);
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        kbuf.resize(stage, 0);
        // buf_ptr validated with access_ok(len) above; stage <= len;
        // copy_in is the exception-table copy path.
        if crate::arch::uaccess_safe::copy_in(&mut kbuf[..stage], buf_ptr as usize) != 0 {
            return -(errno::EFAULT as i64);
        }
        let (dest_pid, dest_groups) = parse_netlink_dest(addr_ptr, _addrlen);
        if dest_groups != 0 {
            let _ = crate::net::netlink::netlink_multicast_send(&nlsock, &kbuf, dest_groups);
            return kbuf.len() as i64;
        }
        if dest_pid != 0 {
            // review F11: user-to-user unicast to the port id.
            return match crate::net::netlink::netlink_send_unicast(&nlsock, &kbuf, dest_pid) {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            };
        }
        return match crate::net::netlink::netlink_send(&nlsock, &kbuf) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET — the buffer is a complete
    // ICMP/IP packet; the sockaddr supplies the destination.
    if let Some((rsock, _)) = crate::net::raw::raw_file_of_file(&file) {
        let stage = len.min(crate::syscall::io::RW_CHUNK);
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        kbuf.resize(stage, 0);
        // buf_ptr validated with access_ok(len) above; stage <= len;
        // copy_in is the exception-table copy path.
        if crate::arch::uaccess_safe::copy_in(&mut kbuf[..stage], buf_ptr as usize) != 0 {
            return -(errno::EFAULT as i64);
        }
        let dest = match parse_raw_send_dest(&rsock, addr_ptr) {
            Ok(d) => d,
            Err(e) => return e,
        };
        return match crate::net::raw::raw_send(&rsock, &kbuf, Some(dest)) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
    }

    // Get socket through the per-process fd table (review NET-C3). The old
    // code first indexed the GLOBAL socket table with the process fd and
    // then "fell back" to indexing the protocol tables with it — both wrong
    // namespaces.
    let socket = match crate::net::socket::socket_of_arc(&file) {
        Some(s) => s,
        // W3: fd resolves but is not a socket -> ENOTSOCK
        None => return -(errno::ENOTSOCK as i64),
    };

    // Out-of-band data is not supported on datagram sockets: MSG_OOB on a
    // UDP send is EOPNOTSUPP (send01/sendto01 invalid-flags cases).
    const MSG_OOB_TX: i32 = 0x01;
    if _flags & MSG_OOB_TX != 0
        && socket.sock_type == crate::net::socket::SocketType::Udp
    {
        return -(errno::EOPNOTSUPP as i64);
    }

    // R35: copy the user payload into a kernel buffer BEFORE the protocol
    // path. The old raw `from_raw_parts(buf_ptr, len)` deref ran INSIDE
    // Socket::send → send_reliable while holding TCP_TABLE_LOCK — user
    // memory was read (and could take a uaccess exception / page-fault
    // detour) inside the table critical section. try_reserve_exact makes
    // an OOM a clean ENOMEM (file.rs convention) instead of the allocator
    // panic handler.
    //
    // R36 (R7-D4 family): bound the staged copy. `len` is bounded only by
    // access_ok (the USER_END ceiling, ~256GB); the fixed 32MB buddy heap
    // means a multi-MB `len` either fails cleanly (ENOMEM) or — worse —
    // SUCCEEDS and transiently monopolizes most of the kernel heap for
    // data the protocol layer accepts only in bounded chunks anyway:
    // TCP takes at most TCP_SEND_MAX_CHUNK per call (partial write is
    // POSIX-legal for stream sockets — R32-N4), and a UDP datagram can
    // never exceed UDP_MAX_DATAGRAM (Linux returns EMSGSIZE above it).
    // sys_read/sys_write/sys_recvfrom stage at RW_CHUNK and sys_sendmsg
    // caps its iovec aggregate at 4*RW_CHUNK for exactly this reason —
    // the R35 kbuf here was the one uncapped outlier.
    let stage = match socket.sock_type {
        crate::net::socket::SocketType::Tcp => {
            len.min(crate::net::tcp::TcpSocket::TCP_SEND_MAX_CHUNK)
        }
        crate::net::socket::SocketType::Udp => {
            if len > crate::net::udp::UDP_MAX_DATAGRAM {
                return -(errno::EMSGSIZE as i64);
            }
            len
        }
    };
    let mut kbuf = alloc::vec::Vec::new();
    if kbuf.try_reserve_exact(stage).is_err() {
        return -(errno::ENOMEM as i64);
    }
    kbuf.resize(stage, 0);
    // buf_ptr validated with access_ok(len) above; stage <= len;
    // copy_in is the exception-table copy path.
    if crate::arch::uaccess_safe::copy_in(&mut kbuf[..stage], buf_ptr as usize) != 0 {
        return -(errno::EFAULT as i64);
    }
    let data = kbuf.as_slice();

    // Parse destination address (if provided). A stream socket that is
    // already connected IGNORES the supplied destination — the peer is
    // the connection and the address bytes are never even parsed (LTP
    // sendto01 "connected TCP" sends to an uninitialized sockaddr and
    // must succeed). Unconnected TCP keeps the parse so the error paths
    // below stay reachable.
    let tcp_connected = socket.sock_type == crate::net::socket::SocketType::Tcp
        && *socket.state.lock() == crate::net::socket::SocketState::Connected;
    let dest_addr = if tcp_connected {
        None
    } else if !addr_ptr.is_null() {
        // R35-fix: parse through the exception-table copy — the old raw
        // from_raw_parts deref of the USER pointer faulted with SUM=0 in
        // syscall context (deterministic KERNPANIC at SockAddrIn::addr,
        // badaddr = the user sockaddr address).
        // P1 IPv6: family-aware parse (sockaddr_in OR sockaddr_in6 with
        // v4-mapped normalization).
        match parse_sockaddr_inet(addr_ptr) {
            Ok(ParsedSockAddr::V4 { addr, port }) => {
                Some((crate::net::ipv6::IpAddr::V4(addr), port))
            }
            Ok(ParsedSockAddr::V6 { addr, port }) => {
                Some((crate::net::ipv6::IpAddr::V6(addr), port))
            }
            Err(_) => {
                // AF_UNIX msg destinations were dispatched above; anything
                // else is not an inet destination.
                return -(errno::EAFNOSUPPORT as i64);
            }
        }
    } else {
        None
    };

    // Send data (W3: through the blocking send engine — blocking sends
    // complete the whole buffer; MSG_DONTWAIT / O_NONBLOCK differentiate).
    let file_nonblock = {
        let fdtable = match crate::sched::get_current_fdtable() {
            Some(t) => t,
            None => return -(errno::EBADF as i64),
        };
        match fdtable.get_file(fd) {
            Some(f) => (f.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0,
            None => return -(errno::EBADF as i64),
        }
    };
    let nonblock = file_nonblock || (_flags & MSG_DONTWAIT) != 0;
    let deadline = socket.sndtimeo_deadline();
    match crate::net::socket::socket_send_ctl(
        &socket,
        data,
        dest_addr,
        nonblock,
        deadline,
        _flags & MSG_MORE != 0,
    ) {
        Ok(bytes_sent) => bytes_sent as i64,
        Err(e) => e as i64,
    }
}

/// sys_getsockname - Get socket local address
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr (output)
/// - args[2]: addrlen - pointer to address length (input/output)
pub fn sys_getsockname(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let addr_ptr = args[1] as *mut u8;
    let addrlen_ptr = args[2] as *mut u32;

    // Linux sockfd_lookup: a nonexistent fd is EBADF; a valid non-socket
    // fd is ENOTSOCK (LTP getsockname01/getpeername01 first cases probe
    // fd=400 and /dev/null).
    // SAFETY: read-only fd table lookup.
    if crate::fs::get_file_fd(fd).is_none() {
        return -(errno::EBADF as i64);
    }
    if addr_ptr.is_null() || addrlen_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4) {
        return -(errno::EFAULT as i64);
    }
    // Read the caller's length ONCE, before any per-family dispatch: a
    // faulting read (unaligned/unmapped len pointer) is EFAULT, and a
    // value above MAX_SOCK_ADDR (128) is EINVAL for every family (Linux
    // move_addr_to_user; LTP's (socklen_t)-1 cases — the AF_UNIX branch
    // used to skip these checks entirely).
    // addrlen_ptr validated with access_ok(4) above; read_user is the
    // exception-table copy path.
    let addrlen_early = match crate::arch::uaccess_safe::read_user::<u32>(addrlen_ptr as usize) {
        Some(v) => v as usize,
        None => return -(errno::EFAULT as i64),
    };
    if addrlen_early > 128 {
        return -(errno::EINVAL as i64);
    }

    // W3: non-socket fd → ENOTSOCK (matching getpeername). The old
    // fallback fabricated 0.0.0.0:0 "success" for any non-socket fd —
    // worse, get_socket_from_fd used to blindly reinterpret private_data,
    // so a pipe fd produced a garbage Socket read.
    // P0-1: AF_UNIX — report the bound (or peer) path; dispatched before
    // the inet addrlen<16 check because a sockaddr_un can legitimately be
    // shorter than a sockaddr_in.
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        if addrlen_early < 2 {
            return -(errno::EINVAL as i64);
        }
        if !crate::arch::uaccess::access_ok(
            addr_ptr as usize,
            crate::net::unix::SOCKADDR_UN_LEN,
        ) {
            return -(errno::EFAULT as i64);
        }
        let name = usock.bound_name.lock().clone();
        // addr_ptr validated with access_ok; exception-table copy.
        crate::net::unix::put_sockaddr_un(addr_ptr, addrlen_ptr, name.as_deref());
        return 0;
    }

    // P0-2: AF_NETLINK — sockaddr_nl { family, portid, groups } is 12
    // bytes, SHORTER than sockaddr_in: dispatch BEFORE the inet
    // addrlen<16 gate (same exemption AF_UNIX gets). The gate used to
    // run first and turned every getsockname on a netlink socket with a
    // correctly-sized buffer into EINVAL — systemd-logind's uevent
    // monitor died at "Failed to set address: Invalid argument" and
    // took the whole gdm login chain down with it (gdm bring-up r3).
    if let Some(nlsock) = crate::net::netlink::netlink_socket_from_fd(fd) {
        // review F6: no 12-byte floor — the reference move_addr_to_user
        // clamps the copy to the caller's *addrlen and stores the full 12
        // (a 6-byte caller object gets 6 bytes, then nl_pid stays visible
        // in the stored length). The old gate returned EINVAL for every
        // short caller object.
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, 12) {
            return -(errno::EFAULT as i64);
        }
        // addr_ptr validated with access_ok; exception-table copy.
        // netlink_getname reports the bound groups as a bit mask, which
        // is the form the socket keeps them in.
        crate::net::netlink::put_sockaddr_nl_bound_groups(
            addr_ptr,
            addrlen_ptr,
            nlsock.portid.load(core::sync::atomic::Ordering::Acquire),
            nlsock.groups.load(core::sync::atomic::Ordering::Acquire),
        );
        return 0;
    }

    // Inet path: a sockaddr_in needs the full 16 bytes.
    // SAFETY: addrlen_ptr validated with access_ok(4); get_user is the
    // exception-table copy path (SUM=0 safe). A faulting read (unaligned
    // or unmapped len pointer) is EFAULT, never a silent 0 (LTP
    // getsockname01/getpeername01 "(socklen_t *)1" cases). Linux
    // move_addr_to_user also rejects lengths above MAX_SOCK_ADDR (128)
    // with EINVAL (the (socklen_t)-1 cases).
    let addrlen = addrlen_early;
    if addrlen < 16 {
        return -(errno::EINVAL as i64);
    }
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, 16) {
        return -(errno::EFAULT as i64);
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET — sockaddr_in / sockaddr_ll.
    if let Some(rsock) = crate::net::raw::raw_socket_from_fd(fd) {
        let want = if rsock.kind == crate::net::raw::RawKind::Packet { 20 } else { 16 };
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
            return -(errno::EFAULT as i64);
        }
        // addr_ptr validated with access_ok; exception-table copy.
        crate::net::raw::put_sockaddr_raw(&rsock, addr_ptr, addrlen_ptr);
        return 0;
    }

    let Some(socket) = crate::net::socket::get_socket_from_fd(fd) else {
        return -(errno::ENOTSOCK as i64);
    };

    // UDP sockets that were implicitly bound report the assigned port;
    // connect()-bound TCP sockets likewise (mirror the protocol table).
    if *socket.local_port.lock() == 0 {
        match socket.sock_type {
            crate::net::socket::SocketType::Tcp => {
                let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                if tcp_fd_v >= 0 {
                    let tcp_fd = tcp_fd_v;
                    let p = crate::net::tcp::tcp_local_port(tcp_fd);
                    if p != 0 {
                        *socket.local_port.lock() = p;
                    }
                }
            }
            crate::net::socket::SocketType::Udp => {
                let udp_fd_v = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
                if udp_fd_v >= 0 {
                    let udp_fd = udp_fd_v;
                    let p = crate::net::udp::udp_local_port(udp_fd);
                    if p != 0 {
                        *socket.local_port.lock() = p;
                    }
                }
            }
        }
    }

    let local_addr = *socket.local_addr.lock();
    let local_port = *socket.local_port.lock();
    // P1 IPv6: v6 sockets report sockaddr_in6 (a v4 local address as
    // v4-mapped). The write length and the access_ok bound are the
    // FAMILY size — the old code validated only 16 bytes and then let a
    // v6 socket push 28 bytes past that (three unchecked user words),
    // and copied the full struct even when the caller's buffer was
    // shorter (move_addr_to_user copies min(*addrlen, klen)).
    let want = if socket.is_ipv6() { 28 } else { 16 };
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
        return -(errno::EFAULT as i64);
    }
    // addr_ptr/addrlen_ptr validated with access_ok; the writers are
    // the exception-table copy path.
    if socket.is_ipv6() {
        let local6 = *socket.local_addr6.lock();
        let addr6 = if local6 == crate::net::ipv6::IPV6_ADDR_UNSPECIFIED {
            crate::net::ipv6::v4_to_mapped(local_addr)
        } else {
            local6
        };
        put_sockaddr_in6(addr_ptr as usize, addrlen_ptr as usize, addrlen, local_port, addr6);
    } else {
        put_sockaddr_in(addr_ptr as usize, addrlen_ptr as usize, addrlen, local_port, local_addr);
    }
    0
}

/// sys_getpeername - Get socket peer address
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr (output)
/// - args[2]: addrlen - pointer to address length (input/output)
pub fn sys_getpeername(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let addr_ptr = args[1] as *mut u8;
    let addrlen_ptr = args[2] as *mut u32;

    // Linux sockfd_lookup: a nonexistent fd is EBADF; a valid non-socket
    // fd is ENOTSOCK (LTP getsockname01/getpeername01 first cases probe
    // fd=400 and /dev/null).
    // SAFETY: read-only fd table lookup.
    if crate::fs::get_file_fd(fd).is_none() {
        return -(errno::EBADF as i64);
    }
    if addr_ptr.is_null() || addrlen_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4) {
        return -(errno::EFAULT as i64);
    }
    // Read the caller's length ONCE, before any per-family dispatch: a
    // faulting read (unaligned/unmapped len pointer) is EFAULT, and a
    // value above MAX_SOCK_ADDR (128) is EINVAL for every family (Linux
    // move_addr_to_user; LTP's (socklen_t)-1 cases — the AF_UNIX branch
    // used to skip these checks entirely).
    // addrlen_ptr validated with access_ok(4) above; read_user is the
    // exception-table copy path.
    let addrlen_early = match crate::arch::uaccess_safe::read_user::<u32>(addrlen_ptr as usize) {
        Some(v) => v as usize,
        None => return -(errno::EFAULT as i64),
    };
    if addrlen_early > 128 {
        return -(errno::EINVAL as i64);
    }

    // P0-1: AF_UNIX — the peer's bound path (or the connected DGRAM name).
    // Dispatched before the inet addrlen<16 check: a sockaddr_un can be
    // shorter than a sockaddr_in.
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        if addrlen_early < 2 {
            return -(errno::EINVAL as i64);
        }
        if *usock.state.lock() != crate::net::unix::UnixState::Connected {
            return -(errno::ENOTCONN as i64);
        }
        if !crate::arch::uaccess::access_ok(
            addr_ptr as usize,
            crate::net::unix::SOCKADDR_UN_LEN,
        ) {
            return -(errno::EFAULT as i64);
        }
        let name = match usock.kind {
            crate::net::unix::UnixKind::Stream | crate::net::unix::UnixKind::Seqpacket => {
                crate::net::unix::unix_peer_bound_name(&usock)
            }
            crate::net::unix::UnixKind::Dgram => usock.dgram_peer.lock().clone(),
        };
        // addr_ptr validated with access_ok; exception-table copy.
        crate::net::unix::put_sockaddr_un(addr_ptr, addrlen_ptr, name.as_deref());
        return 0;
    }

    // AF_NETLINK: netlink_getname fills { AF_NETLINK, nl_peer_pid,
    // dst_group } from the socket's stored peer and has no ENOTCONN
    // path — an unconnected socket simply reports peer pid 0. Dispatched
    // before the inet addrlen<16 gate (a sockaddr_nl is 12 bytes, same
    // exemption AF_UNIX and the netlink getsockname branch get).
    if let Some(nlsock) = crate::net::netlink::netlink_socket_from_fd(fd) {
        if !crate::arch::uaccess::access_ok(addr_ptr as usize, crate::net::netlink::SOCKADDR_NL_LEN)
        {
            return -(errno::EFAULT as i64);
        }
        // addr_ptr validated with access_ok; exception-table copy.
        crate::net::netlink::put_sockaddr_nl_bound_groups(
            addr_ptr,
            addrlen_ptr,
            nlsock.peer_portid.load(core::sync::atomic::Ordering::Acquire),
            nlsock.dst_group.load(core::sync::atomic::Ordering::Acquire),
        );
        return 0;
    }

    // Inet path: a sockaddr_in needs the full 16 bytes.
    // SAFETY: addrlen_ptr validated with access_ok(4); get_user is the
    // exception-table copy path (SUM=0 safe). A faulting read (unaligned
    // or unmapped len pointer) is EFAULT, never a silent 0 (LTP
    // getsockname01/getpeername01 "(socklen_t *)1" cases). Linux
    // move_addr_to_user also rejects lengths above MAX_SOCK_ADDR (128)
    // with EINVAL (the (socklen_t)-1 cases).
    let addrlen = addrlen_early;
    if addrlen < 16 {
        return -(errno::EINVAL as i64);
    }
    if !crate::arch::uaccess::access_ok(addr_ptr as usize, 16) {
        return -(errno::EFAULT as i64);
    }

    // Try new socket layer
    if let Some(socket) = crate::net::socket::get_socket_from_fd(fd) {
        let state = *socket.state.lock();
        if state == crate::net::socket::SocketState::Connected {
            let peer_addr = *socket.remote_addr.lock();
            let peer_port = *socket.remote_port.lock();
            // Same family-sized bound + caller-length clamp as
            // getsockname above (the old code validated 16 bytes and let
            // a v6 socket write 28, unclamped by *addrlen).
            let want = if socket.is_ipv6() { 28 } else { 16 };
            if !crate::arch::uaccess::access_ok(addr_ptr as usize, want) {
                return -(errno::EFAULT as i64);
            }
            // SAFETY: addr_ptr/addrlen_ptr validated with access_ok; exception-table copy.
            if socket.is_ipv6() {
                put_sockaddr_in6(
                    addr_ptr as usize,
                    addrlen_ptr as usize,
                    addrlen,
                    peer_port,
                    *socket.remote_addr6.lock(),
                );
            } else {
                put_sockaddr_in(addr_ptr as usize, addrlen_ptr as usize, addrlen, peer_port, peer_addr);
            }
            return 0;
        }
        return -(errno::ENOTCONN as i64);
    }

    -(errno::ENOTSOCK as i64)
}

/// sys_setsockopt - Set socket options
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: level - protocol level
/// - args[2]: optname - option name
/// - args[3]: optval - option value
/// - args[4]: optlen - option length
pub fn sys_setsockopt(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let level = args[1] as i32;
    let optname = args[2] as i32;
    let optval = args[3] as *const u8;
    let optlen = args[4] as u32;

    // SOL_SOCKET = 1
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    const SO_TYPE: i32 = 3;
    const SO_ERROR: i32 = 4;
    const SO_DONTROUTE: i32 = 5;
    const SO_BROADCAST: i32 = 6;
    const SO_SNDBUF: i32 = 7;
    const SO_RCVBUF: i32 = 8;
    const SO_KEEPALIVE: i32 = 9;
    const SO_OOBINLINE: i32 = 10;
    const SO_NO_CHECK: i32 = 11;
    const SO_PRIORITY: i32 = 12;
    const SO_LINGER: i32 = 13;
    const SO_BSDCOMPAT: i32 = 14;
    const SO_REUSEPORT: i32 = 15;
    const SO_PASSCRED: i32 = 16;
    const SO_PEERCRED: i32 = 17;
    const SO_RCVLOWAT: i32 = 18;
    const SO_SNDLOWAT: i32 = 19;
    const SO_RCVTIMEO: i32 = 20;
    const SO_SNDTIMEO: i32 = 21;
    // IPPROTO_TCP = 6
    const IPPROTO_TCP: i32 = 6;
    const TCP_NODELAY: i32 = 1;
    const TCP_CORK: i32 = 3;
    const TCP_KEEPIDLE: i32 = 4;
    const TCP_KEEPINTVL: i32 = 5;
    const TCP_KEEPCNT: i32 = 6;
    // IPPROTO_IP = 0
    const IPPROTO_IP: i32 = 0;
    const IP_TOS: i32 = 1;
    const IP_TTL: i32 = 2;
    const IP_PKTINFO: i32 = 8;
    const IP_RECVTTL: i32 = 12;
    const IP_MULTICAST_TTL: i32 = 33;
    const IP_MULTICAST_LOOP: i32 = 34;
    const IP_ADD_MEMBERSHIP: i32 = 35;
    const IP_DROP_MEMBERSHIP: i32 = 36;

    // Reference argument validation order (do_sock_setsockopt →
    // sock_common_setsockopt): a NEGATIVE optlen is EINVAL; a NULL
    // optval with a nonzero optlen is EFAULT (LTP setsockopt01's
    // invalid-buffer and invalid-optlen cases; both used to succeed
    // here).
    if (args[4] as u32 as i32) < 0 {
        return -(errno::EINVAL as i64);
    }
    if optval.is_null() && optlen != 0 {
        return -(errno::EFAULT as i64);
    }
    if !optval.is_null() && optlen > 0 {
        if !crate::arch::uaccess::access_ok(optval as usize, optlen as usize) {
            return -(errno::EFAULT as i64);
        }
    }

    // A nonexistent fd is EBADF BEFORE any socket-ness test (reference
    // sockfd_lookup); the old order answered ENOTSOCK for fd=-1.
    if crate::fs::file::get_file_fd_safe(fd).is_none() {
        return -(errno::EBADF as i64);
    }

    // SOL_SOCKET int-valued options need optlen >= sizeof(int) — the
    // reference's sock_setsockopt size floors answer EINVAL for short
    // buffers (LTP setsockopt01's invalid-optlen case). Every
    // SOL_SOCKET option we implement reads an int or larger.
    const SOL_SOCKET_CHK: i32 = 1;
    if level == SOL_SOCKET_CHK && optlen < 4 {
        return -(errno::EINVAL as i64);
    }

    // Validate fd is a socket (W3: get_socket_from_fd verifies the ops
    // table — non-socket fds are ENOTSOCK, not type-confused pointers).
    // P0-1/P0-2: AF_UNIX / AF_NETLINK sockets never resolve through
    // get_socket_from_fd (different ops tables) — dispatch them first.
    let read_i32 = |need: u32| -> Option<i32> {
        if optlen < need || optval.is_null() {
            return None;
        }
        let mut b = [0u8; 4];
        // access_ok(4) was verified (optlen >= need >= 4); copy_in is
        // the exception-table copy path.
        if crate::arch::uaccess_safe::copy_in(&mut b, optval as usize) != 0 {
            return None;
        }
        Some(i32::from_ne_bytes(b))
    };

    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        let read_tv = || -> Option<u64> {
            if optval.is_null() || optlen < 8 {
                return None;
            }
            let mut tv = [0u8; 16];
            let cpy = core::cmp::min(optlen as usize, 16);
            // access_ok covered optlen bytes at fn entry; copy_in is
            // the exception-table copy path.
            if crate::arch::uaccess_safe::copy_in(&mut tv[..cpy], optval as usize) != 0 {
                return None;
            }
            let sec = i64::from_ne_bytes(tv[0..8].try_into().unwrap());
            let usec = i64::from_ne_bytes(tv[8..16].try_into().unwrap());
            if sec < 0 || usec < 0 {
                return None;
            }
            Some((sec as u64).saturating_mul(1_000_000).saturating_add(usec as u64))
        };
        return crate::net::unix::unix_setsockopt(
            &usock,
            level,
            optname,
            &|| read_i32(4),
            &read_tv,
        ) as i64;
    }
    if let Some(nlsock) = crate::net::netlink::netlink_socket_from_fd(fd) {
        // SOL_NETLINK (270): NETLINK_ADD_MEMBERSHIP (1) /
        // NETLINK_DROP_MEMBERSHIP (2) update the socket's group
        // subscription mask (the reference's
        // netlink_update_subscription_socket_bit — membership is one
        // bit, group N -> mask bit N-1). This is how sd-device-monitor
        // subscribes: it binds sockaddr_nl.nl_groups=0 and JOINS its
        // group here (ub2404: pid 1's device monitor joins group 2, the
        // udev-processed event feed — with membership ignored it bound
        // groups=0x0, received nothing, and every dev-*.device unit
        // timed out taking serial-getty@ttyS0's dependency with it).
        // Everything else (NETLINK_PKTINFO etc.) is accept-and-ignore;
        // an error here once killed systemd-logind's device monitor
        // ("Failed to create udev watchers") and with it the whole gdm
        // login chain (gdm bring-up r3).
        const SOL_NETLINK_LEVEL: i32 = 270;
        if level == SOL_NETLINK_LEVEL {
            if optname == 1 || optname == 2 {
                let group = match read_i32(4) {
                    Some(v) if (1..=32).contains(&v) => v as u32,
                    _ => return -(errno::EINVAL as i64),
                };
                let bit = 1u32 << (group - 1);
                if optname == 1 {
                    nlsock
                        .groups
                        .fetch_or(bit, core::sync::atomic::Ordering::AcqRel);
                } else {
                    nlsock
                        .groups
                        .fetch_and(!bit, core::sync::atomic::Ordering::AcqRel);
                }
            }
            return 0;
        }
        return match level {
            SOL_SOCKET => match optname {
                SO_RCVTIMEO | SO_SNDTIMEO => {
                    let mut tv = [0u8; 16];
                    if optval.is_null() || optlen < 8 {
                        return -(errno::EINVAL as i64);
                    }
                    let cpy = core::cmp::min(optlen as usize, 16);
                    // access_ok covered optlen bytes at fn entry;
                    // copy_in is the exception-table copy path.
                    if crate::arch::uaccess_safe::copy_in(&mut tv[..cpy], optval as usize) != 0 {
                        return -(errno::EFAULT as i64);
                    }
                    let sec = i64::from_ne_bytes(tv[0..8].try_into().unwrap());
                    let usec = i64::from_ne_bytes(tv[8..16].try_into().unwrap());
                    if sec < 0 || usec < 0 {
                        return -(errno::EINVAL as i64);
                    }
                    let us = (sec as u64)
                        .saturating_mul(1_000_000)
                        .saturating_add(usec as u64);
                    let mut opts = nlsock.options.lock();
                    if optname == SO_RCVTIMEO {
                        opts.rcvtimeo_us = us;
                    } else {
                        opts.sndtimeo_us = us;
                    }
                    0
                }
                SO_SNDBUF | SO_RCVBUF => {
                    let v = match read_i32(4) {
                        Some(v) => v,
                        None => return -(errno::EFAULT as i64),
                    };
                    let mut opts = nlsock.options.lock();
                    let doubled = (v.saturating_mul(2).max(2048)) as u32;
                    if optname == SO_SNDBUF {
                        opts.sndbuf = doubled;
                    } else {
                        opts.rcvbuf = doubled;
                    }
                    0
                }
                // OH Phase 1 (R7): ueventd sets SO_PASSCRED and drops any
                // uevent whose recvmsg lacks an SCM_CREDENTIALS cmsg.
                SO_PASSCRED => {
                    let v = match read_i32(4) {
                        Some(v) => v,
                        None => return -(errno::EFAULT as i64),
                    };
                    nlsock.options.lock().passcred = v != 0;
                    0
                }
                _ => 0, // accepted-and-ignored
            },
            _ => -(errno::ENOPROTOOPT as i64),
        };
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET socket options — SO_RCVTIMEO
    // real, IP_TTL stored, the tool-relevant SOL_SOCKET set accepted.
    if let Some(rsock) = crate::net::raw::raw_socket_from_fd(fd) {
        const SO_RCVTIMEO_RAW: i32 = 20;
        const SO_SNDBUF_RAW: i32 = 7;
        const SO_RCVBUF_RAW: i32 = 8;
        const SO_BROADCAST_RAW: i32 = 6;
        const SO_BINDTODEVICE_RAW: i32 = 25;
        const IP_TTL_RAW: i32 = 2;
        return match (level, optname) {
            (1, SO_RCVTIMEO_RAW) => {
                if optval.is_null() || optlen < 8 {
                    return -(errno::EINVAL as i64);
                }
                let mut tv = [0u8; 16];
                let cpy = core::cmp::min(optlen as usize, 16);
                // access_ok covered optlen bytes at fn entry;
                // copy_in is the exception-table copy path.
                if crate::arch::uaccess_safe::copy_in(&mut tv[..cpy], optval as usize) != 0 {
                    return -(errno::EFAULT as i64);
                }
                let sec = i64::from_ne_bytes(tv[0..8].try_into().unwrap());
                let usec = i64::from_ne_bytes(tv[8..16].try_into().unwrap());
                if sec < 0 || usec < 0 {
                    return -(errno::EINVAL as i64);
                }
                let us = (sec as u64)
                    .saturating_mul(1_000_000)
                    .saturating_add(usec as u64);
                rsock.rcvtimeo_us.store(us, core::sync::atomic::Ordering::Relaxed);
                0
            }
            (1, SO_BROADCAST_RAW) => {
                let v = read_i32(4).unwrap_or(0);
                rsock.options.lock().broadcast = v != 0;
                0
            }
            // SO_BINDTODEVICE takes an ifname string; with a single eth0
            // the bind is a no-op but must SUCCEED (udhcpc hard-fails).
            (1, SO_BINDTODEVICE_RAW) => 0,
            (1, SO_SNDBUF_RAW | SO_RCVBUF_RAW | 26 /* SO_ATTACH_FILTER */) => 0,
            (0, IP_TTL_RAW) => {
                match read_i32(4) {
                    Some(v) if (1..=255).contains(&v) => {
                        *rsock.ttl.lock() = v as u8;
                        0
                    }
                    _ => -(errno::EINVAL as i64),
                }
            }
            (0, 1 /* IP_TOS */ | 33 /* IP_MULTICAST_TTL */ | 34 /* IP_MULTICAST_LOOP */
                | 8 /* IP_PKTINFO */ | 12 /* IP_RECVTTL */) => 0,
            (263, _) => 0, // SOL_PACKET (PACKET_AUXDATA)
            _ => -(errno::ENOPROTOOPT as i64),
        };
    }

    let socket = match crate::net::socket::get_socket_from_fd(fd) {
        Some(s) => s,
        None => return -(errno::ENOTSOCK as i64),
    };

    match level {
        SOL_SOCKET => match optname {
            SO_RCVTIMEO | SO_SNDTIMEO => {
                // W3: struct timeval { i64 tv_sec; i64 tv_usec } — the value
                // now TAKES EFFECT (blocking recv/send bounded by it).
                if optval.is_null() || optlen < 8 {
                    return -(errno::EINVAL as i64);
                }
                let mut tv = [0u8; 16];
                // SAFETY: optlen >= 8 and access_ok covered optlen bytes;
                // copy 16 only when the buffer allows, else 8.
                let cpy = core::cmp::min(optlen as usize, 16);
                if cpy < 8 {
                    return -(errno::EINVAL as i64);
                }
                if !crate::arch::uaccess::access_ok(optval as usize, cpy) {
                    return -(errno::EFAULT as i64);
                }
                // cpy <= 16, optval validated; copy_in is the
                // exception-table copy path.
                if crate::arch::uaccess_safe::copy_in(&mut tv[..cpy], optval as usize) != 0 {
                    return -(errno::EFAULT as i64);
                }
                let sec = i64::from_ne_bytes(tv[0..8].try_into().unwrap());
                let usec = i64::from_ne_bytes(tv[8..16].try_into().unwrap());
                if sec < 0 || usec < 0 {
                    return -(errno::EINVAL as i64);
                }
                let us = (sec as u64)
                    .saturating_mul(1_000_000)
                    .saturating_add(usec as u64);
                let mut opts = socket.options.lock();
                if optname == SO_RCVTIMEO {
                    opts.rcvtimeo_us = us;
                } else {
                    opts.sndtimeo_us = us;
                }
                0
            }
            SO_REUSEADDR => {
                // W3: stored and CHECKED at bind (mirrored into the TCP
                // protocol slot; both binders must opt in to coexist).
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                socket.options.lock().reuseaddr = v != 0;
                let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                if tcp_fd_v >= 0 {
                    let tcp_fd = tcp_fd_v;
                    crate::net::tcp::tcp_set_reuseaddr(tcp_fd, v != 0);
                }
                0
            }
            SO_REUSEPORT => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                socket.options.lock().reuseport = v != 0;
                0
            }
            SO_SNDBUF | SO_RCVBUF => {
                // W3: stored (doubled like Linux) and reported by getsockopt.
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                let mut opts = socket.options.lock();
                let doubled = (v.saturating_mul(2).max(2048)) as u32;
                if optname == SO_SNDBUF {
                    opts.sndbuf = doubled;
                    // bigalloc fix: mirror into the TCP protocol slot — the
                    // send path enforces this as its high-water mark (the
                    // sender and the wait-round predicate must read the same
                    // bound, see tcp_send_ready).
                    let tfd = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                    if tfd >= 0 {
                        drop(opts);
                        crate::net::tcp::tcp_set_sndbuf(tfd, doubled);
                        return 0;
                    }
                } else {
                    opts.rcvbuf = doubled;
                }
                0
            }
            // SO_KEEPALIVE (P2 fake-success cleanup): stored, mirrored into
            // the TCP protocol slot, and enforced — the timer tick arms a
            // keepidle/keepintvl/keepcnt probe cycle (defaults 2h/75s/9).
            SO_KEEPALIVE => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                let (idle, intvl, cnt) = {
                    let mut opts = socket.options.lock();
                    opts.keepalive = v != 0;
                    (opts.keepidle_s, opts.keepintvl_s, opts.keepcnt)
                };
                let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                if tcp_fd_v >= 0 {
                    crate::net::tcp::tcp_set_keepalive(tcp_fd_v, v != 0, idle, intvl, cnt);
                }
                0
            }
            // SO_BROADCAST (P2): stored and ENFORCED — a UDP sendto a
            // broadcast address without it returns EACCES (udp_send_locked).
            SO_BROADCAST => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                socket.options.lock().broadcast = v != 0;
                let udp_fd_v = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
                if udp_fd_v >= 0 {
                    crate::net::udp::udp_set_broadcast(udp_fd_v, v != 0);
                }
                0
            }
            // SO_LINGER (P2): struct linger { int l_onoff; int l_linger }.
            // Stored; close() honors it — l_onoff&&l_linger>0 blocks until
            // the send path drains (bounded by l_linger seconds),
            // l_onoff&&l_linger==0 aborts with RST + data drop.
            SO_LINGER => {
                if optval.is_null() || optlen < 8 {
                    return -(errno::EINVAL as i64);
                }
                let mut raw = [0u8; 8];
                // optlen >= 8 and access_ok covered optlen at entry;
                // copy_in is the exception-table copy path.
                if crate::arch::uaccess_safe::copy_in(&mut raw, optval as usize) != 0 {
                    return -(errno::EFAULT as i64);
                }
                let onoff = i32::from_ne_bytes(raw[0..4].try_into().unwrap());
                let linger = i32::from_ne_bytes(raw[4..8].try_into().unwrap());
                if linger < 0 {
                    return -(errno::EINVAL as i64);
                }
                let mut opts = socket.options.lock();
                opts.linger_on = onoff != 0;
                opts.linger_secs = linger as u32;
                0
            }
            // Accepted-and-ignored (no operational effect in this stack):
            SO_DONTROUTE | SO_OOBINLINE
            | SO_NO_CHECK | SO_BSDCOMPAT | SO_PASSCRED | SO_RCVLOWAT
            | SO_SNDLOWAT | SO_PRIORITY => 0,
            // P0-2: SO_BINDTODEVICE (25) takes an ifname string; with one
            // eth0 the bind is a no-op but must SUCCEED — udhcpc's
            // udhcp_listen_socket hard-fails (xfunc_die) when it errors.
            25 => 0,
            SO_TYPE | SO_ERROR | SO_PEERCRED => {
                -(errno::ENOPROTOOPT as i64) // Read-only options
            }
            // W3: unknown options are no longer silently accepted.
            _ => -(errno::ENOPROTOOPT as i64),
        },
        IPPROTO_TCP => match optname {
            // P2: keepalive tunables — stored, validated (>= 1 like Linux)
            // and mirrored into the protocol slot.
            TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                if v < 1 {
                    return -(errno::EINVAL as i64);
                }
                let (ka, idle, intvl, cnt) = {
                    let mut opts = socket.options.lock();
                    match optname {
                        TCP_KEEPIDLE => opts.keepidle_s = v as u32,
                        TCP_KEEPINTVL => opts.keepintvl_s = v as u32,
                        _ => opts.keepcnt = v as u32,
                    }
                    (opts.keepalive, opts.keepidle_s, opts.keepintvl_s, opts.keepcnt)
                };
                let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                if tcp_fd_v >= 0 {
                    crate::net::tcp::tcp_set_keepalive(tcp_fd_v, ka, idle, intvl, cnt);
                }
                0
            }
            TCP_NODELAY | TCP_CORK => 0,
            _ => -(errno::ENOPROTOOPT as i64),
        },
        IPPROTO_IP => match optname {
            // P2 IP_TTL: stored (1..=255 like Linux) and pushed into the
            // IPv4 header on transmit (TCP and UDP paths).
            IP_TTL => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                if !(1..=255).contains(&v) {
                    return -(errno::EINVAL as i64);
                }
                socket.options.lock().ttl = v as u32;
                let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                if tcp_fd_v >= 0 {
                    crate::net::tcp::tcp_set_ttl(tcp_fd_v, v as u8);
                }
                let udp_fd_v = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
                if udp_fd_v >= 0 {
                    crate::net::udp::udp_set_ttl(udp_fd_v, v as u8);
                }
                0
            }
            // P2 multicast (IPPROTO_IP): IP_ADD_MEMBERSHIP /
            // IP_DROP_MEMBERSHIP carry struct ip_mreq { imr_multiaddr,
            // imr_interface } (8 bytes). The group is stored on the UDP
            // protocol slot and an IGMPv2 report/leave is emitted; the
            // interface address is accepted but ignored (single NIC).
            IP_ADD_MEMBERSHIP | IP_DROP_MEMBERSHIP => {
                if optlen < 8 {
                    return -(errno::EINVAL as i64);
                }
                let mut raw = [0u8; 8];
                // optlen >= 8 and access_ok covered optval at entry;
                // copy_in is the exception-table copy path.
                if crate::arch::uaccess_safe::copy_in(&mut raw, optval as usize) != 0 {
                    return -(errno::EFAULT as i64);
                }
                let group = u32::from_be_bytes(raw[0..4].try_into().unwrap());
                let udp_fd_v = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
                if udp_fd_v < 0 {
                    return -(errno::EINVAL as i64); // not a UDP socket
                }
                let r = if optname == IP_ADD_MEMBERSHIP {
                    crate::net::udp::udp_add_membership(udp_fd_v, group)
                } else {
                    crate::net::udp::udp_drop_membership(udp_fd_v, group)
                };
                if r != 0 {
                    -(r.abs() as i64)
                } else {
                    0
                }
            }
            // IP_PKTINFO / IP_RECVTTL: stored flags. While set, recvmsg
            // attaches the matching cmsg (struct in_pktinfo / int TTL) to
            // every received IPv4 datagram — see deliver_udp_ip_cmsgs.
            // systemd-resolved sets both on its DNS stub listener and
            // treats any other answer as fatal.
            IP_PKTINFO | IP_RECVTTL => {
                let v = match read_i32(4) {
                    Some(v) => v,
                    None => return -(errno::EFAULT as i64),
                };
                let mut opts = socket.options.lock();
                if optname == IP_PKTINFO {
                    opts.ip_pktinfo = v != 0;
                } else {
                    opts.ip_recvttl = v != 0;
                }
                0
            }
            IP_TOS | IP_MULTICAST_TTL | IP_MULTICAST_LOOP => 0,
            // RFC 3678 MCAST_JOIN_GROUP (42) / MCAST_LEAVE_GROUP (45):
            // struct group_req { u32 gr_interface; pad; sockaddr_storage
            // gr_group } — 136 bytes. Membership lives on the Socket, so
            // TCP sockets can join (LTP accept02 arms a listener) and
            // accepted clones start membership-free (LEAVE → EADDRNOTAVAIL).
            42 | 45 => {
                if optlen < 136 || optval.is_null() {
                    return -(errno::EINVAL as i64);
                }
                let mut greq = [0u8; 136];
                // optlen >= 136 and access_ok covered optval at entry;
                // copy_in is the exception-table copy path.
                if crate::arch::uaccess_safe::copy_in(&mut greq, optval as usize) != 0 {
                    return -(errno::EFAULT as i64);
                }
                // sockaddr_storage: family at 0; sockaddr_in sin_addr at
                // offset 4 within the group (group starts at offset 8).
                let family = u16::from_ne_bytes([greq[8], greq[9]]);
                if family != 2 {
                    // AF_INET6 groups: EAFNOSUPPORT on an inet4-only stack
                    // would be Linux's answer for a non-inet group source.
                    return -(errno::EAFNOSUPPORT as i64);
                }
                let group = u32::from_be_bytes(greq[12..16].try_into().unwrap());
                // Multicast range check (224.0.0.0/4) — Linux rejects other
                // addresses with EINVAL.
                if group >> 28 != 0xE {
                    return -(errno::EINVAL as i64);
                }
                let mut opts = socket.options.lock();
                if optname == 42 {
                    if !opts.mcast_groups[..opts.mcast_group_count as usize].contains(&group) {
                        let idx = opts.mcast_group_count as usize;
                        if idx < opts.mcast_groups.len() {
                            opts.mcast_groups[idx] = group;
                            opts.mcast_group_count += 1;
                        }
                    }
                    0
                } else {
                    match opts.mcast_groups[..opts.mcast_group_count as usize]
                        .iter()
                        .position(|&g| g == group)
                    {
                        Some(i) => {
                            let last = opts.mcast_group_count as usize - 1;
                            opts.mcast_groups[i] = opts.mcast_groups[last];
                            opts.mcast_group_count -= 1;
                            0
                        }
                        None => {
                            -(errno::EADDRNOTAVAIL as i64)
                        }
                    }
                }
            }
            _ => -(errno::ENOPROTOOPT as i64),
        },
        // W3: unknown levels are no longer silently accepted.
        _ => -(errno::ENOPROTOOPT as i64),
    }
}

/// sys_getsockopt - Get socket options
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: level - protocol level
/// - args[2]: optname - option name
/// - args[3]: optval - option value (output)
/// - args[4]: optlen - option length (input/output)
pub fn sys_getsockopt(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let level = args[1] as i32;
    let optname = args[2] as i32;
    let optval = args[3] as *mut u8;
    let optlen_ptr = args[4] as *mut u32;

    const SOL_SOCKET: i32 = 1;
    const SO_TYPE: i32 = 3;
    const SO_ERROR: i32 = 4;
    const SO_REUSEADDR: i32 = 2;
    const SO_REUSEPORT: i32 = 15;
    const SO_KEEPALIVE: i32 = 9;
    const SO_BROADCAST: i32 = 6;
    const SO_SNDBUF: i32 = 7;
    const SO_RCVBUF: i32 = 8;
    const SO_LINGER: i32 = 13;
    const SO_RCVLOWAT: i32 = 18;
    const SO_SNDLOWAT: i32 = 19;
    const SO_RCVTIMEO: i32 = 20;
    const SO_SNDTIMEO: i32 = 21;
    const SO_PEERCRED: i32 = 17;
    const SO_DOMAIN: i32 = 39;
    const SO_ACCEPTCONN: i32 = 30;
    const SO_PROTOCOL: i32 = 38;
    const IPPROTO_TCP: i32 = 6;
    const TCP_NODELAY: i32 = 1;
    const TCP_INFO: i32 = 11;
    const TCP_CORK: i32 = 3;
    const TCP_KEEPIDLE: i32 = 4;
    const TCP_KEEPINTVL: i32 = 5;
    const TCP_KEEPCNT: i32 = 6;
    const IPPROTO_IP: i32 = 0;
    const IP_TOS: i32 = 1;
    const IP_TTL: i32 = 2;
    const IP_PKTINFO: i32 = 8;
    const IP_RECVTTL: i32 = 12;

    // Linux sockfd_lookup: a nonexistent fd is EBADF, a valid non-socket
    // fd is ENOTSOCK (LTP getsockopt01 probes fd=400 then /dev/null).
    // SAFETY: read-only fd table lookup.
    if crate::fs::get_file_fd(fd).is_none() {
        return -(errno::EBADF as i64);
    }
    // NETLINK_LIST_MEMBERSHIPS handles optval == NULL itself (the size
    // query): the reference's af_netlink.c case runs before any blanket
    // optval check — its loop writes nothing when the buffer is too
    // small or NULL, and the group count comes back through optlen.
    // The blanket NULL rejection below turned systemd's netlink size
    // query into EFAULT ("Failed to open netlink, ignoring: Bad
    // address") and with it the whole device-monitor setup.
    const SOL_NETLINK_GET: i32 = 270;
    const NETLINK_LIST_MEMBERSHIPS_GET: i32 = 9;
    if level == SOL_NETLINK_GET && optname == NETLINK_LIST_MEMBERSHIPS_GET {
        if optlen_ptr.is_null() {
            return -(errno::EFAULT as i64);
        }
        let Some(nlsock) = crate::net::netlink::netlink_socket_from_fd(fd) else {
            return -(errno::ENOTSOCK as i64);
        };
        let groups = nlsock.groups.load(core::sync::atomic::Ordering::Acquire);
        let cap = if optval.is_null() {
            0usize
        } else {
            match crate::arch::uaccess_safe::read_user::<u32>(optlen_ptr as usize) {
                Some(v) => core::cmp::min(v as usize / 4, 32),
                None => 0,
            }
        };
        let mut pos = 0u32;
        for idx in 0..32u32 {
            if groups & (1u32 << idx) != 0 {
                if (pos as usize) < cap {
                    let bytes = idx.to_le_bytes();
                    let uncopied = crate::arch::uaccess::copy_to_user(
                        optval.wrapping_add(pos as usize * 4),
                        bytes.as_ptr(),
                        4,
                    );
                    if uncopied != 0 {
                        return -(errno::EFAULT as i64);
                    }
                }
                pos += 1;
            }
        }
        // put_user(pos, optlen): the count lands even when optval was
        // NULL (the size query).
        let count = pos.to_le_bytes();
        let uncopied = crate::arch::uaccess::copy_to_user(
            optlen_ptr as *mut u8,
            count.as_ptr(),
            4,
        );
        if uncopied != 0 {
            return -(errno::EFAULT as i64);
        }
        return pos as i64;
    }
    if optval.is_null() || optlen_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(optlen_ptr as usize, 4) {
        return -(errno::EFAULT as i64);
    }
    // optlen_ptr validated with access_ok; read_user is the
    // exception-table copy path (SUM=0 safe). Linux do_getsockopt rejects
    // optlen == 0 AND (as a signed compare) any huge value such as
    // (socklen_t)-1 with EINVAL (LTP getsockopt01's "invalid optlen").
    let optlen = match crate::arch::uaccess_safe::read_user::<u32>(optlen_ptr as usize) {
        Some(v) => v,
        None => return -(errno::EFAULT as i64),
    };
    // Cap 256 (not 128): libselinux's getpeercon(3) calls getsockopt with
    // INITCONTEXTLEN+1 = 256 for SO_PEERSEC — a smaller cap made every
    // peer-label query fail EINVAL before the option dispatch ran, which
    // turned init's param-service SELinux check into a hard "Forbid to set
    // parameter bootevent.*" (b151). 0 and (socklen_t)-1 still EINVAL.
    if optlen == 0 || (optlen as i32) < 0 || optlen > 256 {
        return -(errno::EINVAL as i64);
    }
    let optlen = optlen as usize;
    if !crate::arch::uaccess::access_ok(optval as usize, optlen) {
        return -(errno::EFAULT as i64);
    }

    // P0-1/P0-2: AF_UNIX / AF_NETLINK option reporting. Dispatched before
    // the AF_INET resolution (unix/netlink fds never resolve there).
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        const SO_RCVTIMEO_GET: i32 = 20;
        const SO_SNDTIMEO_GET: i32 = 21;
        const SOL_SOCKET_GET: i32 = 1;
        const SO_PEERCRED_GET: i32 = 17;
        const SO_PEERSEC_GET: i32 = 31;
        if level == SOL_SOCKET_GET && optname == SO_PEERCRED_GET {
            // struct ucred { pid_t pid; uid_t uid; gid_t gid; } = 12 bytes.
            // dbus EXTERNAL auth reads the connecting client's identity
            // here; ENOTCONN when there is no peer (Linux behavior).
            let cred = match usock.peer_cred() {
                Some(c) => c,
                None => return -(errno::ENOTCONN as i64),
            };
            let write_len = core::cmp::min(optlen, 12);
            let mut payload = [0u8; 12];
            payload[0..4].copy_from_slice(&cred.pid.to_le_bytes());
            payload[4..8].copy_from_slice(&cred.uid.to_le_bytes());
            payload[8..12].copy_from_slice(&cred.gid.to_le_bytes());
            // optval validated with access_ok(optlen) at entry;
            // clear/copy_out/write_user are the exception-table
            // (SUM=0 safe) paths.
            let _ = crate::arch::uaccess_safe::UserSlice::new(
                optval as usize,
                optlen.min(write_len),
            )
            .clear();
            let _ = crate::arch::uaccess_safe::copy_out(optval as usize, &payload[..write_len]);
            let _ = crate::arch::uaccess_safe::write_user(optlen_ptr as usize, write_len as u32);
            return 0;
        }
        if level == SOL_SOCKET_GET && optname == SO_PEERSEC_GET {
            // SO_PEERSEC: the peer's LSM security context (getpeercon(3)).
            // OpenHarmony's param service calls getpeercon() on the client
            // socket inside SetParamCheck (libparaperm_checker), and a
            // failure makes init forbid EVERY bootevent.* parameter set —
            // which wedges bootanimation in WaitRenderServiceInit() polling
            // bootevent.renderservice.ready forever (b151: 225k serial
            // lines, black screen, render_service asleep after publishing
            // SA 10). We have no policy engine, so synthesize a context
            // "u:r:<peer comm>:s0": nothing parses it semantically — OH's
            // selinux_check_access("parameter_service") hits the unknown
            // class path and our selinuxfs deny_unknown=0 makes that
            // ALLOW (same permissive answer the samgr SA gate relies on).
            // ENOTCONN when there is no peer (Linux stream behavior).
            let cred = match usock.peer_cred() {
                Some(c) => c,
                None => return -(errno::ENOTCONN as i64),
            };
            // Linux writes the context NUL-terminated and reports the
            // length INCLUDING the NUL (selinux_socket_getpeersec_stream);
            // a too-small buffer gets ERANGE with the needed size, and
            // libselinux reallocs and retries with that size.
            let mut ctx = [0u8; 32];
            let mut n = 0usize;
            for &b in b"u:r:" {
                ctx[n] = b;
                n += 1;
            }
            let mut have_name = false;
            if cred.pid > 0 {
                if let Some(task) = crate::process::find_task_by_pid(cred.pid as u32) {
                    for &b in task.comm() {
                        if b == 0 || n + 5 > ctx.len() {
                            break;
                        }
                        if b.is_ascii_alphanumeric() || b == b'_' {
                            ctx[n] = b;
                            n += 1;
                            have_name = true;
                        }
                    }
                }
            }
            if !have_name {
                for &b in b"init" {
                    ctx[n] = b;
                    n += 1;
                }
            }
            ctx[n] = b':';
            ctx[n + 1] = b's';
            ctx[n + 2] = b'0';
            n += 4; // ":s0" + NUL
            if optlen < n {
                // write_user is the exception-table (SUM=0 safe) copy
                // path; optlen_ptr was validated at entry.
                let _ = crate::arch::uaccess_safe::write_user(optlen_ptr as usize, n as u32);
                return -(errno::ERANGE as i64);
            }
            // optval validated with access_ok(optlen) at entry;
            // clear/copy_out/write_user are the exception-table
            // (SUM=0 safe) paths.
            let _ = crate::arch::uaccess_safe::UserSlice::new(
                optval as usize,
                optlen.min(n),
            )
            .clear();
            let _ = crate::arch::uaccess_safe::copy_out(optval as usize, &ctx[..n]);
            let _ = crate::arch::uaccess_safe::write_user(optlen_ptr as usize, n as u32);
            return 0;
        }
        if level == SOL_SOCKET_GET && (optname == SO_RCVTIMEO_GET || optname == SO_SNDTIMEO_GET) {
            let opts = usock.options.lock();
            let us = if optname == SO_RCVTIMEO_GET {
                opts.rcvtimeo_us
            } else {
                opts.sndtimeo_us
            };
            drop(opts);
            let sec = us / 1_000_000;
            let usec = us % 1_000_000;
            let write_len = core::cmp::min(optlen, 16);
            // optval validated with access_ok(optlen) at entry; the
            // typed family is the exception-table (SUM=0 safe) path.
            let _ = crate::arch::uaccess_safe::UserSlice::new(
                optval as usize,
                optlen.min(write_len),
            )
            .clear();
            if write_len >= 8 {
                let _ = crate::arch::uaccess_safe::copy_out(
                    optval as usize,
                    &sec.to_ne_bytes()[..8.min(write_len)],
                );
            }
            if write_len >= 16 {
                let _ = crate::arch::uaccess_safe::copy_out(
                    optval as usize + 8,
                    &usec.to_ne_bytes(),
                );
            }
            let _ = crate::arch::uaccess_safe::write_user(optlen_ptr as usize, write_len as u32);
            return 0;
        }
        return match crate::net::unix::unix_getsockopt(&usock, level, optname) {
            Ok(v) => {
                // optval/optlen_ptr validated with access_ok above.
                write_int(optval, optlen, optlen_ptr, v);
                0
            }
            Err(e) => e as i64,
        };
    }
    if let Some(_nlsock) = crate::net::netlink::netlink_socket_from_fd(fd) {
        const SOL_SOCKET_GET: i32 = 1;
        const SO_TYPE_GET: i32 = 3;
        const SO_ERROR_GET: i32 = 4;
        const SO_DOMAIN_GET: i32 = 39;
        const SO_PROTOCOL_GET: i32 = 38;
        let val = match (level, optname) {
            (SOL_SOCKET_GET, SO_TYPE_GET) => 3,        // SOCK_RAW
            (SOL_SOCKET_GET, SO_ERROR_GET) => 0,
            (SOL_SOCKET_GET, SO_DOMAIN_GET) => 16,     // AF_NETLINK
            (SOL_SOCKET_GET, SO_PROTOCOL_GET) => 0,    // NETLINK_ROUTE
            _ => return -(errno::ENOPROTOOPT as i64),
        };
        // optval/optlen_ptr validated with access_ok above.
        write_int(optval, optlen, optlen_ptr, val);
        return 0;
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET getsockopt — the small SO_*
    // subset tools probe.
    if let Some(rsock) = crate::net::raw::raw_socket_from_fd(fd) {
        const SOL_SOCKET_GET: i32 = 1;
        const SO_TYPE_GET: i32 = 3;
        const SO_ERROR_GET: i32 = 4;
        const SO_DOMAIN_GET: i32 = 39;
        const SO_PROTOCOL_GET: i32 = 38;
        const SO_RCVBUF_GET: i32 = 8;
        let val = match (level, optname) {
            (SOL_SOCKET_GET, SO_TYPE_GET) => {
                if rsock.kind == crate::net::raw::RawKind::Packet { 2 } else { 3 }
            }
            (SOL_SOCKET_GET, SO_ERROR_GET) => 0,
            (SOL_SOCKET_GET, SO_DOMAIN_GET) => {
                if rsock.kind == crate::net::raw::RawKind::Packet { 17 } else { 2 }
            }
            (SOL_SOCKET_GET, SO_PROTOCOL_GET) => {
                rsock.protocol.load(core::sync::atomic::Ordering::Relaxed)
            }
            (SOL_SOCKET_GET, SO_RCVBUF_GET) => 64 * 1500,
            _ => return -(errno::ENOPROTOOPT as i64),
        };
        // optval/optlen_ptr validated with access_ok above.
        write_int(optval, optlen, optlen_ptr, val);
        return 0;
    }

    // Validate fd is a socket
    let sock = crate::net::socket::get_socket_from_fd(fd);
    if sock.is_none() {
        return -(errno::ENOTSOCK as i64);
    }
    let sock = sock.unwrap();

    /// Write `val` (little-endian native i32) into optval, truncate to
    /// min(optlen, 4), update optlen.
    // optval/optlen_ptr validated with access_ok above; clear/copy_out/
    // write_user are the exception-table (SUM=0 safe) paths.
    fn write_int(optval: *mut u8, optlen: usize, optlen_ptr: *mut u32, val: i32) {
        let write_len = core::cmp::min(optlen, 4);
        let _ = crate::arch::uaccess_safe::UserSlice::new(
            optval as usize,
            optlen.min(write_len),
        )
        .clear();
        let _ = crate::arch::uaccess_safe::copy_out(
            optval as usize,
            &val.to_ne_bytes()[..write_len],
        );
        let _ = crate::arch::uaccess_safe::write_user(optlen_ptr as usize, write_len as u32);
    }

    // optval and optlen_ptr validated with access_ok; every write
    // below goes through the typed exception-table family and stays
    // within the validated lengths.
    match level {
            SOL_SOCKET => match optname {
                SO_TYPE => write_int(optval, optlen, optlen_ptr, match sock.sock_type {
                    crate::net::socket::SocketType::Tcp => 1,  // SOCK_STREAM
                    crate::net::socket::SocketType::Udp => 2,  // SOCK_DGRAM
                }),
                SO_ERROR => {
                    // W3: the REAL pending error — socket-level connect()
                    // failure first, then the protocol slot's error (RST /
                    // ICMP / retransmit exhaustion). Reading clears it
                    // (Linux semantics; non-blocking connect probes rely
                    // on exactly this contract).
                    let mut err = sock.options.lock().error;
                    if err == 0 {
                        match sock.sock_type {
                            crate::net::socket::SocketType::Tcp => {
                                let tcp_fd_v = sock.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
                    if tcp_fd_v >= 0 {
                        let tcp_fd = tcp_fd_v;
                                    err = crate::net::tcp::tcp_take_pending_error(tcp_fd);
                                }
                            }
                            crate::net::socket::SocketType::Udp => {
                                let udp_fd_v = sock.udp_fd.load(core::sync::atomic::Ordering::Acquire);
                    if udp_fd_v >= 0 {
                        let udp_fd = udp_fd_v;
                                    err = crate::net::udp::udp_take_pending_error(udp_fd);
                                }
                            }
                        }
                    } else {
                        sock.options.lock().error = 0;
                    }
                    write_int(optval, optlen, optlen_ptr, err);
                }
                SO_ACCEPTCONN => {
                    // W3: 1 when listening (Linux reports it here).
                    let listening =
                        *sock.state.lock() == crate::net::socket::SocketState::Listening;
                    write_int(optval, optlen, optlen_ptr, listening as i32);
                }
                SO_PROTOCOL => {
                    // W3: IPPROTO_TCP / IPPROTO_UDP.
                    let proto = match sock.sock_type {
                        crate::net::socket::SocketType::Tcp => 6,
                        crate::net::socket::SocketType::Udp => 17,
                    };
                    write_int(optval, optlen, optlen_ptr, proto);
                }
                SO_DOMAIN => {
                    // P1 IPv6: report the creation family (AF_INET=2 /
                    // AF_INET6=10).
                    write_int(optval, optlen, optlen_ptr, sock.family);
                }
                SO_REUSEADDR | SO_REUSEPORT => {
                    // W3: report the stored value (was always 0).
                    let opts = sock.options.lock();
                    let v = if optname == SO_REUSEADDR { opts.reuseaddr } else { opts.reuseport };
                    drop(opts);
                    write_int(optval, optlen, optlen_ptr, v as i32);
                }
                SO_KEEPALIVE | SO_BROADCAST => {
                    // P2: report the STORED value (used to be always 0,
                    // hiding a fake success).
                    let opts = sock.options.lock();
                    let v = if optname == SO_KEEPALIVE {
                        opts.keepalive
                    } else {
                        opts.broadcast
                    };
                    drop(opts);
                    write_int(optval, optlen, optlen_ptr, v as i32);
                }
                SO_SNDBUF | SO_RCVBUF => {
                    // W3: the actual stored value (setsockopt now records it).
                    let opts = sock.options.lock();
                    let v = if optname == SO_SNDBUF { opts.sndbuf } else { opts.rcvbuf };
                    drop(opts);
                    write_int(optval, optlen, optlen_ptr, v as i32);
                }
                SO_RCVLOWAT | SO_SNDLOWAT => {
                    write_int(optval, optlen, optlen_ptr, 1); // Default: 1 byte
                }
                SO_RCVTIMEO | SO_SNDTIMEO => {
                    // W3: struct timeval { tv_sec, tv_usec } — the stored
                    // value (0,0 = no timeout).
                    let opts = sock.options.lock();
                    let us = if optname == SO_RCVTIMEO { opts.rcvtimeo_us } else { opts.sndtimeo_us };
                    drop(opts);
                    let sec = (us / 1_000_000) as u64;
                    let usec = (us % 1_000_000) as u64;
                    let write_len = core::cmp::min(optlen, 16);
                    let _ = crate::arch::uaccess_safe::UserSlice::new(
                        optval as usize,
                        optlen.min(write_len),
                    )
                    .clear();
                    if write_len >= 8 {
                        let _ = crate::arch::uaccess_safe::copy_out(
                            optval as usize,
                            &sec.to_ne_bytes()[..8.min(write_len)],
                        );
                    }
                    if write_len >= 16 {
                        let _ = crate::arch::uaccess_safe::copy_out(
                            optval as usize + 8,
                            &usec.to_ne_bytes(),
                        );
                    }
                    let _ = crate::arch::uaccess_safe::write_user(
                        optlen_ptr as usize,
                        write_len as u32,
                    );
                }
                SO_LINGER => {
                    // struct linger { l_onoff: i32, l_linger: i32 } = 8 bytes
                    // (P2: the STORED value — was always linger-off).
                    let opts = sock.options.lock();
                    let onoff = opts.linger_on as i32;
                    let secs = opts.linger_secs as i32;
                    drop(opts);
                    let write_len = core::cmp::min(optlen, 8);
                    let _ = crate::arch::uaccess_safe::UserSlice::new(
                        optval as usize,
                        optlen.min(write_len),
                    )
                    .clear();
                    if write_len >= 4 {
                        let _ = crate::arch::uaccess_safe::copy_out(
                            optval as usize,
                            &onoff.to_ne_bytes(),
                        );
                    }
                    if write_len >= 8 {
                        let _ = crate::arch::uaccess_safe::copy_out(
                            optval as usize + 4,
                            &secs.to_ne_bytes(),
                        );
                    }
                    let _ = crate::arch::uaccess_safe::write_user(
                        optlen_ptr as usize,
                        write_len as u32,
                    );
                }
                SO_PEERCRED => {
                    // struct ucred { pid, uid, gid } = 12 bytes
                    let write_len = core::cmp::min(optlen, 12);
                    let _ = crate::arch::uaccess_safe::UserSlice::new(
                        optval as usize,
                        optlen.min(write_len),
                    )
                    .clear();
                    let _ = crate::arch::uaccess_safe::write_user(
                        optlen_ptr as usize,
                        write_len as u32,
                    );
                }
                _ => {
                    return -(errno::ENOPROTOOPT as i64);
                }
            },
            IPPROTO_TCP => match optname {
                TCP_NODELAY => {
                    write_int(optval, optlen, optlen_ptr, 1); // Nodelay enabled by default
                }
                TCP_CORK | TCP_INFO => {
                    let write_len = core::cmp::min(optlen, 4);
                    let _ = crate::arch::uaccess_safe::UserSlice::new(
                        optval as usize,
                        optlen.min(write_len),
                    )
                    .clear();
                    let _ = crate::arch::uaccess_safe::write_user(
                        optlen_ptr as usize,
                        write_len as u32,
                    );
                }
                TCP_KEEPIDLE | TCP_KEEPINTVL | TCP_KEEPCNT => {
                    // P2: the stored tunables (Linux defaults 7200/75/9).
                    let opts = sock.options.lock();
                    let v = match optname {
                        TCP_KEEPIDLE => opts.keepidle_s,
                        TCP_KEEPINTVL => opts.keepintvl_s,
                        _ => opts.keepcnt,
                    };
                    drop(opts);
                    write_int(optval, optlen, optlen_ptr, v as i32);
                }
                _ => {
                    return -(errno::ENOPROTOOPT as i64);
                }
            },
            IPPROTO_IP => match optname {
                IP_TOS => {
                    write_int(optval, optlen, optlen_ptr, 0);
                }
                IP_TTL => {
                    // P2: the per-socket TTL (0-stored = system default 64).
                    let v = {
                        let opts = sock.options.lock();
                        if opts.ttl == 0 {
                            crate::config::IP_DEFAULT_TTL as i32
                        } else {
                            opts.ttl as i32
                        }
                    };
                    write_int(optval, optlen, optlen_ptr, v);
                }
                IP_PKTINFO | IP_RECVTTL => {
                    let opts = sock.options.lock();
                    let v = if optname == IP_PKTINFO {
                        opts.ip_pktinfo
                    } else {
                        opts.ip_recvttl
                    };
                    drop(opts);
                    write_int(optval, optlen, optlen_ptr, v as i32);
                }
                _ => {
                    return -(errno::ENOPROTOOPT as i64);
                }
            },
            // Linux sock_common_getsockopt/do_ip_getsockopt: an unknown
            // PROTOCOL LEVEL is EOPNOTSUPP; an unknown optname inside a
            // known level is ENOPROTOOPT (LTP getsockopt01: invalid level
            // 263 -> EOPNOTSUPP, IP/TCP bad optnames -> ENOPROTOOPT).
        _ => {
            return -(errno::EOPNOTSUPP as i64);
        }
    }
    0
}

/// sys_shutdown - Shutdown part of full-duplex connection
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: how - SHUT_RD (0), SHUT_WR (1), SHUT_RDWR (2)
pub fn sys_shutdown(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let how = args[1] as i32;

    if how < 0 || how > 2 {
        return -(errno::EINVAL as i64);
    }

    // P0-1: AF_UNIX — mark the peer's EOF / our shut-write state.
    if let Some(usock) = crate::net::unix::unix_socket_from_fd(fd) {
        return match crate::net::unix::unix_shutdown(&usock, how) {
            Ok(()) => 0,
            Err(e) => e as i64,
        };
    }

    if let Some(socket) = crate::net::socket::get_socket_from_fd(fd) {
        // review F10: reference inet_shutdown returns ENOTCONN for a TCP
        // socket that was never connected (any how), and for SHUT_WR /
        // SHUT_RDWR on a listener — before this the call reported 0 and
        // the listener's protocol slot got killed.
        if let Err(e) = crate::net::socket::socket_shutdown_check(&socket, how) {
            return e as i64;
        }
        if how == 0 || how == 2 {
            // SHUT_RD (alone or in SHUT_RDWR): mark the read side shut
            // (Linux sk_shutdown |= RCV_SHUTDOWN) — poll/epoll asking for
            // POLLRDHUP/EPOLLRDHUP then see the hangup (LTP epoll_wait05).
            socket
                .shut_rd
                .store(true, core::sync::atomic::Ordering::Release);
            // Wake poll/epoll waiters: the RDHUP edge just appeared.
            socket.wait_queue.wake_up_all();
        }
        if how == 1 || how == 2 {
            // SHUT_WR or SHUT_RDWR: send FIN for TCP (review NET-M12 — the
            // old code only flipped a state bit and never emitted a FIN).
            // R32-B6: the close mutates connection state (and pushes the
            // FIN onto the retransmit queue) — it MUST hold TCP_TABLE_LOCK
            // like every other protocol-table writer (tcp_rcv, timer tick,
            // Socket::close); the old unlocked path raced both. Leaf-scoped,
            // no RX re-entry: close() only queues to loopback/virtio xmit.
            //
            // R35 (chain-2 fix): the FIN is recorded into a deferred
            // TcpTxBatch reserved outside the lock and emitted after it
            // drops — send_fin used to run the virtio completion spin
            // under TCP_TABLE_LOCK.
            let tcp_fd_v = socket.tcp_fd.load(core::sync::atomic::Ordering::Acquire);
            if tcp_fd_v >= 0 {
                let tcp_fd = tcp_fd_v;
                let mut tx = crate::net::tcp::TcpTxBatch::new();
                tx.set_ttl(socket.options.lock().ttl as u8); // P2 IP_TTL
                let _ = tx.reserve(1, 0);
                {
                    let _g = crate::net::tcp::TCP_TABLE_LOCK.lock_irqsave();
                    if let Some(tcp_sock) = crate::net::tcp::tcp_socket_get(tcp_fd) {
                        tcp_sock.close(&mut tx);
                    }
                }
                tx.emit_all();
            }
            *socket.state.lock() = crate::net::socket::SocketState::Closing;
        }
        // SHUT_RD alone must NOT block the send side (review NEW): setting
        // Closing for how==0 broke Socket::send with EPIPE.
        return 0;
    }

    -(errno::ENOTSOCK as i64)
}

/// sys_sendmsg - Send message through socket
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: msg - pointer to msghdr
/// - args[2]: flags - flags
///
/// W3: msg_name is honored (the old code read and DISCARDED it — a UDP
/// sendmsg could never address its datagram); MSG_DONTWAIT /
/// O_NONBLOCK / SO_SNDTIMEO participate in the send.
pub fn sys_sendmsg(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let msg_ptr = args[1] as *const u8;
    let flags = args[2] as i32;

    // A nonexistent fd is EBADF BEFORE the socket classification
    // (reference sockfd_lookup) — musl's sendmmsg()/recvmmsg() emulate
    // over sendmsg/recvmsg on 64-bit, so the order is directly visible
    // to libc callers (fd=-1 must read EBADF, not ENOTSOCK).
    if crate::fs::file::get_file_fd_safe(fd as usize).is_none() {
        return -(errno::EBADF as i64);
    }

    if msg_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(msg_ptr as usize, 64) {
        return -(errno::EFAULT as i64);
    }

    // Read msg_name (sa_family) and msg_iov (iovec) from msghdr
    // struct msghdr { msg_name, msg_namelen, msg_iov, msg_iovlen, msg_control, msg_controllen, msg_flags }
    // msg_ptr validated with access_ok(64); read_user/get_user_usize are
    // the exception-table copy path (SUM=0 safe). Unreadable fields read as 0.
    let msg_name_ptr = crate::arch::uaccess_safe::read_user::<*const u8>(msg_ptr as usize)
        .unwrap_or(core::ptr::null());
    let msg_namelen =
        crate::arch::uaccess_safe::read_user::<u32>(msg_ptr as usize + 8).unwrap_or(0);
    let msg_iov_ptr = get_user_usize(msg_ptr as usize + 16);
    let msg_iovlen = get_user_usize(msg_ptr as usize + 24);

    // Collect data from iovec
    // struct iovec { iov_base, iov_len }
    let mut total_len = 0usize;
    let mut buf = alloc::vec::Vec::new();
    // R20-2 (LOW-11): reject oversized iovec arrays instead of silently
    // clamping — the clamp dropped trailing iovecs, silently truncating
    // the message. Linux returns EMSGSIZE for msg_iovlen > UIO_MAXIOV.
    if msg_iovlen > 1024 {
        return -(errno::EMSGSIZE as i64);
    }
    // R20-3: the iovec array itself was dereferenced raw — a kernel or
    // unmapped-range msg_iov pointer faulted the kernel (no exception
    // table). Range-check it like every other user pointer.
    if !crate::arch::uaccess::access_ok(msg_iov_ptr as usize, msg_iovlen * 16) {
        return -(errno::EFAULT as i64);
    }
    for i in 0..msg_iovlen {
        // iovec base/len read from user memory at validated offset;
        // iov_base validated with access_ok before slice creation.
        let iov_base = get_user_usize(msg_iov_ptr.wrapping_add(i * 16));
        let iov_len = get_user_usize(msg_iov_ptr.wrapping_add(i * 16 + 8));
        if iov_len > 0 {
            if !crate::arch::uaccess::access_ok(iov_base, iov_len) {
                return -(errno::EFAULT as i64);
            }
            // R7-D4: cap the aggregate iovec length at RW_CHUNK — the
            // kernel heap is 32MB and `access_ok` only bounds each buffer
            // by USER_END (256GB); a single iov_len near 2^32 panicked the
            // kernel in vec allocation (SYSA-C1 class, read/write were
            // already chunked).
            // R32-B2: the check must run INSIDE the loop against the
            // running total. The old per-iov-only check (plus a post-loop
            // aggregate check) let the loop first gather up to
            // msg_iovlen × 256KB into `buf` before rejecting — the very
            // over-allocation R7-D4 was meant to stop. This subsumes the
            // single-iov case (total_len starts at 0) and returns the
            // Linux error (EMSGSIZE, not EFAULT) for an oversized message.
            const MSG_IOV_MAX_TOTAL: usize = crate::syscall::io::RW_CHUNK.saturating_mul(4);
            if total_len.saturating_add(iov_len) > MSG_IOV_MAX_TOTAL {
                return -(errno::EMSGSIZE as i64);
            }

            // iov_base validated with access_ok; copy_in is the
            // exception-table copy path (SUM=0 safe).
            let start = buf.len();
            buf.resize(start + iov_len, 0);
            let uncopied = crate::arch::uaccess_safe::copy_in(
                &mut buf[start..start + iov_len],
                iov_base,
            );
            if uncopied > 0 {
                return -(errno::EFAULT as i64);
            }
            total_len += iov_len;
        }
    }

    // Leg-52 lever A: resolve the descriptor ONCE for the family ladder
    // (see sys_sendto's note). sendmsg deliberately keeps NO separate
    // EBADF head: an unopened fd falls through every family probe to the
    // generic ENOTSOCK below, exactly the errno shape the old per-family
    // lookups produced.
    // SAFETY: fdtable read only; the Arc is dropped at function exit.
    let file_opt = crate::fs::get_file_fd(fd as usize);

    // P0-1: AF_UNIX sendmsg — full path with SCM_RIGHTS support. Runs
    // BEFORE the total_len==0 early return: a zero-length payload with
    // ancillary data (SCM_RIGHTS/SCM_CREDENTIALS) is a legal message and
    // must be delivered, not silently dropped.
    if let Some((usock, file_nonblock)) = file_opt.as_ref().and_then(crate::net::unix::unix_file_of_file) {
        // Parse SCM_RIGHTS / SCM_CREDENTIALS cmsg(s) from msg_control
        // (msghdr offsets 32/40).
        let (scm_files, want_cred) = match parse_unix_cmsgs(msg_ptr) {
            Ok(f) => f,
            Err(e) => {
                return e;
            }
        };
        // P2 SCM_CREDENTIALS: the kernel fills the sender's own
        // {pid,uid,gid} (Linux semantics — user-supplied values would be
        // a spoofing vector).
        let cred = if want_cred {
            crate::process::current_task().map(|t| {
                let c = t.cred();
                crate::net::unix::UnixCred {
                    pid: t.tgid() as i32,
                    uid: c.uid,
                    gid: c.gid,
                }
            })
        } else {
            None
        };
        // Destination: a sockaddr_un msg_name for DGRAM.
        let udest = if !msg_name_ptr.is_null() && msg_namelen >= 3 {
            const SOCKADDR_UN_LEN: usize = crate::net::unix::SOCKADDR_UN_LEN;
            let want = (msg_namelen as usize).min(SOCKADDR_UN_LEN);
            if !crate::arch::uaccess::access_ok(msg_name_ptr as usize, want) {
                return -(errno::EFAULT as i64);
            }
            let mut ubuf = [0u8; SOCKADDR_UN_LEN];
            // msg_name_ptr/want validated with access_ok; copy_in is
            // the exception-table copy path.
            if crate::arch::uaccess_safe::copy_in(&mut ubuf[..want], msg_name_ptr as usize) != 0 {
                return -(errno::EFAULT as i64);
            }
            crate::net::unix::parse_sockaddr_un(&ubuf[..want])
        } else {
            None
        };
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = usock.sndtimeo_deadline();
        return match crate::net::unix::unix_send(
            &usock,
            buf,
            scm_files,
            cred,
            udest.as_ref(),
            nonblock,
            deadline,
        ) {
            Ok(n) => n as i64,
            Err(e) => {
                e as i64
            }
        };
    }

    // P0-2: AF_NETLINK — either a rtnetlink request (no group
    // destination) or a MONITOR MULTICAST (systemd's
    // device_monitor_send_device addresses sockaddr_nl{nl_pid=0,
    // nl_groups=MONITOR_GROUP_UDEV}; the payload is a libudev header +
    // property blob with NO nlmsghdr — gdmr22's EINVAL). Route on the
    // destination's nl_groups.
    if let Some((nlsock, _)) = file_opt.as_ref().and_then(crate::net::netlink::netlink_file_of_file) {
        let (dest_pid, dest_groups) = parse_netlink_dest(msg_name_ptr, msg_namelen);
        if dest_groups != 0 {
            let _ = crate::net::netlink::netlink_multicast_send(&nlsock, &buf, dest_groups);
            return buf.len() as i64;
        }
        if dest_pid != 0 {
            // review F11: user-to-user unicast to the port id.
            return match crate::net::netlink::netlink_send_unicast(&nlsock, &buf, dest_pid) {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            };
        }
        return match crate::net::netlink::netlink_send(&nlsock, &buf) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET — complete ICMP/IP packet in the
    // iovs; msg_name is the destination (sockaddr_in / sockaddr_ll).
    if let Some((rsock, _)) = file_opt.as_ref().and_then(crate::net::raw::raw_file_of_file) {
        let dest = if !msg_name_ptr.is_null() && msg_namelen >= 16 {
            match parse_raw_send_dest(&rsock, msg_name_ptr) {
                Ok(d) => Some(d),
                Err(e) => return e,
            }
        } else {
            None
        };
        return match crate::net::raw::raw_send(&rsock, &buf, dest) {
            Ok(n) => n as i64,
            Err(e) => e as i64,
        };
    }

    // review F8: NO zero-length early return — the reference sendmsg with
    // an empty iovec set TRANSMITS (a header-only UDP datagram crosses the
    // wire, udp_send_locked's U1 contract) and returns 0. The old gate
    // reported success without sending, so a leading empty message in a
    // sendmmsg batch was swallowed (musl's sendmmsg fallback loops over
    // sendmsg — msg 0 reported 0 and never reached the wire).
    //
    // W3: parse the destination from msg_name (same path as sendto's
    // addr_ptr) — UDP sendmsg used to pass NULL and could never send a
    // datagram; TCP ignores it.
    // P1 IPv6: family-aware parse (v4-mapped normalizes to V4).
    let dest_addr = if !msg_name_ptr.is_null() && msg_namelen >= 16 {
        if !crate::arch::uaccess::access_ok(msg_name_ptr as usize, 16) {
            return -(errno::EFAULT as i64);
        }
        match parse_sockaddr_inet(msg_name_ptr) {
            Ok(ParsedSockAddr::V4 { addr, port }) => {
                Some((crate::net::ipv6::IpAddr::V4(addr), port))
            }
            Ok(ParsedSockAddr::V6 { addr, port }) => {
                Some((crate::net::ipv6::IpAddr::V6(addr), port))
            }
            Err(_) => return -(errno::EAFNOSUPPORT as i64),
        }
    } else {
        None
    };

    // Get socket and send (W3: through the blocking send engine).
    // Leg-52 lever A: resolve through the already-held File instead of a
    // fresh fdtable lookup.
    match file_opt.as_ref().and_then(socket_file_ref) {
        Some((socket, file_nonblock)) => {
            // W3: a UDP datagram above 65507 bytes cannot be represented
            // in the 16-bit length field — EMSGSIZE up front (not a late
            // EIO from the packet builder).
            if socket.sock_type == crate::net::socket::SocketType::Udp
                && total_len > crate::net::udp::UDP_MAX_DATAGRAM
            {
                return -(errno::EMSGSIZE as i64);
            }
            let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
            let deadline = socket.sndtimeo_deadline();
            match crate::net::socket::socket_send_ctl(
                &socket,
                &buf,
                dest_addr,
                nonblock,
                deadline,
                flags & MSG_MORE != 0,
            ) {
                Ok(n) => n as i64,
                Err(e) => e as i64,
            }
        }
        None => -(errno::ENOTSOCK as i64),
    }
}

/// W3: MSG_DONTWAIT (recvfrom/sendto/recvmsg/sendmsg).
const MSG_DONTWAIT: i32 = 0x40;
/// MSG_MORE (send02): hold the payload on the socket (cork) instead of
/// delivering it; the next flagless send flushes the concatenation.
const MSG_MORE: i32 = 0x8000;
/// W3: MSG_TRUNC (reported in recvmsg's msg_flags).
const MSG_TRUNC: i32 = 0x20;
/// MSG_PEEK: receive without consuming (AF_UNIX — hilogd's datagram
/// length probe reads the first 2 bytes of every HilogMsg this way; a
/// consuming "peek" destroyed the record and hilog query stayed empty).
const MSG_PEEK: i32 = 0x02;
/// Ancillary data was dropped (control buffer too small) — reported in
/// recvmsg's msg_flags like Linux.
const MSG_CTRUNC: i32 = 0x08;

/// sys_recvmsg - Receive message from socket
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: msg - pointer to msghdr
/// - args[2]: flags - flags
///
/// W3: the source address is written back to msg_name/msg_namelen (the
/// old code discarded it — recvfrom-style callers on UDP never saw the
/// peer), msg_flags reports MSG_TRUNC on truncated datagrams, and the
/// receive honors blocking / O_NONBLOCK / MSG_DONTWAIT / SO_RCVTIMEO.
pub fn sys_recvmsg(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    // Same EBADF-before-ENOTSOCK order as sendmsg (musl recvmmsg
    // emulates over recvmsg on 64-bit).
    if crate::fs::file::get_file_fd_safe(fd as usize).is_none() {
        return -(errno::EBADF as i64);
    }

    let msg_ptr = args[1] as *mut u8;
    let flags = args[2] as i32;

    if msg_ptr.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(msg_ptr as usize, 64) {
        return -(errno::EFAULT as i64);
    }

    // Entry fd classification (recvmsg(2)): a descriptor that is not
    // open is EBADF (LTP recvmsg01 "bad file descriptor" uses fd 400);
    // an open descriptor that is not a socket stays ENOTSOCK via the
    // get_socket_from_fd gate further down.
    // Leg-52 lever A: resolve the descriptor ONCE and pass &file through
    // the family ladder (see sys_sendto's note).
    // SAFETY: fdtable read only; the Arc is dropped at function exit.
    let file = match crate::fs::get_file_fd(fd as usize) {
        Some(f) => f,
        None => return -(errno::EBADF as i64),
    };

    // Linux ABI: on return, msg_controllen holds the number of control
    // bytes ACTUALLY written — 0 when the message carries no cmsgs. Every
    // success path below that does not deliver a cmsg chain must zero the
    // field: leaving the caller's input value (the buffer capacity) in
    // place makes the caller walk its own uninitialized buffer as a cmsg
    // chain. On Xorg 1.21 the on-stack control buffer contained
    // 0xffff..ffff as the "cmsg_len" of the first garbage header;
    // CMSG_NXTHDR then computes next = cmsg + ((SIZE_MAX+7)&~7) = cmsg,
    // the walk never advances and the dispatch thread spins forever
    // (Xorg+0x17f8b4, 100% CPU, unbounded AppendPendingFd mallocs).
    // write_user is the exception-table (SUM=0 safe) copy path;
    // msg_ptr was access_ok(64)-validated at entry (offset 40 inside).
    let zero_controllen =
        || {
            let _ =
                crate::arch::uaccess_safe::write_user::<usize>(msg_ptr as usize + 40, 0);
        };

    // Read iovec from msghdr
    // msg_ptr validated with access_ok(64); read_user/get_user_usize
    // are the exception-table copy path (SUM=0 safe). Unreadable
    // fields read as 0.
    let msg_name_ptr = crate::arch::uaccess_safe::read_user::<*mut u8>(msg_ptr as usize)
        .unwrap_or(core::ptr::null_mut());
    // msg_namelen is a socklen_t VALUE field at msghdr offset 8 — the
    // length word this syscall must update lives in the caller's msghdr
    // ITSELF. The old code read offset 8 AS A POINTER (the namelen+pad
    // bytes reinterpreted): the "pointer" was usually garbage, so the
    // access_ok(msg_namelen_ptr, 4) gate silently skipped the whole
    // source-address write-back (raw/netlink recvmsg never saw a
    // msg_name), and when the garbage happened to land in the user range
    // the length store went to a random user address. msg_namelen was
    // never updated in either case — the reference kernel always sets it
    // to the actual address length.
    // msg_ptr was access_ok(64)-validated at entry; offsets 8/16/24 are
    // inside that range.
    let msg_namelen_ptr: *mut u32 = (msg_ptr as usize + 8) as *mut u32;
    let msg_iov_ptr = get_user_usize(msg_ptr as usize + 16);
    let msg_iovlen = get_user_usize(msg_ptr as usize + 24);

    // Calculate total buffer size
    let mut total_buf_len = 0usize;
    // R20-2 (LOW-11): EMSGSIZE instead of silently dropping trailing
    // iovecs (Linux UIO_MAXIOV limit).
    if msg_iovlen > 1024 {
        return -(errno::EMSGSIZE as i64);
    }
    // A NULL iov ARRAY with a nonzero count is EFAULT — the kernel
    // faults reading the iovec itself (LTP recvmsg01 "invalid iovec
    // buffer" passes msg_iov = NULL with iovcnt 1).
    if msg_iovlen > 0 && msg_iov_ptr == 0 {
        return -(errno::EFAULT as i64);
    }
    // R20-3: range-check the iovec array before raw deref (see sys_sendmsg).
    if !crate::arch::uaccess::access_ok(msg_iov_ptr as usize, msg_iovlen * 16) {
        return -(errno::EFAULT as i64);
    }
    // TOCTOU fix (sec-r1, L2): the iovec array is fetched ONCE and the
    // scatter loops below consume this kernel snapshot. The old shape
    // re-read each entry after the receive, so a racing thread of the
    // same process could swap iov_base/iov_len between validation and
    // use — the scatter wrote to addresses that were never validated
    // (the classic double-fetch). Validation and use now see the same
    // bytes.
    let mut iovs: alloc::vec::Vec<(usize, usize)> =
        alloc::vec::Vec::with_capacity(msg_iovlen);
    // unixrd probe: the iovec snapshot loop is shared by every family;
    // the storm boot is unix-dominated so sum/AF_UNIX-count reads as an
    // upper bound on the per-op phase cost.
    let ur_t_iov = crate::debug::unixrd::now();
    for i in 0..msg_iovlen {
        // iovec fields read from user memory at validated offset.
        let iov_base = get_user_usize(msg_iov_ptr.wrapping_add(i * 16));
        let iov_len = get_user_usize(msg_iov_ptr.wrapping_add(i * 16 + 8));
        if iov_len > 0 && !crate::arch::uaccess::access_ok(iov_base, iov_len) {
            return -(errno::EFAULT as i64);
        }
        total_buf_len += iov_len;
        iovs.push((iov_base, iov_len));
    }
    crate::debug::unixrd::add(&crate::debug::unixrd::RM_IOV_NS, ur_t_iov);
    // (launcher-errno lane) The aggregate iovec length is NOT an error
    // on Linux — recvmsg with a huge receive buffer is a normal shape.
    // OH's sysevent_source recvmsg()s with a large iovec every poll;
    // the old R7-D4 EMSGSIZE guard here turned EVERY receive into an
    // error (the datagram never drained) — a retry-forever spin of
    // 491,158 calls in one 60 s window (~8K/s, the whole boot). The
    // heap discipline moves to the STAGING size: the unix DIRECT path
    // stages nothing; the staged paths (the peek bounce and the other
    // families' bounce below) cap the allocation at STAGED_MAX —
    // datagrams are already bounded by the send-side gather limit, so
    // a capped stage can only truncate what a too-small buffer would
    // truncate on Linux.
    const STAGED_MAX: usize = crate::syscall::io::RW_CHUNK.saturating_mul(4);
    let staged_len = total_buf_len.min(STAGED_MAX);

    // A zero-length iovec is NOT a short circuit: the reference's
    // recvmsg has no total-length special case — the address family
    // decides. The datagram families answer the standard size probe
    // (an empty iovec with MSG_PEEK|MSG_TRUNC) with the next datagram's
    // length (af_netlink.c netlink_recvmsg / af_unix.c
    // __unix_dgram_recvmsg: copied = skb->len under MSG_TRUNC, the
    // datagram left queued by the peek). The old `return 0` here made
    // every such probe read "0-byte message": sd-netlink sizes each
    // pending reply this way before allocating its buffer
    // (netlink-socket.c socket_recv_message, peek), read 0, found the
    // socket still readable, and pid 1 spun poll -> recvmsg inside
    // loopback_setup for the rest of the boot (2026-12-02, x86
    // Ubuntu). A non-socket fd now reaches the ENOTSOCK gate below, as
    // in the reference.
    // P0-1: AF_UNIX recvmsg — one receive with SCM_RIGHTS delivery and a
    // sockaddr_un source address. Dispatched BEFORE the kernel bounce
    // buffer allocation: the reference never stages a recvmsg through a
    // kernel buffer (skb_copy_datagram_msg copies skb -> user iovecs
    // directly), so the non-peek receive takes the DIRECT path
    // (unix_recvmsg_user_ctl — one copy per byte, zero staging). MSG_PEEK
    // keeps the staged path (a small copy; the probe shows the peek wall
    // is sleep-to-arrival, not copy-dominated).
    if let Some((usock, file_nonblock)) = crate::net::unix::unix_file_of_file(&file) {
        // unixrd probe: outer bracket + call-outcome counts (the hilogd
        // storm's per-op wall decomposition lives here).
        let ur_t0 = crate::debug::unixrd::now();
        crate::debug::unixrd::bump(&crate::debug::unixrd::RM_N);
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = usock.rcvtimeo_deadline();
        let peek = (flags & MSG_PEEK) != 0;
        if peek {
            crate::debug::unixrd::bump(&crate::debug::unixrd::RM_PEEK_N);
        }
        let ur_t_recv = crate::debug::unixrd::now();
        let r = if peek {
            // MSG_PEEK: staged receive (bounce + scatter — see below).
            let mut buf = alloc::vec![0u8; staged_len];
            crate::debug::unixrd::addb(&crate::debug::unixrd::RM_ALLOC_B, staged_len as u64);
            let rr = crate::net::unix::unix_recv_ctl(&usock, &mut buf, nonblock, deadline, peek);
            match rr {
                Ok(rr) => {
                    // Scatter the peeked data to the iovecs.
                    let ur_t_cout = crate::debug::unixrd::now();
                    let mut offset = 0usize;
                    for &(iov_base, iov_len) in &iovs {
                        if offset >= rr.len {
                            break;
                        }
                        let copy_len = core::cmp::min(iov_len, rr.len - offset);
                        if copy_len > 0 {
                            // iov_base validated with access_ok at snapshot
                            // time; copy_out is the exception-table path.
                            let uncopied = crate::arch::uaccess_safe::copy_out(
                                iov_base,
                                &buf[offset..offset + copy_len],
                            );
                            if uncopied > 0 {
                                crate::debug::unixrd::add(&crate::debug::unixrd::RM_COUT_NS, ur_t_cout);
                                crate::debug::unixrd::add(&crate::debug::unixrd::RM_OUTER_NS, ur_t0);
                                return if offset > 0 {
                                    offset as i64
                                } else {
                                    -(errno::EFAULT as i64)
                                };
                            }
                            offset += copy_len;
                        }
                    }
                    crate::debug::unixrd::add(&crate::debug::unixrd::RM_COUT_NS, ur_t_cout);
                    Ok(rr)
                }
                Err(e) => Err(e),
            }
        } else {
            // DIRECT receive: the record payload copies straight from the
            // queue segments into the caller's iovecs (inside the receive
            // phase — the reference's recv_actor shape). No bounce buffer,
            // no second copy.
            crate::net::unix::unix_recvmsg_user_ctl(&usock, &iovs, nonblock, deadline)
        };
        let r = match r {
            Ok(rr) => rr,
            Err(e) => {
                crate::debug::unixrd::add(&crate::debug::unixrd::RM_RECV_NS, ur_t_recv);
                if e == -11 {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::RM_EA_N);
                } else {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::RM_ERR_N);
                }
                crate::debug::unixrd::add(&crate::debug::unixrd::RM_OUTER_NS, ur_t0);
                return e as i64;
            }
        };
        crate::debug::unixrd::add(&crate::debug::unixrd::RM_RECV_NS, ur_t_recv);
        crate::debug::unixrd::bump(&crate::debug::unixrd::RM_OK_N);
        // SCM_RIGHTS / SCM_CREDENTIALS: install the attached files and
        // write the cmsg chain. Credentials are emitted only when the
        // RECEIVING socket has SO_PASSCRED — the reference gates the whole
        // cred emission on the receiver's flag (the sender-side snapshot is
        // unconditional; see the enqueue site in net::unix). hilogd's
        // stats-query path requires it.
        let ur_t_cmsg = crate::debug::unixrd::now();
        let emit_cred = if usock.options.lock().passcred {
            r.cred
        } else {
            None
        };
        let mut cmsg_bytes = 0usize;
        if !r.files.is_empty() || emit_cred.is_some() {
            if emit_cred.is_some() {
                crate::debug::unixrd::bump(&crate::debug::unixrd::RM_CRED_N);
            }
            // msg_ptr was access_ok(64)-validated at fn entry.
            match deliver_unix_cmsgs(msg_ptr, &r.files, emit_cred) {
                Ok(n) => cmsg_bytes = n,
                Err(e) => {
                    crate::debug::unixrd::add(&crate::debug::unixrd::RM_CMSG_NS, ur_t_cmsg);
                    crate::debug::unixrd::add(&crate::debug::unixrd::RM_OUTER_NS, ur_t0);
                    return e;
                }
            }
        } else {
            // No cmsgs: still a successful receive — msg_controllen must
            // report 0 written bytes (see zero_controllen above).
            zero_controllen();
        }
        crate::debug::unixrd::add(&crate::debug::unixrd::RM_CMSG_NS, ur_t_cmsg);
        // Source address.
        let ur_t_addr = crate::debug::unixrd::now();
        if let Some(src) = r.src {
            if !msg_name_ptr.is_null() && !msg_namelen_ptr.is_null() {
                if crate::arch::uaccess::access_ok(
                    msg_name_ptr as usize,
                    crate::net::unix::SOCKADDR_UN_LEN,
                ) && crate::arch::uaccess::access_ok(msg_namelen_ptr as usize, 4)
                {
                    // pointers validated with access_ok.
                    crate::net::unix::put_sockaddr_un(
                        msg_name_ptr,
                        msg_namelen_ptr,
                        Some(src.as_ref()),
                    );
                }
            }
        }
        crate::debug::unixrd::add(&crate::debug::unixrd::RM_ADDR_NS, ur_t_addr);
        // msg_flags (offset 48): MSG_TRUNC for truncated datagrams,
        // MSG_CTRUNC when the control buffer could not hold the cmsg
        // chain (the fds were dropped — caller only reaches here with
        // content to deliver, so 0 bytes = truncated).
        let mut out_flags: u32 = 0;
        if r.truncated {
            out_flags |= MSG_TRUNC as u32;
        }
        if (!r.files.is_empty() || emit_cred.is_some()) && cmsg_bytes == 0 {
            out_flags |= MSG_CTRUNC as u32;
        }
        // msg_ptr validated with access_ok(64) at entry; write_user is
        // the exception-table copy path.
        let _ = crate::arch::uaccess_safe::write_user::<u32>(msg_ptr as usize + 48, out_flags);
        crate::debug::unixrd::add(&crate::debug::unixrd::RM_OUTER_NS, ur_t0);
        // Reference return-value rule (af_unix.c __unix_dgram_recvmsg:
        // err = (flags & MSG_TRUNC) ? skb->len - skip : size): a caller
        // that passed MSG_TRUNC learns the FULL datagram size, not the
        // delivered prefix — the standard how-big-was-it probe pattern.
        // Streams keep the copied count (their skb is consumed whole).
        let ret_len = if (flags & MSG_TRUNC) != 0
            && matches!(
                usock.kind,
                crate::net::unix::UnixKind::Dgram | crate::net::unix::UnixKind::Seqpacket
            )
        {
            r.orig_len
        } else {
            r.len
        };
        return ret_len as i64;
    }

    // Allocate receive buffer
    // unixrd probe: the kernel bounce buffer is a per-call heap
    // allocation the reference never pays (skb_copy_datagram_* copies
    // skb->user directly) — bracket it + count the byte request. Only the
    // non-unix families reach here now (the unix non-peek receive copies
    // direct-to-user; the unix peek allocates its own bounce above).
    let ur_t_alloc = crate::debug::unixrd::now();
    let mut buf = alloc::vec![0u8; staged_len];
    crate::debug::unixrd::add(&crate::debug::unixrd::RM_ALLOC_NS, ur_t_alloc);
    crate::debug::unixrd::addb(&crate::debug::unixrd::RM_ALLOC_B, staged_len as u64);

    // P0-2: AF_NETLINK recvmsg — exactly one message per call, with the
    // origin it was queued with (netlink_recvmsg: NETLINK_CB(skb)).
    // MSG_PEEK leaves the datagram queued; MSG_TRUNC reports the FULL
    // datagram size (sd-device-monitor's next_datagram_size_fd probe —
    // see netlink_recv_ext).
    if let Some((nlsock, file_nonblock)) = crate::net::netlink::netlink_file_of_file(&file) {
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = nlsock.rcvtimeo_deadline();
        let peek = (flags & MSG_PEEK) != 0;
        let report_full = (flags & MSG_TRUNC) != 0;
        let (copied, full_len, n, origin) = match crate::net::netlink::netlink_recv_ext(
            &nlsock,
            &mut buf,
            nonblock,
            deadline,
            peek,
            report_full,
        ) {
            Ok(r) => r,
            Err(e) => return e as i64,
        };
        // msg_flags (offset 48): the reference's netlink_recvmsg sets
        // MSG_TRUNC whenever the datagram was longer than the buffer
        // (af_netlink.c: `if (len < copied) { msg->msg_flags |=
        // MSG_TRUNC; copied = len; }`). The size probe reads its answer
        // only when this flag comes back set.
        let mut out_flags: u32 = 0;
        if copied < full_len {
            out_flags |= MSG_TRUNC as u32;
        }
        // msg_ptr validated with access_ok(64) at entry; write_user is
        // the exception-table copy path.
        let _ = crate::arch::uaccess_safe::write_user::<u32>(msg_ptr as usize + 48, out_flags);
        // Scatter only the bytes actually staged into `buf` — `n` may
        // exceed buf.len() under MSG_TRUNC (report-only).
        let staged = core::cmp::min(copied, buf.len());
        let mut offset = 0usize;
        for &(iov_base, iov_len) in &iovs {
            if offset >= staged {
                break;
            }
            // sec-r1 TOCTOU fix: scatter from the kernel snapshot (the
            // validated iov_base/iov_len), not a re-fetch of user memory.
            let copy_len = core::cmp::min(iov_len, staged - offset);
            if copy_len > 0 {
                // iov_base validated with access_ok at snapshot time;
                // copy_out is the exception-table copy path.
                let uncopied = crate::arch::uaccess_safe::copy_out(
                    iov_base,
                    &buf[offset..offset + copy_len],
                );
                if uncopied > 0 {
                    return if offset > 0 { offset as i64 } else { -(errno::EFAULT as i64) };
                }
                offset += copy_len;
            }
        }
        if !msg_name_ptr.is_null() && !msg_namelen_ptr.is_null() {
            if crate::arch::uaccess::access_ok(msg_name_ptr as usize, 12)
                && crate::arch::uaccess::access_ok(msg_namelen_ptr as usize, 4)
            {
                // Source sockaddr, netlink_recvmsg: nl_pid is the
                // sender's port id (0 for the kernel), nl_groups the
                // destination group as a bit mask; each queued message
                // carries both. A kernel uevent is (0, 1) — receivers
                // like sd-device-monitor reject nl_groups==0 as a
                // unicast and drop the message (gdmr19: 132 drops,
                // empty udev db, no seat tags); an rtnetlink reply is
                // (0, 0); a task's unicast or multicast names that task.
                // pointers validated with access_ok.
                crate::net::netlink::put_sockaddr_nl_bound_groups(
                    msg_name_ptr,
                    msg_namelen_ptr,
                    origin.portid,
                    origin.group,
                );
            }
        }
        // SO_PASSCRED on a netlink socket attaches an SCM_CREDENTIALS
        // cmsg to every receive (netlink_recvmsg -> scm_recv) with the
        // credentials the message was sent with: kernel-originated
        // messages (uevents, rtnetlink replies) carry {pid=0, uid=0,
        // gid=0}, a task's message that task's own. Without it OH's
        // ueventd (ReadUeventMessage) DROPS the message as "Unexpected
        // control message".
        if nlsock.options.lock().passcred {
            // msg_ptr was access_ok(64)-validated at fn entry; the
            // writer bounds everything against the caller's msg_control.
            match deliver_netlink_cred_cmsg(msg_ptr, origin.cred) {
                Ok(n) => {
                    let _ = n; // msg_controllen updated by the writer
                }
                Err(e) => return e,
            }
        } else {
            // No cmsgs: report 0 control bytes written.
            zero_controllen();
        }
        return n as i64;
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET recvmsg — one datagram per call
    // with the peer sockaddr (sockaddr_in / sockaddr_ll) as msg_name.
    if let Some((rsock, file_nonblock)) = crate::net::raw::raw_file_of_file(&file) {
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = rsock.rcvtimeo_deadline();
        let (n, src) =
            match crate::net::raw::raw_recv(&rsock, &mut buf, nonblock, deadline) {
                Ok(r) => r,
                Err(e) => return e as i64,
            };
        let mut offset = 0usize;
        for &(iov_base, iov_len) in &iovs {
            if offset >= n {
                break;
            }
            // sec-r1 TOCTOU fix: scatter from the kernel snapshot (the
            // validated iov_base/iov_len), not a re-fetch of user memory.
            let copy_len = core::cmp::min(iov_len, n - offset);
            if copy_len > 0 {
                // iov_base validated with access_ok at snapshot time;
                // copy_out is the exception-table copy path.
                let uncopied = crate::arch::uaccess_safe::copy_out(
                    iov_base,
                    &buf[offset..offset + copy_len],
                );
                if uncopied > 0 {
                    return if offset > 0 { offset as i64 } else { -(errno::EFAULT as i64) };
                }
                offset += copy_len;
            }
        }
        if let Some(src) = src {
            if !msg_name_ptr.is_null() && !msg_namelen_ptr.is_null() {
                let want = {
                    // msg_namelen_ptr validated with access_ok(4) at entry;
                    // read_user is the exception-table copy path.
                    crate::arch::uaccess_safe::read_user::<u32>(msg_namelen_ptr as usize)
                        .unwrap_or(0)
                        .min(20) as usize
                };
                if want > 0
                    && crate::arch::uaccess::access_ok(msg_name_ptr as usize, want)
                {
                    // pointers validated with access_ok.
                    crate::net::raw::copy_src_to_user(
                        src,
                        msg_name_ptr,
                        want as u32,
                        msg_namelen_ptr,
                    );
                }
            }
        }
        // Raw-socket receive writes no cmsgs — report 0 control bytes.
        zero_controllen();
        return n as i64;
    }

    // Get socket and receive (W3: through the blocking recv engine).
    let (socket, file_nonblock) = match socket_file_ref(&file) {
        Some(s) => s,
        None => return -(errno::ENOTSOCK as i64),
    };
    // Receive-flag gates (recvmsg01): MSG_OOB unsupported here (EINVAL);
    // MSG_ERRQUEUE on a never-queued error socket is EAGAIN.
    const MSG_OOB_MSG: i32 = 0x01;
    const MSG_ERRQUEUE_MSG: i32 = 0x2000;
    if flags & MSG_OOB_MSG != 0 {
        return -(errno::EINVAL as i64);
    }
    if flags & MSG_ERRQUEUE_MSG != 0 {
        return -(errno::EAGAIN as i64);
    }
    let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = socket.rcvtimeo_deadline();

    // W3: MSG_TRUNC — measure the NEXT (about-to-be-received) datagram
    // against the iovec space BEFORE consuming it.
    let datagram_truncated = if socket.sock_type == crate::net::socket::SocketType::Udp {
        let proto = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
        if proto >= 0 {
            crate::net::udp::udp_next_dgram_len(proto)
                .map(|l| l > total_buf_len)
                .unwrap_or(false)
        } else {
            false
        }
    } else {
        false
    };

    // review F7: MSG_PEEK — inet sockets honor it now (the flag is plumbed
    // into socket_recv_ctl; the AF_UNIX branch above already did).
    let peek = (flags & MSG_PEEK) != 0;
    let (bytes_read, src_addr) =
        match crate::net::socket::socket_recv_ctl(&socket, &mut buf, nonblock, deadline, peek) {
            Ok(r) => r,
            Err(e) => return e as i64,
        };

    // W3: MSG_TRUNC — a datagram longer than the iovec space was truncated.
    let mut out_flags: u32 = 0;
    if datagram_truncated && bytes_read > 0 {
        out_flags |= MSG_TRUNC as u32;
    }
    // Scatter data back to iovecs (sec-r1 TOCTOU fix: kernel snapshot —
    // the validated iov_base/iov_len, not a re-fetch of user memory).
    let mut offset = 0usize;
    for &(iov_base, iov_len) in &iovs {
        if offset >= bytes_read { break; }
        let copy_len = core::cmp::min(iov_len, bytes_read - offset);
        if copy_len > 0 {
            // R20-3: exception-table copy — a raw
            // copy_nonoverlapping to an unmapped (or COW-read-only) user
            // page faulted the kernel. copy_out is that typed path.
            let uncopied = crate::arch::uaccess_safe::copy_out(
                iov_base,
                &buf[offset..offset + copy_len],
            );
            if uncopied > 0 {
                return if offset > 0 { offset as i64 } else { -(errno::EFAULT as i64) };
            }
            offset += copy_len;
        }
    }

    // W3: write the source address into msg_name/msg_namelen (UDP peers
    // are now visible; TCP reports the connected remote).
    // P1 IPv6: family-aware shape (v6 sockets get sockaddr_in6; a v4
    // source is reported v4-mapped). The access_ok bound is the family
    // size (the old 16-byte check let a v6 write push 28 bytes past it),
    // and the caller's msg_namelen value bounds the copy — move_addr_to_user
    // semantics.
    if let Some((addr, port)) = src_addr {
        if !msg_name_ptr.is_null() && !msg_namelen_ptr.is_null() {
            let want = if socket.is_ipv6() { 28 } else { 16 };
            if crate::arch::uaccess::access_ok(msg_name_ptr as usize, want)
                && crate::arch::uaccess::access_ok(msg_namelen_ptr as usize, 4)
            {
                // msg_namelen_ptr was fixed to point at the msghdr's
                // msg_namelen field (inside the access_ok(64) range);
                // read_user is the exception-table copy path.
                let limit = match crate::arch::uaccess_safe::read_user::<u32>(
                    msg_namelen_ptr as usize,
                ) {
                    Some(v) if (v as i32) >= 0 => (v as usize).min(128),
                    _ => want,
                };
                // pointers validated with access_ok; exception-table copy.
                put_sockaddr_family(&socket, msg_name_ptr as usize, msg_namelen_ptr as usize, limit, port, addr);
            }
        }
    }

    // W3: msg_flags (offset 48 in msghdr) — MSG_TRUNC when a UDP datagram
    // was longer than the provided buffer space.
    // (datagram_truncated was measured pre-receive; see above.)
    // msg_ptr validated with access_ok(64); write_user is the
    // exception-table copy path.
    // IP_PKTINFO / IP_RECVTTL on a UDP socket: the datagram's destination
    // address and TTL ride along as cmsgs (reference ip_cmsg_recv). Any
    // other socket reports no cmsgs — 0 control bytes.
    let (want_pktinfo, want_recvttl) = {
        let o = socket.options.lock();
        (o.ip_pktinfo, o.ip_recvttl)
    };
    if socket.sock_type == crate::net::socket::SocketType::Udp && (want_pktinfo || want_recvttl) {
        let udp_proto = socket.udp_fd.load(core::sync::atomic::Ordering::Acquire);
        let (dst_addr, ttl) = if udp_proto >= 0 {
            crate::net::udp::udp_last_rx_meta(udp_proto).unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        if let Err(e) = deliver_udp_ip_cmsgs(msg_ptr, dst_addr, ttl, want_pktinfo, want_recvttl, out_flags) {
            return e;
        }
    } else {
        let _ = crate::arch::uaccess_safe::write_user::<u32>(msg_ptr as usize + 48, out_flags);
        zero_controllen();
    }

    bytes_read as i64
}

/// sys_socketpair - Create pair of connected sockets (NR 199)
///
/// # Arguments
/// - args[0]: domain - protocol family
/// - args[1]: type - socket type
/// - args[2]: protocol - protocol
/// - args[3]: sv - pointer to int[2] for fds
pub fn sys_socketpair(args: SyscallArgs) -> i64 {
    let domain = args[0] as i32;
    let _type_ = args[1] as i32;
    let _protocol = args[2] as i32;
    let sv = args[3] as *mut i32;

    if sv.is_null() {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(sv as usize, 8) {
        return -(errno::EFAULT as i64);
    }

    // Only AF_UNIX (1) supports socketpair. Linux still runs the domain's
    // create validation first, so an inet socketpair fails with the SAME
    // errno socket() would (EINVAL for bad type bits, EPROTONOSUPPORT for
    // a type/protocol mismatch — LTP socketpair01), and only valid inet
    // sockets reach the "no socketpair op" EOPNOTSUPP.
    if domain != 1 {
        const SOCK_TYPE_MASK_SP: i32 = 0xF;
        const SOCK_NONBLOCK_SP: i32 = 0x800;
        const SOCK_CLOEXEC_SP: i32 = 0x80000;
        const AF_INET_SP: i32 = 2;
        const AF_INET6_SP: i32 = 10;
        const SOCK_STREAM_SP: i32 = 1;
        const SOCK_DGRAM_SP: i32 = 2;
        const SOCK_RAW_SP: i32 = 3;
        const IPPROTO_TCP_SP: i32 = 6;
        const IPPROTO_UDP_SP: i32 = 17;
        if domain == AF_INET_SP || domain == AF_INET6_SP {
            if _type_ & !(SOCK_TYPE_MASK_SP | SOCK_NONBLOCK_SP | SOCK_CLOEXEC_SP) != 0 {
                return -(errno::EINVAL as i64);
            }
            match _type_ & SOCK_TYPE_MASK_SP {
                SOCK_STREAM_SP => {
                    if _protocol != 0 && _protocol != IPPROTO_TCP_SP {
                        return -(errno::EPROTONOSUPPORT as i64);
                    }
                }
                SOCK_DGRAM_SP => {
                    if _protocol != 0 && _protocol != IPPROTO_UDP_SP {
                        return -(errno::EPROTONOSUPPORT as i64);
                    }
                }
                // SOCK_RAW never gets a socketpair op; LTP expects
                // EPROTONOSUPPORT for the raw case.
                SOCK_RAW_SP => return -(errno::EPROTONOSUPPORT as i64),
                _ => {}
            }
            // Valid inet socket, but inet has no socketpair operation.
            return -(errno::EOPNOTSUPP as i64);
        }
        return -(errno::EAFNOSUPPORT as i64);
    }

    // P0-1: real AF_UNIX socketpair — two pre-connected fds (STREAM pairs
    // get a bidirectional buffer pair, DGRAM pairs per-message delivery).
    let (fd0, fd1) = match crate::net::unix::unix_socketpair(_type_) {
        Ok(pair) => pair,
        Err(e) => return e as i64,
    };
    // sv was access_ok(8)-validated above; write_user is the
    // exception-table copy path. A faulting store (LTP socketpair01's
    // bad/unaligned sv) must fail the syscall with EFAULT, not succeed
    // with the fds lost.
    {
        let ok0 = crate::arch::uaccess_safe::write_user(sv as usize, fd0 as i32);
        let ok1 = crate::arch::uaccess_safe::write_user(sv as usize + 4, fd1 as i32);
        if !ok0 || !ok1 {
            crate::fs::close_file_fd(fd0);
            crate::fs::close_file_fd(fd1);
            return -(errno::EFAULT as i64);
        }
    }
    0
}

/// sys_sendmmsg - Send multiple messages (NR 269)
///
/// # Arguments
/// - args[0]: fd - socket fd
/// - args[1]: msgvec - pointer to mmsghdr array
/// - args[2]: vlen - number of messages
/// - args[3]: flags - flags
///
/// struct mmsghdr { struct msghdr msg; unsigned int len; }
/// struct msghdr is 56 bytes on 64-bit; mmsghdr = 64 bytes (4-byte msg_len + 4 pad)
///
/// W3 (ABI): first-failure semantics — an error on the FIRST message is
/// returned as the negative errno; after ≥1 successful sends the count is
/// returned (returning 0 here lied "no messages" under the Linux ABI).
pub fn sys_sendmmsg(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let msgvec = args[1] as *const u8;
    let vlen = args[2] as u32;
    let flags = args[3] as i32;

    if msgvec.is_null() || vlen == 0 {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(msgvec as usize, vlen as usize * 64) {
        return -(errno::EFAULT as i64);
    }

    // A nonexistent fd is EBADF BEFORE any socket-ness test (reference
    // sockfd_lookup; same order as setsockopt/sendmsg) — the old path
    // answered ENOTSOCK for fd=-1 (LTP sendmmsg02's bad-fd case).
    if crate::fs::file::get_file_fd_safe(fd as usize).is_none() {
        return -(errno::EBADF as i64);
    }

    // P0-1/P0-2: AF_UNIX / AF_NETLINK — route each mmsghdr through the
    // single-message sys_sendmsg (an mmsghdr's first 56 bytes ARE an
    // msghdr; msg_len is written back at offset 56).
    // Leg-52 lever A: one lookup shared by both family probes.
    let fam_file = crate::sched::get_current_fdtable().and_then(|t| t.get_file(fd as usize));
    if fam_file.as_ref().and_then(crate::net::unix::unix_file_of_file).is_some()
        || fam_file.as_ref().and_then(crate::net::netlink::netlink_file_of_file).is_some()
    {
        let mut total_sent = 0u32;
        for i in 0..vlen as usize {
            // msgvec access_ok-validated above; mm within range.
            let mm = msgvec as usize + i * 64;
            let ret = sys_sendmsg([
                fd as u64,
                mm as usize as u64,
                flags as u64,
                0,
                0,
                0,
            ]);
            if ret < 0 {
                if total_sent == 0 {
                    return ret;
                }
                break;
            }
            // mm within validated range; write_user copies 4 bytes.
            let _ = crate::arch::uaccess_safe::write_user::<u32>(mm as usize + 56, ret as u32);
            total_sent += 1;
            // review F8: a zero-length send COUNTS (msg_len=0) and the
            // batch continues — the reference __sys_sendmmsg only stops
            // on an error or vlen exhaustion.
        }
        return total_sent as i64;
    }

    let (socket, file_nonblock) = match socket_file_of_checked(fd) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = socket.sndtimeo_deadline();

    let mut total_sent = 0u32;
    for i in 0..vlen as usize {
        // mmsghdr: msghdr (56 bytes) + msg_len (4 bytes)
        // msgvec validated with access_ok; mm offset within validated
        // range; the typed family is the exception-table copy path.
        let mm = msgvec as usize + i * 64;
        // msghdr layout: msg_name(8), msg_namelen(4), msg_iov(8), msg_iovlen(8),
        //                 msg_control(8), msg_controllen(8), msg_flags(4) = 48 bytes
        let msg_name_ptr = crate::arch::uaccess_safe::read_user::<*const u8>(mm)
            .unwrap_or(core::ptr::null());
        let msg_iov_ptr = get_user_usize(mm + 16);
        let msg_iovlen = get_user_usize(mm + 24);
        // R20-2: bound the iovec count (UIO_MAXIOV) — an unbounded
        // user u64 here looped the kernel over wild pointers (each
        // iteration a raw kernel deref of msg_iov_ptr+j*16). Stop the
        // whole batch, mirroring Linux's -EMSGSIZE on __sys_sendmmsg.
        if msg_iovlen > 1024 {
            if total_sent == 0 {
                return -(errno::EMSGSIZE as i64);
            }
            break;
        }
        // R20-3: range-check the iovec array before raw deref (see
        // sys_sendmsg); return partial success on a bad one.
        if !crate::arch::uaccess::access_ok(msg_iov_ptr as usize, msg_iovlen * 16) {
            if total_sent == 0 {
                return -(errno::EFAULT as i64);
            }
            return total_sent as i64;
        }

        // Gather data from iovec
        let mut buf = alloc::vec::Vec::new();
        let mut total_len = 0usize;
        for j in 0..msg_iovlen {
            // iovec fields at validated offset; iov_base validated below.
            let iov_base = get_user_usize(msg_iov_ptr.wrapping_add(j * 16));
            let iov_len = get_user_usize(msg_iov_ptr.wrapping_add(j * 16 + 8));
            if iov_len > 0 {
                if !crate::arch::uaccess::access_ok(iov_base, iov_len) {
                    if total_sent == 0 {
                        return -(errno::EFAULT as i64);
                    }
                    return total_sent as i64; // Return partial success
                }
                // R7-D4: bound the aggregate (see sys_sendmsg).
                // R32-B2: check the RUNNING total inside the loop — the
                // old per-iov-only check let each message gather up to
                // 1024 × 256KB before sending (heap over-allocation).
                if total_len.saturating_add(iov_len) > crate::syscall::io::RW_CHUNK.saturating_mul(4)
                {
                    if total_sent == 0 {
                        return -(errno::EMSGSIZE as i64);
                    }
                    return total_sent as i64;
                }
                // iov_base validated with access_ok; copy_in is the
                // exception-table copy path (SUM=0 safe).
                let start = buf.len();
                buf.resize(start + iov_len, 0);
                if crate::arch::uaccess_safe::copy_in(
                    &mut buf[start..start + iov_len],
                    iov_base,
                ) > 0
                {
                    if total_sent == 0 {
                        return -(errno::EFAULT as i64);
                    }
                    return total_sent as i64;
                }
                total_len += iov_len;
            }
        }

        // review F8: a zero-length message is SENT (the reference sends a
        // 0-byte datagram / 0-byte stream write, reports msg_len=0, and
        // continues) — the old break skipped the message entirely.
        // (Fall through with the empty buffer; socket_send_ctl handles a
        // 0-byte send on every family.)

        // W3: UDP above 65507 → EMSGSIZE (first failure semantics).
        if socket.sock_type == crate::net::socket::SocketType::Udp
            && total_len > crate::net::udp::UDP_MAX_DATAGRAM
        {
            if total_sent == 0 {
                return -(errno::EMSGSIZE as i64);
            }
            break;
        }

        // W3: per-message msg_name destination (same parse as sendmsg).
        // P1 IPv6: family-aware parse (v4-mapped normalizes to V4).
        // review F9: a family that does not parse is EAFNOSUPPORT — the
        // same contract sys_sendmsg enforces; the old `Err(_) => None`
        // silently sent the message UNADDRESSED.
        let dest_addr = if !msg_name_ptr.is_null()
            && crate::arch::uaccess::access_ok(msg_name_ptr as usize, 16)
        {
            match parse_sockaddr_inet(msg_name_ptr) {
                Ok(ParsedSockAddr::V4 { addr, port }) => {
                    Some((crate::net::ipv6::IpAddr::V4(addr), port))
                }
                Ok(ParsedSockAddr::V6 { addr, port }) => {
                    Some((crate::net::ipv6::IpAddr::V6(addr), port))
                }
                Err(_) => {
                    if total_sent == 0 {
                        return -(errno::EAFNOSUPPORT as i64);
                    }
                    break;
                }
            }
        } else {
            None
        };

        let sent = match crate::net::socket::socket_send_ctl(
            &socket,
            &buf,
            dest_addr,
            nonblock,
            deadline,
            flags & MSG_MORE != 0,
        ) {
            Ok(n) => n,
            // W3: first failure with nothing sent returns the errno.
            Err(e) => {
                if total_sent == 0 {
                    return e as i64;
                }
                break;
            }
        };
        // Write msg_len in mmsghdr
        // mm offset within validated msgvec range; write_user is the
        // exception-table copy path.
        let _ = crate::arch::uaccess_safe::write_user::<u32>(mm + 56, sent as u32);
        total_sent += 1;
    }
    total_sent as i64
}

/// sys_recvmmsg - Receive multiple messages (NR 243)
///
/// # Arguments
/// - args[0]: fd - socket fd
/// - args[1]: msgvec - pointer to mmsghdr array
/// - args[2]: vlen - number of messages
/// - args[3]: flags - flags
/// - args[4]: timeout - pointer to timespec
///
/// W3 (ABI): first-failure semantics (error on message 0 returns the
/// errno; ≥1 received returns the count — 0 stays reserved for "no
/// messages"); the `timeout` timespec bounds the whole receive (Linux
/// recvmmsg contract); blocking/O_NONBLOCK/MSG_DONTWAIT honored.
pub fn sys_recvmmsg(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let msgvec = args[1] as *mut u8;
    let vlen = args[2] as u32;
    let flags = args[3] as i32;
    let timeout = args[4] as *const u8;

    if msgvec.is_null() || vlen == 0 {
        return -(errno::EFAULT as i64);
    }
    if !crate::arch::uaccess::access_ok(msgvec as usize, vlen as usize * 64) {
        return -(errno::EFAULT as i64);
    }

    // P0-1/P0-2: AF_UNIX / AF_NETLINK — route each mmsghdr through the
    // single-message sys_recvmsg (msg_len written back at offset 56; the
    // recvmmsg batch timeout is approximated by SO_RCVTIMEO here).
    // Leg-52 lever A: one lookup shared by both family probes.
    let fam_file = crate::sched::get_current_fdtable().and_then(|t| t.get_file(fd as usize));
    if fam_file.as_ref().and_then(crate::net::unix::unix_file_of_file).is_some()
        || fam_file.as_ref().and_then(crate::net::netlink::netlink_file_of_file).is_some()
    {
        let mut total_recv = 0u32;
        for i in 0..vlen as usize {
            // msgvec access_ok-validated above; mm within range.
            let mm = msgvec as usize + i * 64;
            let ret = sys_recvmsg([
                fd as u64,
                mm as usize as u64,
                flags as u64,
                0,
                0,
                0,
            ]);
            if ret < 0 {
                if total_recv == 0 {
                    return ret;
                }
                break;
            }
            // mm within validated range; write_user copies 4 bytes.
            let _ = crate::arch::uaccess_safe::write_user::<u32>(mm as usize + 56, ret as u32);
            total_recv += 1;
            // review F8: a zero-length receive COUNTS and the batch
            // continues (a 0-length datagram, or stream EOF — the next
            // round decides); the reference __sys_recvmmsg only stops on
            // error / EAGAIN / vlen exhaustion.
        }
        return total_recv as i64;
    }

    let (socket, file_nonblock) = match socket_file_of_checked(fd) {
        Ok(s) => s,
        Err(e) => return e,
    };
    let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;

    // W3: recvmmsg's own timeout overrides SO_RCVTIMEO for the batch.
    let mut deadline = socket.rcvtimeo_deadline();
    if !timeout.is_null() && crate::arch::uaccess::access_ok(timeout as usize, 16) {
        let mut ts = [0u8; 16];
        // timeout validated with access_ok(16); copy_in is the
        // exception-table copy path.
        if crate::arch::uaccess_safe::copy_in(&mut ts, timeout as usize) == 0 {
            let sec = i64::from_ne_bytes(ts[0..8].try_into().unwrap());
            let nsec = i64::from_ne_bytes(ts[8..16].try_into().unwrap());
            if sec < 0 || nsec < 0 {
                return -(errno::EINVAL as i64);
            }
            let us = (sec as u64).saturating_mul(1_000_000)
                + (nsec as u64) / 1_000;
            if us == 0 {
                // Zero timeout = poll once (deadline already due).
                deadline = Some(crate::drivers::timer::get_jiffies());
            } else {
                deadline = Some(crate::drivers::timer::get_jiffies() + (us / 10_000).max(1));
            }
        }
    }

    let mut total_recv = 0u32;
    for i in 0..vlen as usize {
        // msgvec validated with access_ok; mm offset within validated
        // range; the typed family is the exception-table copy path.
        let mm = msgvec as usize + i * 64;
        let msg_iov_ptr = get_user_usize(mm + 16);
        let msg_iovlen = get_user_usize(mm + 24);

        // Calculate total buffer size
        let mut total_buf_len = 0usize;
        // R20-2: bound the iovec count (UIO_MAXIOV) — see sys_sendmmsg.
        if msg_iovlen > 1024 {
            if total_recv == 0 {
                return -(errno::EMSGSIZE as i64);
            }
            break;
        }
        // R20-3: range-check the iovec array before raw deref (see
        // sys_sendmsg); return partial success on a bad one.
        if !crate::arch::uaccess::access_ok(msg_iov_ptr as usize, msg_iovlen * 16) {
            if total_recv == 0 {
                return -(errno::EFAULT as i64);
            }
            return total_recv as i64;
        }
        // TOCTOU fix (sec-r1, L2): fetch each message's iovec array ONCE
        // and scatter from the snapshot — the old code re-read the entries
        // after the receive, so a racing thread could rewrite them between
        // validation and use (double-fetch).
        let mut iovs: alloc::vec::Vec<(usize, usize)> =
            alloc::vec::Vec::with_capacity(msg_iovlen);
        for j in 0..msg_iovlen {
            // iovec fields at validated offset; iov_base validated below.
            let iov_base = get_user_usize(msg_iov_ptr.wrapping_add(j * 16));
            let iov_len = get_user_usize(msg_iov_ptr.wrapping_add(j * 16 + 8));
            if iov_len > 0 && !crate::arch::uaccess::access_ok(iov_base, iov_len) {
                if total_recv == 0 {
                    return -(errno::EFAULT as i64);
                }
                return total_recv as i64;
            }
            total_buf_len += iov_len;
            // R7-D4: bound the aggregate (see sys_recvmsg).
            if total_buf_len > crate::syscall::io::RW_CHUNK.saturating_mul(4) {
                if total_recv == 0 {
                    return -(errno::EMSGSIZE as i64);
                }
                return total_recv as i64;
            }
            iovs.push((iov_base, iov_len));
        }

        // review F8: a zero-length buffer still RECEIVES (and consumes) a
        // zero-length datagram / stream chunk — the reference recvmmsg
        // counts msg_len=0 messages and continues; only error / EAGAIN /
        // vlen exhaustion stops the batch. The old break made a leading
        // empty iovec abort the whole batch (socket_recv_ctl consumes the
        // head datagram even when the copy length is 0).

        let mut buf = alloc::vec![0u8; total_buf_len];
        // review F7: MSG_PEEK plumbed through the inet engines (recvmmsg
        // applies its flags to every message, like the reference).
        let peek = (flags & MSG_PEEK) != 0;
        let (bytes_read, _src) =
            match crate::net::socket::socket_recv_ctl(&socket, &mut buf, nonblock, deadline, peek) {
                Ok(r) => r,
                Err(e) => {
                    // W3: first would-block/error with nothing received
                    // returns the errno (0 stays "no messages").
                    if total_recv == 0 {
                        return e as i64;
                    }
                    break;
                }
            };
        // Scatter data back to iovecs (sec-r1 TOCTOU fix: the kernel
        // snapshot built above, not a re-fetch of user memory).
        let mut offset = 0usize;
        for &(iov_base, iov_len) in &iovs {
            if offset >= bytes_read { break; }
            let copy_len = core::cmp::min(iov_len, bytes_read - offset);
            if copy_len > 0 {
                // R20-3: exception-table copy — see sys_recvmsg.
                let uncopied = crate::arch::uaccess_safe::copy_out(
                    iov_base,
                    &buf[offset..offset + copy_len],
                );
                if uncopied > 0 {
                    if total_recv > 0 {
                        return total_recv as i64;
                    }
                    return -(errno::EFAULT as i64);
                }
                offset += copy_len;
            }
        }
        // mm offset within validated msgvec range; write_user is the
        // exception-table copy path.
        let _ = crate::arch::uaccess_safe::write_user::<u32>(mm + 56, bytes_read as u32);
        total_recv += 1;
        // review F8: a 0-length message (empty datagram / stream EOF)
        // counts and the batch continues — the loop is bounded by vlen.
    }
    total_recv as i64
}

/// sys_accept4 - Accept connection (with flags)
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: addr - pointer to sockaddr (output)
/// - args[2]: addrlen - pointer to address length (input/output)
/// - args[3]: flags - SOCK_CLOEXEC, SOCK_NONBLOCK
///
/// W3: SOCK_CLOEXEC / SOCK_NONBLOCK are honored (socket_create_accepted
/// applies them to the new fd); unknown flag bits are EINVAL like Linux.
pub fn sys_accept4(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let addr_ptr = args[1] as *mut u8;
    let addrlen_ptr = args[2] as *mut u32;
    let flags = args[3] as i32;

    const KNOWN_ACCEPT_FLAGS: i32 =
        crate::net::socket::SOCK_CLOEXEC_FLAG | crate::net::socket::SOCK_NONBLOCK_FLAG;
    if flags & !KNOWN_ACCEPT_FLAGS != 0 {
        return -(errno::EINVAL as i64);
    }

    sys_accept_common(fd, flags, addr_ptr, addrlen_ptr)
}

/// sys_recvfrom - Receive data (possibly getting source address)
///
/// # Arguments
/// - args[0]: fd - socket file descriptor
/// - args[1]: buf - pointer to data buffer
/// - args[2]: len - buffer length
/// - args[3]: flags - flags
/// - args[4]: addr - pointer to source address (optional, output)
/// - args[5]: addrlen - pointer to address length (optional, input/output)
///
/// # Returns
/// Returns number of bytes received on success, negative error code on failure
pub fn sys_recvfrom(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf_ptr = args[1] as *mut u8;
    let len = args[2] as usize;
    let flags = args[3] as i32;
    let addr_ptr = args[4] as *mut u8;
    let addrlen_ptr = args[5] as *mut u32;

    // Entry fd classification (recvfrom(2)): a descriptor that is not
    // open is EBADF; an open descriptor that is not a socket is ENOTSOCK
    // (LTP recvfrom01 cases 1-2). The address pointers are deliberately
    // NOT validated here — the source address is written back only after
    // a successful receive (see the write-back block at the end).
    // Leg-52 lever A: resolve the descriptor ONCE and pass &file through
    // the family ladder (see sys_sendto's note) — the old shape paid one
    // get_file per family probe on every recvfrom.
    // SAFETY: fdtable read only; the Arc is dropped at function exit.
    let file = match crate::fs::get_file_fd(fd) {
        Some(f) => f,
        None => return -(errno::EBADF as i64),
    };

    // Check buffer pointer validity. A NULL buffer with len == 0 is a
    // legal "size probe" shape (recv(fd, NULL, 0, MSG_PEEK|MSG_TRUNC) —
    // systemd's next_datagram_size_fd sizes its receive buffer this way
    // before EVERY sd-device-monitor receive); EFAULT only when there
    // are bytes to land and the pointer cannot hold them.
    if buf_ptr.is_null() && len > 0 {
        return -(errno::EFAULT as i64);
    }

    // Validate user buffer pointer
    if len > 0 && !crate::arch::uaccess::access_ok(buf_ptr as usize, len) {
        return -(errno::EFAULT as i64);
    }

    if len == 0 {
        // Datagram size probe: with MSG_TRUNC the caller learns the
        // next datagram's FULL size even from a zero-length receive
        // (Linux returns skb->len). Netlink answers here — an empty
        // queue answers EAGAIN under nonblock, like a real receive.
        const MSG_TRUNC_PROBE: i32 = 0x20;
        if (flags & MSG_TRUNC_PROBE) != 0 {
            if let Some((nlsock, file_nonblock)) =
                crate::net::netlink::netlink_file_of_file(&file)
            {
                let peek = (flags & MSG_PEEK) != 0;
                let deadline = nlsock.rcvtimeo_deadline();
                return match crate::net::netlink::netlink_recv_ext(
                    &nlsock,
                    &mut [],
                    file_nonblock || (flags & MSG_DONTWAIT) != 0,
                    deadline,
                    peek,
                    true,
                ) {
                    Ok((_, _full_len, reported, _)) => reported as i64,
                    Err(e) => e as i64,
                };
            }
        }
        // An AF_UNIX datagram or seqpacket socket has no total-length
        // special case in the reference: a receive of zero bytes goes
        // through the queue like any other (waits for a record, or
        // EAGAIN, when the queue is empty; without MSG_PEEK it consumes
        // the record), and the return value is the record's full length
        // under MSG_TRUNC and 0 without it (af_unix.c __unix_dgram_recvmsg:
        // "err = (flags & MSG_TRUNC) ? skb->len - skip : size"). This is
        // systemd's size probe, next_datagram_size_fd(), and until
        // 2026-12-09 it answered 0 here, which systemd takes for a
        // disconnected peer: systemd-udevd dropped every udevadm control
        // message for that reason. Streams keep the immediate 0 (the
        // reference's unix_stream_read_generic returns at once for an
        // empty buffer).
        if let Some((usock, file_nonblock)) = crate::net::unix::unix_file_of_file(&file) {
            if matches!(
                usock.kind,
                crate::net::unix::UnixKind::Dgram | crate::net::unix::UnixKind::Seqpacket
            ) {
                let peek = (flags & MSG_PEEK) != 0;
                let deadline = usock.rcvtimeo_deadline();
                return match crate::net::unix::unix_recv_ctl(
                    &usock,
                    &mut [],
                    file_nonblock || (flags & MSG_DONTWAIT) != 0,
                    deadline,
                    peek,
                ) {
                    Ok(r) => {
                        if (flags & MSG_TRUNC_PROBE) != 0 {
                            r.orig_len as i64
                        } else {
                            r.len as i64
                        }
                    }
                    Err(e) => e as i64,
                };
            }
        }
        return 0;
    }

    // P0-1: AF_UNIX — receive into a kernel buffer, report the sender path.
    // perf-ipc: no zero-fill of the stage (the receive engine writes
    // exactly the bytes it reports back; a `resize(stage, 0)` was a
    // memset of up to 64 KiB on EVERY recvfrom before any byte landed).
    // R37 (review-func): DGRAM/SEQPACKET stage the FULL requested buffer
    // (bounded at the send-side 4*RW_CHUNK ceiling) — the old RW_CHUNK
    // cap truncated every receive of a datagram larger than 64KB even
    // though the send side now delivers it whole (recv() returned 65536
    // with no MSG_TRUNC signal for a 100KB record). STREAM keeps the
    // chunked stage: a partial read is legal and later reads drain the
    // rest.
    if let Some((usock, file_nonblock)) = crate::net::unix::unix_file_of_file(&file) {
        // unixrd probe: outer bracket + outcome counts (the hilogd 2-byte
        // length peek rides this entry).
        let ur_t0 = crate::debug::unixrd::now();
        crate::debug::unixrd::bump(&crate::debug::unixrd::RF_N);
        if (flags & MSG_PEEK) != 0 {
            crate::debug::unixrd::bump(&crate::debug::unixrd::RF_PEEK_N);
        }
        const UNIX_STAGE_MAX: usize = crate::syscall::io::RW_CHUNK.saturating_mul(4);
        // 53rd (reference parity, the ohc32 syscost 999,609-call EAGAIN
        // spin): a NONBLOCKING receive on a queue that is empty, error-
        // free and not-EOF fails with EAGAIN BEFORE the kernel stage
        // buffer is reserved — the reference's unix_dgram_recvmsg
        // skb_dequeue-NULL path allocates nothing. Advisory check; the
        // engine under the wait registration remains authoritative for
        // the blocking path.
        let file_nonblock_fast = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        if file_nonblock_fast && usock.recv_not_ready_fast() {
            crate::debug::unixrd::add(&crate::debug::unixrd::RF_OUTER_NS, ur_t0);
            return -errno::EAGAIN as i64;
        }
        let stage = match usock.kind {
            crate::net::unix::UnixKind::Dgram | crate::net::unix::UnixKind::Seqpacket => {
                len.min(UNIX_STAGE_MAX)
            }
            _ => len.min(crate::syscall::io::RW_CHUNK),
        };
        let ur_t_alloc = crate::debug::unixrd::now();
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        kbuf.resize(stage, 0);
        crate::debug::unixrd::add(&crate::debug::unixrd::RF_ALLOC_NS, ur_t_alloc);
        crate::debug::unixrd::addb(&crate::debug::unixrd::RF_ALLOC_B, stage as u64);
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let peek = (flags & MSG_PEEK) != 0;
        let deadline = usock.rcvtimeo_deadline();
        let ur_t_recv = crate::debug::unixrd::now();
        let rr = crate::net::unix::unix_recv_ctl(&usock, kbuf.as_mut_slice(), nonblock, deadline, peek);
        crate::debug::unixrd::add(&crate::debug::unixrd::RF_RECV_NS, ur_t_recv);
        let out = match rr
        {
            Ok(r) => {
                crate::debug::unixrd::bump(&crate::debug::unixrd::RF_OK_N);
                if r.len > 0 {
                    // buf_ptr validated with access_ok(len) above;
                    // r.len <= stage <= len; copy_out is the
                    // exception-table copy path.
                    let ur_t_cout = crate::debug::unixrd::now();
                    let cout_fail = crate::arch::uaccess_safe::copy_out(
                        buf_ptr as usize,
                        &kbuf[..r.len],
                    ) != 0;
                    crate::debug::unixrd::add(&crate::debug::unixrd::RF_COUT_NS, ur_t_cout);
                    if cout_fail {
                        crate::debug::unixrd::add(&crate::debug::unixrd::RF_OUTER_NS, ur_t0);
                        return -(errno::EFAULT as i64);
                    }
                }
                if let Some(src) = r.src {
                    if !addr_ptr.is_null() && !addrlen_ptr.is_null() {
                        if crate::arch::uaccess::access_ok(
                            addr_ptr as usize,
                            crate::net::unix::SOCKADDR_UN_LEN,
                        ) && crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4)
                        {
                            // pointers validated with access_ok.
                            crate::net::unix::put_sockaddr_un(
                                addr_ptr,
                                addrlen_ptr,
                                Some(src.as_ref()),
                            );
                        }
                    }
                }
                // Linux recv(2)/recvfrom(2): with MSG_TRUNC on a
                // datagram/seqpacket socket the return value is the REAL
                // record length (the whole packet was consumed either
                // way); without it, the copied count.
                let ret_len = if r.truncated && (flags & MSG_TRUNC) != 0 {
                    r.orig_len
                } else {
                    r.len
                };
                ret_len as i64
            }
            Err(e) => {
                if e == -11 {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::RF_EA_N);
                } else {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::RF_ERR_N);
                }
                e as i64
            }
        };
        crate::debug::unixrd::add(&crate::debug::unixrd::RF_OUTER_NS, ur_t0);
        return out;
    }

    // P0-2: AF_NETLINK — one rtnetlink message + sockaddr_nl source.
    if let Some((nlsock, file_nonblock)) = crate::net::netlink::netlink_file_of_file(&file) {
        // Zero-length PEEK|TRUNC size probe (sd-netlink's
        // socket_read_message): report the pending datagram's full
        // length WITHOUT dequeue — the reference's netlink_recvmsg with
        // MSG_PEEK skips skb_free_datagram and MSG_TRUNC makes
        // `copied = skb->len`. The gate above routed only this exact
        // shape (netlink fd + both flags) here; a PEEK without TRUNC
        // copies min(len=0, skb->len) = 0 and also does not dequeue.
        if len == 0 {
            let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
            let deadline = nlsock.rcvtimeo_deadline();
            return match crate::net::netlink::netlink_peek_len(&nlsock, nonblock, deadline) {
                Ok(n) => {
                    if (flags & MSG_TRUNC) != 0 {
                        n as i64
                    } else {
                        0
                    }
                }
                Err(e) => e as i64,
            };
        }
        let stage = len.min(crate::syscall::io::RW_CHUNK);
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        kbuf.resize(stage, 0);
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = nlsock.rcvtimeo_deadline();
        // MSG_PEEK/MSG_TRUNC datagram semantics (same as recvmsg's
        // AF_NETLINK arm — sd-device-monitor's size probe).
        let peek = (flags & MSG_PEEK) != 0;
        let report_full = (flags & MSG_TRUNC) != 0;
        return match crate::net::netlink::netlink_recv_ext(
            &nlsock,
            kbuf.as_mut_slice(),
            nonblock,
            deadline,
            peek,
            report_full,
        ) {
            Ok((copied, _full_len, n, origin)) => {
                if copied > 0 {
                    // buf_ptr validated with access_ok(len) above; copy_out
                    // is the exception-table copy path.
                    if crate::arch::uaccess_safe::copy_out(buf_ptr as usize, &kbuf[..copied])
                        != 0
                    {
                        return -(errno::EFAULT as i64);
                    }
                }
                if !addr_ptr.is_null() && !addrlen_ptr.is_null() {
                    if crate::arch::uaccess::access_ok(addr_ptr as usize, 12)
                        && crate::arch::uaccess::access_ok(addrlen_ptr as usize, 4)
                    {
                        // Same origin rule as recvmsg above (netlink_recvmsg:
                        // the sender's port id and the destination group).
                        // pointers validated with access_ok.
                        crate::net::netlink::put_sockaddr_nl_bound_groups(
                            addr_ptr,
                            addrlen_ptr,
                            origin.portid,
                            origin.group,
                        );
                    }
                }
                n as i64
            }
            Err(e) => e as i64,
        };
    }

    // P0-2: AF_INET SOCK_RAW / AF_PACKET — one datagram + source sockaddr.
    if let Some((rsock, file_nonblock)) = crate::net::raw::raw_file_of_file(&file) {
        let stage = len.min(crate::syscall::io::RW_CHUNK);
        let mut kbuf = alloc::vec::Vec::new();
        if kbuf.try_reserve_exact(stage).is_err() {
            return -(errno::ENOMEM as i64);
        }
        kbuf.resize(stage, 0);
        let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
        let deadline = rsock.rcvtimeo_deadline();
        return match crate::net::raw::raw_recv(&rsock, kbuf.as_mut_slice(), nonblock, deadline) {
            Ok((n, src)) => {
                if n > 0 {
                    // buf_ptr validated with access_ok(len) above; copy_out
                    // is the exception-table copy path.
                    if crate::arch::uaccess_safe::copy_out(buf_ptr as usize, &kbuf[..n]) != 0 {
                        return -(errno::EFAULT as i64);
                    }
                }
                if let Some(src) = src {
                    if !addr_ptr.is_null() {
                        let want = if addrlen_ptr.is_null() {
                            20
                        } else {
                            // addrlen_ptr validated with access_ok(4);
                            // read_user is the exception-table copy path.
                            crate::arch::uaccess_safe::read_user::<u32>(
                                addrlen_ptr as usize,
                            )
                            .unwrap_or(0)
                            .min(20) as usize
                        };
                        if want > 0
                            && crate::arch::uaccess::access_ok(addr_ptr as usize, want)
                        {
                            // pointers validated with access_ok.
                            crate::net::raw::copy_src_to_user(
                                src,
                                addr_ptr,
                                want as u32,
                                addrlen_ptr,
                            );
                        }
                    }
                }
                n as i64
            }
            Err(e) => e as i64,
        };
    }

    // Get socket through the per-process fd table (review NET-C3)
    let socket = match crate::net::socket::socket_of_arc(&file) {
        Some(s) => s,
        None => return -(errno::ENOTSOCK as i64),
    };

    // Receive-flag gates (recvfrom01): MSG_OOB is not supported by this
    // TCP receive path (EINVAL); MSG_ERRQUEUE with an empty error queue is
    // EAGAIN (no socket errors are ever queued, so it is always EAGAIN —
    // the queue can never drain).
    const MSG_OOB_RX: i32 = 0x01;
    const MSG_ERRQUEUE_RX: i32 = 0x2000;
    if flags & MSG_OOB_RX != 0 {
        return -(errno::EINVAL as i64);
    }
    if flags & MSG_ERRQUEUE_RX != 0 {
        return -(errno::EAGAIN as i64);
    }

    // W3: blocking / MSG_DONTWAIT / O_NONBLOCK semantics (the socket used
    // to be permanently non-blocking — recvfrom returned EAGAIN forever).
    let file_nonblock = {
        let fdtable = match crate::sched::get_current_fdtable() {
            Some(t) => t,
            None => return -(errno::EBADF as i64),
        };
        match fdtable.get_file(fd) {
            Some(f) => (f.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0,
            None => return -(errno::EBADF as i64),
        }
    };
    let nonblock = file_nonblock || (flags & MSG_DONTWAIT) != 0;
    let deadline = socket.rcvtimeo_deadline();

    // R35: receive into a KERNEL buffer and copy to user after the socket
    // layer returns — the old raw `from_raw_parts_mut(buf_ptr, len)` ran
    // writes to user memory inside Socket::recv → TcpSocket::recv while
    // holding TCP_TABLE_LOCK (uaccess exceptions / page-fault detours in
    // the critical section). Staged at RW_CHUNK like sys_read (SYSA-C1): a
    // partial return is POSIX-legal for stream sockets, and a huge len
    // can never OOM the heap. try_reserve_exact turns OOM into ENOMEM.
    let stage = len.min(crate::syscall::io::RW_CHUNK);
    let mut kbuf = alloc::vec::Vec::new();
    if kbuf.try_reserve_exact(stage).is_err() {
        return -(errno::ENOMEM as i64);
    }
    kbuf.resize(stage, 0);

    // W3: the blocking engine also drains loopback between attempts (the
    // explicit ethernet_poll the old code did is folded in).
    // review F7: MSG_PEEK plumbed through the inet engines.
    let peek = (flags & MSG_PEEK) != 0;
    let (bytes_read, src_addr) =
        match crate::net::socket::socket_recv_ctl(&socket, kbuf.as_mut_slice(), nonblock, deadline, peek)
        {
            Ok(r) => r,
            Err(e) => return e as i64,
        };

    if bytes_read > 0 {
        // buf_ptr validated with access_ok(len) above;
        // bytes_read <= stage <= len; copy_out is the exception-table
        // copy path.
        if crate::arch::uaccess_safe::copy_out(buf_ptr as usize, &kbuf[..bytes_read]) != 0 {
            return -(errno::EFAULT as i64);
        }
    }
    // Source-address write-back (recvfrom(2) / move_addr_to_user
    // contract): runs AFTER a successful receive. The user *fromlen is
    // read — a negative value is EINVAL even though the data was
    // already consumed (LTP recvfrom01 "invalid socket addr length") —
    // then min(*fromlen, klen) address bytes are copied and *fromlen is
    // set to the FULL family size klen (the reference move_addr_to_user
    // stores klen, not the clamped count). TCP reports no per-recv
    // source (the peer IS the connection), so on a TCP socket a bad
    // `from` pointer never faults and the receive itself stands (LTP
    // "invalid socket buffer" expects exactly that).
    if !addr_ptr.is_null() {
        if let Some((addr, port)) = src_addr {
            let klen: usize = if socket.is_ipv6() { 28 } else { 16 };
            if addrlen_ptr.is_null() {
                // A NULL fromlen with a non-NULL from copies the full
                // address (move_addr_to_user with ulen == NULL).
                // bounded, family-shaped copy; the kernel source
                // buffer is well-formed. put_sockaddr_* skip the length
                // word for a NULL addrlen_ptr.
                put_sockaddr_family(&socket, addr_ptr as usize, 0, klen, port, addr);
            } else {
                // Exception-table read of the user length word.
                let ulen =
                    crate::arch::uaccess_safe::read_user::<u32>(addrlen_ptr as usize);
                match ulen {
                    None => return -(errno::EFAULT as i64),
                    Some(u) => {
                        if (u as i32) < 0 {
                            return -(errno::EINVAL as i64);
                        }
                        // SAFETY: length word proven readable above; the
                        // copy below is bounded by the caller's value via
                        // `limit` and the length store goes back to the
                        // same word.
                        put_sockaddr_family(
                            &socket,
                            addr_ptr as usize,
                            addrlen_ptr as usize,
                            (u as usize).min(128),
                            port,
                            addr,
                        );
                    }
                }
            }
        }
    }
    bytes_read as i64
}
