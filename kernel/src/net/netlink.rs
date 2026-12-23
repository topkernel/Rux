//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! AF_NETLINK sockets + minimal rtnetlink — P0-2 (network configuration
//! entry point: the `ip`/`ifconfig` path).
//!
//! Supported message set (family NETLINK_ROUTE):
//! - RTM_GETLINK (dump + single) / RTM_NEWLINK (flags up/down change)
//!   → ifinfomsg + IFLA_IFNAME / IFLA_ADDRESS / IFLA_MTU / IFLA_STATS
//! - RTM_GETADDR (dump + single) / RTM_NEWADDR / RTM_DELADDR
//!   → ifaddrmsg + IFA_ADDRESS / IFA_LOCAL / IFA_LABEL
//! - RTM_GETROUTE (dump) / RTM_NEWROUTE
//!   → rtmsg + RTA_DST / RTA_GATEWAY / RTA_OIF
//! - NLMSG_ERROR ACKs (NLM_F_ACK) and errors for unknown requests
//!
//! Model: sendmsg/sendto/write PARSES the request buffer(s) and executes
//! the commands immediately, queueing response messages on the socket's
//! receive queue; recvmsg/recvfrom/read returns exactly ONE netlink
//! message per call (Linux rtnetlink ABI). Dumps queue one message per
//! record plus a final NLMSG_DONE.
//!
//! The interface database presented here is fixed at lo (ifindex 1) and
//! eth0 (ifindex 2) — the canonical Linux indices — with flags/MTU/MAC
//! synced live from the underlying drivers/net devices, and addresses in
//! a small settable table (eth0 mirrors arp::get_local_ip()).

#![forbid(unsafe_code)]
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;

use crate::errno::constants;
use crate::fs::file::{File, FileFlags, FileOps};
use crate::net::socket::{SocketOptions, SOCK_CLOEXEC_FLAG, SOCK_NONBLOCK_FLAG, SOCK_TYPE_MASK};
use crate::process::wait::WaitQueueHead;
use crate::sync::spinlock::Spinlock;

// ============================================================================
// Constants
// ============================================================================

/// Address family
pub const AF_NETLINK: i32 = 16;

/// NETLINK_USERSOCK etc. — only ROUTE is implemented.
pub const NETLINK_ROUTE: i32 = 0;

/// NETLINK_KOBJECT_UEVENT (15) — uevent hotplug broadcast protocol (U1a).
/// Sockets bound to this protocol receive `action@devpath\0KEY=VALUE\0...`
/// blobs with NO nlmsghdr (Linux kobject_uevent wire format).
pub const NETLINK_KOBJECT_UEVENT: i32 = 15;

/// NETLINK_GENERIC (16) — the generic netlink family. The socket exists
/// and answers the family controller; no subsystem registers a family
/// yet, so a family lookup is ENOENT (NetworkManager opens two generic
/// sockets before anything else and aborts when the protocol is
/// unsupported).
pub const NETLINK_GENERIC: i32 = 16;

/// Socket types accepted for netlink
pub const SOCK_RAW: i32 = 3;

/// sizeof(struct sockaddr_nl)
pub const SOCKADDR_NL_LEN: usize = 12;

// nlmsg types
const NLMSG_NOOP: u16 = 1;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

// nlmsg flags
const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_MULTI: u16 = 0x02;
const NLM_F_ACK: u16 = 0x04;
const NLM_F_DUMP: u16 = 0x300; // ROOT | MATCH
/// Types below this are control messages; handlers run for 0x10 and up.
const NLMSG_MIN_TYPE: u16 = 0x10;
/// Maximum interface-name size including the trailing NUL.
const IFNAMSIZ: usize = 16;

// generic netlink: the family controller
/// Message type of the family controller (the first family, fixed id).
const GENL_ID_CTRL: u16 = 0x10;
/// sizeof(struct genlmsghdr): cmd, version, reserved.
const GENL_HDRLEN: usize = 4;
/// CTRL_CMD_GETFAMILY.
const CTRL_CMD_GETFAMILY: u8 = 3;

// rtnetlink message types
const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_GETLINK: u16 = 18;
const RTM_SETLINK: u16 = 19;
const RTM_NEWADDR: u16 = 20;
const RTM_DELADDR: u16 = 21;
const RTM_GETADDR: u16 = 22;
const RTM_NEWROUTE: u16 = 24;
const RTM_DELROUTE: u16 = 25;
const RTM_GETROUTE: u16 = 26;

// rtnetlink attributes
const IFLA_ADDRESS: u16 = 1;
const IFLA_IFNAME: u16 = 3;
const IFLA_MTU: u16 = 4;
const IFLA_STATS: u16 = 7;

const IFA_ADDRESS: u16 = 1;
const IFA_LOCAL: u16 = 2;
const IFA_LABEL: u16 = 3;

const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;

// Interface flags (ifr_flags / ifi_flags)
const IFF_UP: u32 = 0x1;
const IFF_BROADCAST: u32 = 0x2;
const IFF_LOOPBACK: u32 = 0x8;
const IFF_RUNNING: u32 = 0x40;

// rt scope / protocol
const RT_SCOPE_UNIVERSE: u8 = 0;
const RT_SCOPE_LINK: u8 = 253;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_STATIC: u8 = 4;

// ============================================================================
// Interface database
// ============================================================================

/// One interface record (presented index space: lo=1, eth0=2).
struct IfaceEntry {
    index: u32,
    name: &'static str,
    /// (ip host byte order, prefix length)
    addrs: Vec<(u32, u8)>,
    /// Per-interface netmask (host byte order; /24 default for eth0).
    netmask: u32,
    /// The connected route installed for the current address
    /// (network, mask) — refreshed on every address/netmask change.
    connected: Option<(u32, u32)>,
}

static IFACES: Spinlock<Vec<IfaceEntry>> = Spinlock::new(Vec::new());

/// Presented ifindex for the two devices.
const LO_INDEX: u32 = 1;
const ETH0_INDEX: u32 = 2;

/// Populate the table on first use (lo = 127.0.0.1/8, eth0 mirrors the
/// live local IP).
fn iface_init_locked() {
    let mut ifaces = IFACES.lock();
    if !ifaces.is_empty() {
        return;
    }
    ifaces.push(IfaceEntry {
        index: LO_INDEX,
        name: "lo",
        addrs: vec![(0x7F000001, 8)],
        netmask: 0xFF00_0000,
        connected: None,
    });
    ifaces.push(IfaceEntry {
        index: ETH0_INDEX,
        name: "eth0",
        addrs: vec![(crate::net::arp::get_local_ip(), 24)],
        netmask: 0xFFFF_FF00,
        connected: None,
    });
}

/// Count prefix bits of a netmask.
fn mask_to_prefix(mask: u32) -> u8 {
    mask.count_ones() as u8
}

/// Prefix length -> netmask.
fn prefix_to_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        return 0;
    }
    if prefix >= 32 {
        return 0xFFFF_FFFF;
    }
    (!0u32) << (32 - prefix)
}

/// (Re)install the connected route of an interface: the previous one is
/// removed first so `ip addr` changes never leave stale entries.
fn refresh_connected(entry: &mut IfaceEntry) {
    if let Some((net, mask)) = entry.connected.take() {
        crate::net::ipv4::route::route_remove(net, mask);
    }
    if entry.index == LO_INDEX {
        return; // route_init owns the 127/8 route
    }
    if let Some(&(ip, _)) = entry.addrs.first() {
        if ip != 0 {
            let mask = entry.netmask;
            let net = ip & mask;
            if crate::net::ipv4::route::route_add(net, mask, 0, entry.index, 1500).is_ok() {
                entry.connected = Some((net, mask));
            }
        }
    }
}

/// Live flags/mtu/mac for a presented index. Defaults mirror the drivers'
/// initial state when the device is absent.
fn iface_hw(index: u32) -> (u32, u32, [u8; 6], u16) {
    match index {
        LO_INDEX => {
            let flags = crate::drivers::net::get_loopback_device()
                .map(|d| d.flags)
                .unwrap_or(IFF_UP | IFF_RUNNING | IFF_LOOPBACK);
            (flags, 65536, [0; 6], 772) // ARPHRD_LOOPBACK
        }
        ETH0_INDEX => {
            if let Some(dev) = crate::drivers::net::get_virtio_net_device_net() {
                let mut mac = [0u8; 6];
                mac.copy_from_slice(&dev.addr[..6]);
                let mtu = dev.mtu;
                let flags = dev.flags;
                (flags, mtu, mac, 1) // ARPHRD_ETHER
            } else {
                (
                    IFF_UP | IFF_RUNNING | IFF_BROADCAST,
                    1500,
                    [0x52, 0x54, 0x00, 0x12, 0x34, 0x56],
                    1,
                )
            }
        }
        _ => (0, 0, [0; 6], 1),
    }
}

/// Apply an IFF_UP change to the underlying device.
fn iface_set_up(index: u32, up: bool) {
    let dev = match index {
        LO_INDEX => crate::drivers::net::get_loopback_device(),
        ETH0_INDEX => crate::drivers::net::get_virtio_net_device_net(),
        _ => return,
    };
    if let Some(dev) = dev {
        let name = alloc::string::String::from(dev.get_name());
        if up {
            dev.up();
        } else {
            dev.down();
        }
        // U1a uevent: notify udev of the link state change.
        crate::fs::sysfs::netdev_uevent(&name, "change");
    }
}

/// Find an interface by name (presented indices only).
fn iface_find(name: &str) -> Option<u32> {
    iface_init_locked();
    IFACES.lock().iter().find(|i| i.name == name).map(|i| i.index)
}

/// Find an interface by index (presented indices only).
fn iface_name_by_index(index: u32) -> Option<&'static str> {
    iface_init_locked();
    IFACES.lock().iter().find(|i| i.index == index).map(|i| i.name)
}

/// SIOCGIFNAME's answer written into the request: the interface of the
/// index in the union names itself in the first 16 bytes, zero padded.
/// Err(ENODEV) for an index no interface has (the reference's dev_ifname;
/// the libc of the image turns that into ENXIO for if_indextoname).
pub(crate) fn ifreq_name_by_index(ifreq: &mut [u8; IFREQ_SIZE]) -> Result<(), i32> {
    let index = u32::from_le_bytes([ifreq[16], ifreq[17], ifreq[18], ifreq[19]]);
    let name = iface_name_by_index(index).ok_or(constants::ENODEV)?;
    ifreq[..16].fill(0);
    ifreq[..name.len()].copy_from_slice(name.as_bytes());
    Ok(())
}

/// Get the primary address of an interface.
pub fn iface_get_addr(index: u32) -> Option<u32> {
    iface_init_locked();
    IFACES
        .lock()
        .iter()
        .find(|i| i.index == index)
        .and_then(|i| i.addrs.first().map(|a| a.0))
}

/// Get the netmask of an interface (host byte order).
pub fn iface_get_netmask(index: u32) -> Option<u32> {
    iface_init_locked();
    IFACES.lock().iter().find(|i| i.index == index).map(|i| i.netmask)
}

/// Set the address of an interface (replaces the primary). eth0 also
/// updates the live local IP used by the TX path and installs the
/// connected route. `prefix` 0 keeps the interface's current netmask.
pub fn iface_set_addr(index: u32, ip: u32, prefix: u8) -> bool {
    iface_init_locked();
    let mut ifaces = IFACES.lock();
    if let Some(entry) = ifaces.iter_mut().find(|i| i.index == index) {
        let prefix = if prefix == 0 {
            mask_to_prefix(entry.netmask)
        } else {
            entry.netmask = prefix_to_mask(prefix);
            prefix
        };
        entry.addrs.clear();
        entry.addrs.push((ip, prefix));
        if index == ETH0_INDEX {
            crate::net::arp::set_local_ip(ip);
        }
        refresh_connected(entry);
        true
    } else {
        false
    }
}

/// Set the netmask of an interface (ifconfig SIOCSIFNETMASK): address
/// prefixes and the connected route follow.
pub fn iface_set_netmask(index: u32, netmask: u32) -> bool {
    iface_init_locked();
    let mut ifaces = IFACES.lock();
    if let Some(entry) = ifaces.iter_mut().find(|i| i.index == index) {
        entry.netmask = netmask;
        let prefix = mask_to_prefix(netmask);
        for a in entry.addrs.iter_mut() {
            a.1 = prefix;
        }
        refresh_connected(entry);
        true
    } else {
        false
    }
}

// ============================================================================
// Netlink message builders
// ============================================================================

/// Append a netlink message (header + payload, padded to 4) to `out`.
///
/// `portid` is the DESTINATION port id and lands in `nlmsg_pid`, exactly
/// as the reference's `__nlmsg_put(skb, portid, seq, type, len, flags)`
/// does: a reply built by `netlink_ack`/`netlink_dump` carries
/// `NETLINK_CB(in_skb).portid` — the requesting socket's port id — and
/// the sender identity (the kernel) travels in the `recvmsg` source
/// `sockaddr_nl`, not in the header. The old form wrote 0 here, and
/// sd-netlink's `parse_message_one` ("not broadcast and not for us":
/// `group == 0 && hdr->nlmsg_pid != nl->sockaddr.nl.nl_pid`) dropped
/// every reply on the floor — systemd's loopback setup waited for three
/// ACKs that had arrived and been discarded (2026-12-02).
fn nlmsg_push(out: &mut Vec<u8>, portid: u32, seq: u32, msg_type: u16, flags: u16, payload: &[u8]) {
    let total = 16 + payload.len();
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&msg_type.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.extend_from_slice(&portid.to_le_bytes());
    out.extend_from_slice(payload);
    while out.len() % 4 != 0 {
        out.push(0);
    }
}

/// Append a rtattr (padded to 4) to a payload buffer.
fn rtattr_push(payload: &mut Vec<u8>, rta_type: u16, data: &[u8]) {
    let len = 4 + data.len();
    payload.extend_from_slice(&(len as u16).to_le_bytes());
    payload.extend_from_slice(&rta_type.to_le_bytes());
    payload.extend_from_slice(data);
    while payload.len() % 4 != 0 {
        payload.push(0);
    }
}

/// Build one RTM_NEWLINK response message for an interface.
fn build_link_msg(portid: u32, seq: u32, index: u32, name: &str, multi: bool) -> Vec<u8> {
    let (flags, mtu, mac, htype) = iface_hw(index);
    let mut ifinfo = Vec::new();
    ifinfo.push(0u8); // family = AF_UNSPEC
    ifinfo.push(0u8); // pad
    ifinfo.extend_from_slice(&htype.to_le_bytes());
    ifinfo.extend_from_slice(&(index as i32).to_le_bytes());
    ifinfo.extend_from_slice(&flags.to_le_bytes());
    ifinfo.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // change = ~0

    let mut payload = ifinfo;
    rtattr_push(&mut payload, IFLA_ADDRESS, &mac);
    let mut name_buf = Vec::with_capacity(name.len() + 1);
    name_buf.extend_from_slice(name.as_bytes());
    name_buf.push(0);
    rtattr_push(&mut payload, IFLA_IFNAME, &name_buf);
    rtattr_push(&mut payload, IFLA_MTU, &mtu.to_le_bytes());
    // IFLA_STATS: struct rtnl_link_stats (68 bytes is plenty for tools
    // that just walk the attribute list).
    rtattr_push(&mut payload, IFLA_STATS, &[0u8; 68]);

    let mut out = Vec::new();
    nlmsg_push(
        &mut out,
        portid,
        seq,
        RTM_NEWLINK,
        if multi { NLM_F_MULTI } else { 0 },
        &payload,
    );
    out
}

/// Build one RTM_NEWADDR response message for an interface address.
fn build_addr_msg(portid: u32, seq: u32, index: u32, ip: u32, prefix: u8, name: &str, multi: bool) -> Vec<u8> {
    let mut ifaddr = Vec::new();
    ifaddr.push(2u8); // family = AF_INET
    ifaddr.push(prefix);
    ifaddr.push(0x80); // flags = IFA_F_PERMANENT (static — `ip` prints no "dynamic")
    ifaddr.push(if index == LO_INDEX { 254u8 } else { RT_SCOPE_UNIVERSE }); // scope
    ifaddr.extend_from_slice(&index.to_le_bytes());

    let mut payload = ifaddr;
    let be = ip.to_be_bytes();
    rtattr_push(&mut payload, IFA_ADDRESS, &be);
    rtattr_push(&mut payload, IFA_LOCAL, &be);
    let mut label = Vec::with_capacity(name.len() + 1);
    label.extend_from_slice(name.as_bytes());
    label.push(0);
    rtattr_push(&mut payload, IFA_LABEL, &label);

    let mut out = Vec::new();
    nlmsg_push(
        &mut out,
        portid,
        seq,
        RTM_NEWADDR,
        if multi { NLM_F_MULTI } else { 0 },
        &payload,
    );
    out
}

/// Build one RTM_NEWROUTE response message for a route entry.
fn build_route_msg(portid: u32, seq: u32, route: &crate::net::ipv4::route::RouteEntry, multi: bool) -> Vec<u8> {
    let mut rtm = Vec::new();
    rtm.push(2u8); // family = AF_INET
    rtm.push(mask_to_prefix(route.mask));
    rtm.push(0u8); // src_len
    rtm.push(0u8); // tos
    rtm.push(RT_TABLE_MAIN);
    rtm.push(RTPROT_STATIC);
    rtm.push(if route.gateway == 0 { RT_SCOPE_LINK } else { RT_SCOPE_UNIVERSE });
    rtm.push(1u8); // RTN_UNICAST
    rtm.extend_from_slice(&0u32.to_le_bytes()); // flags

    let mut payload = rtm;
    let dst = if route.mask == 0xFFFF_FFFF {
        route.dst.to_be_bytes()
    } else {
        (route.dst & route.mask).to_be_bytes()
    };
    rtattr_push(&mut payload, RTA_DST, &dst);
    if route.gateway != 0 {
        rtattr_push(&mut payload, RTA_GATEWAY, &route.gateway.to_be_bytes());
    }
    rtattr_push(&mut payload, RTA_OIF, &(route.oif as i32).to_le_bytes());

    let mut out = Vec::new();
    nlmsg_push(
        &mut out,
        portid,
        seq,
        RTM_NEWROUTE,
        if multi { NLM_F_MULTI } else { 0 },
        &payload,
    );
    out
}

/// Build an NLMSG_ERROR (error = 0 means ACK).
fn build_error_msg(portid: u32, seq: u32, error: i32, orig_hdr: &[u8]) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&error.to_le_bytes());
    payload.extend_from_slice(orig_hdr);
    let mut out = Vec::new();
    nlmsg_push(&mut out, portid, seq, NLMSG_ERROR, 0, &payload);
    out
}

/// Build the NLMSG_DONE terminator of a dump.
fn build_done_msg(portid: u32, seq: u32) -> Vec<u8> {
    let mut out = Vec::new();
    nlmsg_push(&mut out, portid, seq, NLMSG_DONE, NLM_F_MULTI, &0i32.to_le_bytes());
    out
}

// ============================================================================
// Request attribute parsing
// ============================================================================

/// Walk the rtattr list of a request payload, invoking `f(type, data)` per
/// attribute. Payload must already be past the fixed sub-struct header.
fn for_each_rtattr(payload: &[u8], mut f: impl FnMut(u16, &[u8])) {
    let mut off = 0usize;
    while off + 4 <= payload.len() {
        let len = u16::from_le_bytes([payload[off], payload[off + 1]]) as usize;
        if len < 4 || off + len > payload.len() {
            return;
        }
        let rta_type = u16::from_le_bytes([payload[off + 2], payload[off + 3]]);
        f(rta_type, &payload[off + 4..off + len]);
        off += (len + 3) & !3;
    }
}

fn read_u32(data: &[u8]) -> Option<u32> {
    if data.len() < 4 {
        return None;
    }
    Some(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
}

// ============================================================================
// Netlink socket
// ============================================================================

/// AF_NETLINK socket.
pub struct NetlinkSocket {
    /// NETLINK_ROUTE
    pub protocol: i32,
    /// Assigned port id (the creating task's pid, or the bind-time
    /// nl_pid — review F11: bind now ADOPTS a nonzero nl_pid, getsockname
    /// reports it, and sends route to it through NETLINK_PORTID_TABLE).
    /// Atomic: written at bind (syscall context), read by getsockname
    /// and the send routing on any CPU.
    pub portid: core::sync::atomic::AtomicU32,
    /// The socket holds an entry of the port id table (the reference's
    /// nlk->bound): set by the creating-pid registration, by a bind that
    /// names a port id, or by netlink_autobind. The send paths read it
    /// once and autobind an unbound socket (the reference's netlink_sendmsg).
    bound: core::sync::atomic::AtomicBool,
    /// The peer recorded by connect(): nl_pid (the reference's
    /// nlk->nl_peer_pid) and the destination multicast group as a bit
    /// mask (nlk->dst_group). Both stay 0 until a connect names them;
    /// getpeername reports them whether or not the socket is connected.
    pub peer_portid: core::sync::atomic::AtomicU32,
    pub dst_group: core::sync::atomic::AtomicU32,
    /// Multicast subscription mask (bit N-1 set = group N joined).
    /// Linux keeps this in nlk->groups and netlink_broadcast delivers
    /// only to sockets whose mask covers the destination group
    /// (netlink_lookup's subscription test). uevent monitors subscribe
    /// at bind() — sd-device-monitor binds sockaddr_nl.nl_groups =
    /// MONITOR_GROUP_KERNEL(1) for raw kernel events or
    /// MONITOR_GROUP_UDEV(2) for processed ones. Without the mask the
    /// udev-group forward would also land on udevd's kernel-group
    /// socket (a "libudev"-framed message on the raw-event path).
    pub groups: core::sync::atomic::AtomicU32,
    /// Receive queue of complete messages, each with its origin (one per
    /// recv).
    recv_queue: Spinlock<VecDeque<NlMsg>>,
    /// Closed flag (EOF for blocked receivers).
    closed: Spinlock<bool>,
    /// Per-socket coldboot-replay marker: the first bind that subscribes
    /// to the kernel-event group gets the synthesized device tree's
    /// "add" uevents pushed once (sysfs::coldboot_uevent_replay_into).
    coldboot_served: core::sync::atomic::AtomicBool,
    /// Wait queue for blocking recv.
    pub wait_queue: WaitQueueHead,
    /// Registry id of the socket's File (set when the descriptor is
    /// installed): the edge-triggered epoll re-arm below.
    epoll_fid: core::sync::atomic::AtomicU64,
    /// Stored socket options (SOL_SOCKET subset).
    pub options: Spinlock<SocketOptions>,
}

/// What a receiver is told of a queued message's origin — the reference's
/// NETLINK_CB(skb) that netlink_recvmsg reports: the sender's port id (0
/// for the kernel), the destination group as a bit mask (0 for a unicast
/// or an rtnetlink reply), and the sender's credentials. netlink_sendmsg
/// runs scm_send with forcecreds set, so a task's message always carries
/// that task's own; a kernel message carries zeros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NlOrigin {
    pub portid: u32,
    pub group: u32,
    pub cred: crate::net::unix::UnixCred,
}

impl NlOrigin {
    /// The origin of a kernel-originated message.
    pub const fn kernel(group: u32) -> Self {
        Self {
            portid: 0,
            group,
            cred: crate::net::unix::UnixCred { pid: 0, uid: 0, gid: 0 },
        }
    }

    /// The origin of a message the calling task sends from `sock`.
    fn sender(sock: &NetlinkSocket, group: u32) -> Self {
        Self {
            portid: sock.portid.load(core::sync::atomic::Ordering::Acquire),
            group,
            cred: crate::net::unix::current_unix_cred(),
        }
    }
}

/// One queued message and its origin.
struct NlMsg {
    data: Vec<u8>,
    origin: NlOrigin,
}

/// task_tgid_vnr(current): the port id a socket of the calling task is
/// given first. A thread's socket answers to the process, not to the
/// thread.
fn calling_tgid() -> u32 {
    crate::sched::current().map_or(0, |t| t.tgid())
}

// Sync commitment moved to the audited net edges file
// (net/unsafe.rs, 2026-11-27 consolidation), SAFETY note intact.

impl NetlinkSocket {
    pub fn new(protocol: i32) -> Self {
        Self {
            protocol,
            portid: core::sync::atomic::AtomicU32::new(calling_tgid()),
            bound: core::sync::atomic::AtomicBool::new(false),
            peer_portid: core::sync::atomic::AtomicU32::new(0),
            dst_group: core::sync::atomic::AtomicU32::new(0),
            groups: core::sync::atomic::AtomicU32::new(0),
            recv_queue: Spinlock::new(VecDeque::new()),
            closed: Spinlock::new(false),
            coldboot_served: core::sync::atomic::AtomicBool::new(false),
            wait_queue: WaitQueueHead::new(),
            epoll_fid: core::sync::atomic::AtomicU64::new(0),
            options: Spinlock::new(SocketOptions::new()),
        }
    }

    /// Bind the socket's File's registry id (netlink_socket_install).
    pub fn set_epoll_fid(&self, fid: u64) {
        self.epoll_fid.store(fid, core::sync::atomic::Ordering::Release);
    }

    /// Readiness rose (a message was queued): re-arm the edge-triggered
    /// epoll entries of this socket. The reference's delivery wakes the
    /// socket's sk_wq, where ep_poll_callback is queued; here the
    /// callers woke that queue first (epoll_notify_file_after_wake).
    pub fn notify_epoll(&self) {
        let fid = self.epoll_fid.load(core::sync::atomic::Ordering::Acquire);
        if fid != 0 {
            crate::fs::event_notify::epoll_notify_file_after_wake(fid);
        }
    }

    /// bind(2): adopt the sockaddr_nl multicast subscription mask
    /// (nlk->groups).
    pub fn bind_groups(&self, groups: u32) {
        self.groups
            .store(groups, core::sync::atomic::Ordering::Release);
    }

    /// W3: SO_RCVTIMEO as an absolute jiffies deadline.
    pub fn rcvtimeo_deadline(&self) -> Option<u64> {
        let us = self.options.lock().rcvtimeo_us;
        if us == 0 {
            return None;
        }
        Some(crate::drivers::timer::get_jiffies() + (us / 10_000).max(1))
    }

    fn recv_ready(&self) -> bool {
        !self.recv_queue.lock().is_empty() || *self.closed.lock()
    }

    /// Receive-queue depth (uevent hunt probe: correlates the epoll
    /// registration with the socket that holds the coldboot replay).
    pub fn recv_queue_len(&self) -> usize {
        self.recv_queue.lock().len()
    }

    fn push_response(&self, msg: Vec<u8>) {
        self.recv_queue.lock().push_back(NlMsg {
            data: msg,
            origin: NlOrigin::kernel(0),
        });
        self.wait_queue.wake_up_all();
        self.notify_epoll();
    }

    /// Kernel-originated unicast message (one recvmsg delivers it whole).
    ///
    /// Used by POSIX mqueue SIGEV_THREAD notification: Linux pushes a
    /// 32-byte message onto the helper's netlink socket
    /// (do_mq_notify -> netlink_unicast).
    pub fn push_kernel_message(&self, msg: Vec<u8>) {
        self.push_response(msg);
    }
}

/// One blocking wait round (same discipline as unix.rs / socket.rs).
fn netlink_wait_round(
    sock: &Arc<NetlinkSocket>,
    deadline: Option<u64>,
) -> Result<(), i32> {
    let current = match crate::sched::current() {
        Some(t) => t,
        None => return Err(-11),
    };
    sock.wait_queue.prepare_to_wait(current, false, true);

    if sock.recv_ready() {
        sock.wait_queue.finish_wait(current);
        crate::sched::dequeue_task(&*current);
        return Ok(());
    }
    if crate::signal::signal_pending() {
        sock.wait_queue.finish_wait(current);
        crate::sched::dequeue_task(&*current);
        return Err(-4); // EINTR
    }

    let timer_id = deadline
        .map(|dl| crate::timer::add_timer_wakeup(dl, crate::sched::get_current_pid()))
        .unwrap_or(0);
    if deadline.is_some() && timer_id == 0 {
        sock.wait_queue.finish_wait(current);
        crate::sched::dequeue_task(&*current);
        return Err(-12); // ENOMEM
    }

    crate::arch::cpu::restore_irq(true);
    crate::sched::schedule();

    if timer_id != 0 {
        crate::timer::del_timer(timer_id);
    }
    sock.wait_queue.finish_wait(current);

    if crate::signal::signal_pending() {
        return Err(-4);
    }
    if let Some(dl) = deadline {
        if crate::drivers::timer::get_jiffies() >= dl {
            return Err(-11);
        }
    }
    Ok(())
}

// ============================================================================
// Request processing (send side)
// ============================================================================

/// Execute one parsed netlink request message and queue its responses.
fn netlink_exec(sock: &Arc<NetlinkSocket>, msg: &[u8]) {
    if msg.len() < 16 {
        return;
    }
    let msg_len = u32::from_le_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
    let msg_len = msg_len.min(msg.len());
    let msg_type = u16::from_le_bytes([msg[4], msg[5]]);
    let flags = u16::from_le_bytes([msg[6], msg[7]]);
    let seq = u32::from_le_bytes([msg[8], msg[9], msg[10], msg[11]]);
    let _pid = u32::from_le_bytes([msg[12], msg[13], msg[14], msg[15]]);
    let payload = &msg[16..msg_len];
    let orig_hdr = &msg[..16];

    let ack_requested = flags & NLM_F_ACK != 0;
    // Every response below is a reply to this socket: the reference
    // addresses it with NETLINK_CB(in_skb).portid (the requester's port
    // id) — see nlmsg_push.
    let portid = sock.portid.load(core::sync::atomic::Ordering::Relaxed);

    if sock.protocol == NETLINK_GENERIC {
        genl_exec(sock, msg_type, payload, flags, portid, seq, orig_hdr);
        return;
    }

    // netlink_rcv_skb runs no handler for a control message (type below
    // NLMSG_MIN_TYPE) or for a message without NLM_F_REQUEST; both still
    // get an ACK when they asked for one.
    if msg_type < NLMSG_MIN_TYPE || flags & NLM_F_REQUEST == 0 {
        if ack_requested {
            sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
        }
        return;
    }

    match msg_type {
        RTM_GETLINK => {
            iface_init_locked();
            let ifindex = if payload.len() >= 16 {
                // ifinfomsg.ifi_index at offset 4 (family, pad, type)
                read_u32(&payload[4..8]).unwrap_or(0)
            } else {
                0
            };
            if flags & NLM_F_DUMP != 0 {
                let entries: Vec<(u32, &'static str)> = IFACES
                    .lock()
                    .iter()
                    .map(|i| (i.index, i.name))
                    .collect();
                for (index, name) in entries {
                    sock.push_response(build_link_msg(portid, seq, index, name, true));
                }
                sock.push_response(build_done_msg(portid, seq));
            } else if payload.len() < 16 {
                // rtnl_valid_getlink_req: the message must carry a whole
                // ifinfomsg.
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr)); // EINVAL
            } else {
                // rtnl_getlink: a nonzero ifi_index selects the device by
                // index, otherwise IFLA_IFNAME (NLA_STRING, data at most
                // IFNAMSIZ-1 bytes) selects it by name. Neither given is
                // EINVAL; a device that does not exist is ENODEV. `ip link
                // show eth0` and NetworkManager's link lookups come here
                // with ifi_index 0 and the name attribute.
                let mut want_name: Option<alloc::string::String> = None;
                let mut name_too_long = false;
                for_each_rtattr(&payload[16..], |t, d| {
                    if t == IFLA_IFNAME && !name_too_long {
                        if d.len() > IFNAMSIZ - 1 {
                            name_too_long = true;
                        } else {
                            let end = d.iter().position(|&b| b == 0).unwrap_or(d.len());
                            want_name =
                                Some(alloc::string::String::from_utf8_lossy(&d[..end]).into_owned());
                        }
                    }
                });
                let found = if name_too_long {
                    Err(-22) // EINVAL
                } else if ifindex != 0 {
                    IFACES
                        .lock()
                        .iter()
                        .find(|i| i.index == ifindex)
                        .map(|i| (i.index, i.name))
                        .ok_or(-19) // ENODEV
                } else if let Some(want) = want_name.as_deref() {
                    IFACES
                        .lock()
                        .iter()
                        .find(|i| i.name == want)
                        .map(|i| (i.index, i.name))
                        .ok_or(-19) // ENODEV
                } else {
                    Err(-22) // EINVAL
                };
                match found {
                    Ok((index, name)) => {
                        sock.push_response(build_link_msg(portid, seq, index, name, false));
                        if ack_requested {
                            sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                        }
                    }
                    Err(e) => sock.push_response(build_error_msg(portid, seq, e, orig_hdr)),
                }
            }
        }
        // RTM_SETLINK takes the same do_setlink() path as RTM_NEWLINK on
        // an existing device (rtnetlink.c: rtnl_setlink resolves
        // ifi_index and calls do_setlink; rtnl_newlink ends there for a
        // known index). systemd brings `lo` up with RTM_SETLINK
        // (loopback-setup.c start_loopback).
        RTM_NEWLINK | RTM_SETLINK => {
            // L3 wiring (sec-r1): rtnl_newlink checks
            // netlink_net_capable(CAP_NET_ADMIN) before any payload work.
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            // ifinfomsg: family, pad, type(u16), index(i32), flags(u32), change(u32)
            if payload.len() < 16 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr));
                return;
            }
            let ifindex = read_u32(&payload[4..8]).unwrap_or(0);
            let ifi_flags = read_u32(&payload[8..12]).unwrap_or(0);
            let ifi_change = read_u32(&payload[12..16]).unwrap_or(0);
            iface_init_locked();
            let known = IFACES.lock().iter().any(|i| i.index == ifindex);
            if !known {
                if msg_type == RTM_SETLINK {
                    // rtnl_setlink: __dev_get_by_index() miss.
                    sock.push_response(build_error_msg(portid, seq, -19, orig_hdr)); // ENODEV
                } else {
                    // Creating new links is out of scope for this round.
                    sock.push_response(build_error_msg(portid, seq, -95, orig_hdr)); // EOPNOTSUPP
                }
                return;
            }
            if ifi_change & IFF_UP != 0 {
                iface_set_up(ifindex, ifi_flags & IFF_UP != 0);
            }
            if ack_requested {
                sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
            }
        }
        RTM_DELLINK => {
            // L3 wiring (sec-r1): rtnl_dellink gate (EPERM precedes the
            // EOPNOTSUPP this port answers for link deletion).
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            sock.push_response(build_error_msg(portid, seq, -95, orig_hdr)); // EOPNOTSUPP
        }
        RTM_GETADDR => {
            iface_init_locked();
            let ifindex = if payload.len() >= 8 {
                read_u32(&payload[4..8]).unwrap_or(0)
            } else {
                0
            };
            if flags & NLM_F_DUMP != 0 {
                // inet_dump_ifaddr: a nonzero ifa_index limits the dump
                // to that device (`ip addr show dev eth0`).
                let entries: Vec<(u32, &'static str, Vec<(u32, u8)>)> = IFACES
                    .lock()
                    .iter()
                    .filter(|i| ifindex == 0 || i.index == ifindex)
                    .map(|i| (i.index, i.name, i.addrs.clone()))
                    .collect();
                for (index, name, addrs) in entries {
                    for (ip, prefix) in addrs {
                        sock.push_response(build_addr_msg(portid, seq, index, ip, prefix, name, true));
                    }
                }
                sock.push_response(build_done_msg(portid, seq));
            } else if payload.len() < 8 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr)); // EINVAL
            } else if ifindex == 0 {
                // inet_rtm_getaddr names the device by ifa_index; without
                // one there is no device to answer for.
                sock.push_response(build_error_msg(portid, seq, -19, orig_hdr)); // ENODEV
            } else {
                let found = IFACES
                    .lock()
                    .iter()
                    .find(|i| i.index == ifindex)
                    .map(|i| (i.name, i.addrs.clone()));
                match found {
                    Some((name, addrs)) => {
                        for (ip, prefix) in addrs {
                            sock.push_response(build_addr_msg(portid, seq, ifindex, ip, prefix, name, false));
                        }
                        if ack_requested {
                            sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                        }
                    }
                    None => sock.push_response(build_error_msg(portid, seq, -19, orig_hdr)),
                }
            }
        }
        RTM_NEWADDR => {
            // L3 wiring (sec-r1): rtnl_newaddr CAP_NET_ADMIN gate.
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            // ifaddrmsg: family, prefixlen, flags, scope, ifindex(u32)
            if payload.len() < 8 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr));
                return;
            }
            let prefix = payload[1];
            let ifindex = read_u32(&payload[4..8]).unwrap_or(0);
            let mut local: Option<u32> = None;
            for_each_rtattr(&payload[8..], |t, d| {
                if (t == IFA_LOCAL || t == IFA_ADDRESS) && d.len() >= 4 {
                    let be = [d[0], d[1], d[2], d[3]];
                    if t == IFA_LOCAL || local.is_none() {
                        local = Some(u32::from_be_bytes(be));
                    }
                }
            });
            match local {
                Some(ip) => {
                    if iface_set_addr(ifindex, ip, prefix) {
                        if ack_requested {
                            sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                        }
                    } else {
                        sock.push_response(build_error_msg(portid, seq, -19, orig_hdr));
                    }
                }
                None => sock.push_response(build_error_msg(portid, seq, -22, orig_hdr)),
            }
        }
        RTM_DELADDR => {
            // L3 wiring (sec-r1): rtnl_deladdr CAP_NET_ADMIN gate.
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            if payload.len() < 8 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr));
                return;
            }
            let ifindex = read_u32(&payload[4..8]).unwrap_or(0);
            iface_init_locked();
            let mut ifaces = IFACES.lock();
            if let Some(entry) = ifaces.iter_mut().find(|i| i.index == ifindex) {
                entry.addrs.clear();
                refresh_connected(entry);
                drop(ifaces);
                if ack_requested {
                    sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                }
            } else {
                drop(ifaces);
                sock.push_response(build_error_msg(portid, seq, -19, orig_hdr));
            }
        }
        RTM_GETROUTE => {
            let routes = crate::net::ipv4::route::route_dump();
            for route in &routes {
                sock.push_response(build_route_msg(portid, seq, route, true));
            }
            sock.push_response(build_done_msg(portid, seq));
        }
        RTM_NEWROUTE => {
            // L3 wiring (sec-r1): rtnl_newroute CAP_NET_ADMIN gate.
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            // rtmsg: family, dst_len, src_len, tos, table, proto, scope, type, flags(u32)
            if payload.len() < 12 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr));
                return;
            }
            let dst_len = payload[1] as u32;
            let mut dst = 0u32;
            let mut gw = 0u32;
            let mut oif = 0u32;
            for_each_rtattr(&payload[12..], |t, d| {
                match t {
                    RTA_DST => {
                        if d.len() >= 4 {
                            dst = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
                        }
                    }
                    RTA_GATEWAY => {
                        if d.len() >= 4 {
                            gw = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
                        }
                    }
                    RTA_OIF => {
                        if let Some(v) = read_u32(d) {
                            oif = v;
                        }
                    }
                    _ => {}
                }
            });
            let mask = if dst_len == 0 {
                0
            } else if dst_len >= 32 {
                0xFFFF_FFFF
            } else {
                (!0u32) << (32 - dst_len)
            };
            if crate::net::ipv4::route::route_add(dst, mask, gw, oif, 1500).is_ok() {
                if ack_requested {
                    sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                }
            } else {
                sock.push_response(build_error_msg(portid, seq, -12, orig_hdr)); // ENOMEM (table full)
            }
        }
        RTM_DELROUTE => {
            // L3 wiring (sec-r1): rtnl_delroute CAP_NET_ADMIN gate.
            if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
                sock.push_response(build_error_msg(portid, seq, -1, orig_hdr)); // EPERM
                return;
            }
            if payload.len() < 12 {
                sock.push_response(build_error_msg(portid, seq, -22, orig_hdr));
                return;
            }
            let dst_len = payload[1] as u32;
            let mut dst = 0u32;
            for_each_rtattr(&payload[12..], |t, d| {
                if t == RTA_DST && d.len() >= 4 {
                    dst = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
                }
            });
            let mask = if dst_len >= 32 {
                0xFFFF_FFFF
            } else {
                (!0u32) << (32 - dst_len.min(31))
            };
            let mask = if dst_len == 0 { 0 } else { mask };
            if crate::net::ipv4::route::route_remove(dst, mask) {
                if ack_requested {
                    sock.push_response(build_error_msg(portid, seq, 0, orig_hdr));
                }
            } else {
                sock.push_response(build_error_msg(portid, seq, -19, orig_hdr)); // ENODEV (no such route → ESRCH really)
            }
        }
        _ => {
            sock.push_response(build_error_msg(portid, seq, -95, orig_hdr)); // EOPNOTSUPP
        }
    }
}

/// One request on a NETLINK_GENERIC socket (genl_rcv_msg).
///
/// Only the family controller answers. No family is registered, so a
/// CTRL_CMD_GETFAMILY by name or by id gets the reference's ENOENT
/// (ctrl_getfamily: `res == NULL → -ENOENT`) and a dump ends with an
/// empty NLMSG_DONE. A command the controller does not carry is
/// EOPNOTSUPP (genl_get_cmd miss), and so is any other message type.
fn genl_exec(
    sock: &Arc<NetlinkSocket>,
    msg_type: u16,
    payload: &[u8],
    flags: u16,
    portid: u32,
    seq: u32,
    orig_hdr: &[u8],
) {
    if msg_type != GENL_ID_CTRL || payload.len() < GENL_HDRLEN {
        sock.push_response(build_error_msg(portid, seq, -95, orig_hdr)); // EOPNOTSUPP
        return;
    }
    let cmd = payload[0];
    if cmd != CTRL_CMD_GETFAMILY {
        sock.push_response(build_error_msg(portid, seq, -95, orig_hdr)); // EOPNOTSUPP
        return;
    }
    if flags & NLM_F_DUMP != 0 {
        sock.push_response(build_done_msg(portid, seq));
    } else {
        sock.push_response(build_error_msg(portid, seq, -2, orig_hdr)); // ENOENT
    }
}

/// sendmsg/sendto/write: parse a buffer of one or more netlink requests
/// and execute them (responses are queued for recv).
///
/// The walk is the reference `netlink_rcv_skb`: whole messages are taken
/// while at least a header remains, and a header shorter than
/// NLMSG_HDRLEN — or a message running past the end of the buffer —
/// stops the walk silently. The send itself succeeds either way: errors
/// about the content travel as NLMSG_ERROR replies, never as the send's
/// return value. Callers hand over their request struct whole, so the
/// last message is routinely followed by zero padding (iproute2
/// `rtnl_addrdump_req` sends the 152-byte struct holding a 24-byte
/// request); the old walk read that padding as the next header's
/// length and failed the send with EINVAL — `ip addr show` never got to
/// its dump.
pub fn netlink_send(sock: &Arc<NetlinkSocket>, buf: &[u8]) -> Result<usize, i32> {
    netlink_autobind(sock)?;
    let mut off = 0usize;
    while buf.len() - off >= 16 {
        let len = u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]) as usize;
        if len < 16 || len > buf.len() - off {
            break;
        }
        netlink_exec(sock, &buf[off..off + len]);
        off += ((len + 3) & !3).min(buf.len() - off);
    }
    Ok(buf.len())
}

// ============================================================================
// review F11: portid-routed unicast
// ============================================================================

/// (protocol, nl_pid) -> the socket bound at that port id (Weak: the
/// table must not keep closed sockets alive; dead entries are pruned on
/// every access — netlink tables hold at most a handful of sockets).
/// This is the netlink_table portid half of the reference
/// (netlink_insert / netlink_lookup / netlink_getsockbyportid).
static NETLINK_PORTID_TABLE: Spinlock<
    alloc::collections::BTreeMap<(i32, u32), Weak<NetlinkSocket>>,
> = Spinlock::new(alloc::collections::BTreeMap::new());

/// Register `sock` at (protocol, portid) — no collision check: the caller
/// (netlink_bind) has already verified the slot, and creation-time
/// registration only runs when the slot is free (two sockets created by
/// one task share the creating pid — the second simply stays unregistered
/// and keeps today's behavior instead of evicting the first).
fn portid_register(sock: &Arc<NetlinkSocket>, protocol: i32, portid: u32) {
    let mut t = NETLINK_PORTID_TABLE.lock();
    t.retain(|_, w| w.upgrade().is_some());
    t.insert((protocol, portid), Arc::downgrade(sock));
}

/// Drop the (protocol, portid) entry if it still points at `sock`.
fn portid_unregister(sock: &Arc<NetlinkSocket>, protocol: i32, portid: u32) {
    let mut t = NETLINK_PORTID_TABLE.lock();
    if let Some(w) = t.get(&(protocol, portid)) {
        if let Some(cur) = w.upgrade() {
            if Arc::ptr_eq(&cur, sock) {
                t.remove(&(protocol, portid));
            }
        }
    }
}

/// The live socket registered at (protocol, portid), if any.
fn portid_lookup(protocol: i32, portid: u32) -> Option<Arc<NetlinkSocket>> {
    let t = NETLINK_PORTID_TABLE.lock();
    t.get(&(protocol, portid)).and_then(|w| w.upgrade())
}

/// netlink_autobind (af_netlink.c): a socket that holds no port id of its
/// own is given one here and inserted into the port id table. The calling
/// task's pid comes first; when a live socket of the protocol already
/// holds it, the search goes through negative values, downward from
/// -4096, to the first free one. A socket that already holds an entry
/// (the creating-pid registration of a socket that is the only one of
/// its task) keeps it. Called from bind with nl_pid 0, and from the send
/// paths for a socket nobody has bound yet.
///
/// Until 2026-12-09 a socket whose creating pid was already taken stayed
/// unregistered and kept the same port id as the first socket of its
/// task. systemd-udevd creates and binds one monitor socket per worker
/// in the daemon and addresses each worker by the port id getsockname
/// reports: every one of them reported the daemon's pid, a unicast to it
/// found the first worker's monitor, and each event the daemon handed to
/// an idle worker was processed by another worker. The daemon waited for
/// the worker it had chosen, killed it at the event timeout, and told
/// the udev listeners the device had failed.
fn netlink_autobind(sock: &Arc<NetlinkSocket>) -> Result<(), i32> {
    let mut t = NETLINK_PORTID_TABLE.lock();
    t.retain(|_, w| w.upgrade().is_some());
    let held = |portid: u32| t.contains_key(&(sock.protocol, portid));
    if sock.bound.load(core::sync::atomic::Ordering::Acquire) {
        return Ok(());
    }
    let mut portid = calling_tgid();
    let mut rover: i64 = -4096;
    loop {
        if portid != 0 && !held(portid) {
            break;
        }
        // rover walks [i32::MIN, -4096]; past its end every port id is taken.
        if rover < i64::from(i32::MIN) {
            return Err(-98); // EADDRINUSE
        }
        portid = rover as u32;
        rover -= 1;
    }
    t.insert((sock.protocol, portid), Arc::downgrade(sock));
    drop(t);
    sock.portid.store(portid, core::sync::atomic::Ordering::Release);
    sock.bound.store(true, core::sync::atomic::Ordering::Release);
    Ok(())
}

/// bind(2) with a destination nl_pid: adopt it into the socket (Linux
/// netlink_bind -> netlink_insert), refusing a port id another LIVE
/// socket of the same protocol already holds (EADDRINUSE, the man 7
/// netlink collision contract). pid=0 keeps the kernel-assigned id.
pub fn netlink_bind(
    sock: &Arc<NetlinkSocket>,
    nl_pid: u32,
    groups: u32,
) -> Result<(), i32> {
    sock.bind_groups(groups);
    // A KOBJECT_UEVENT listener subscribing to the kernel-event group:
    // push the synthesized device tree's "add" uevents into THIS socket
    // once (per-monitor coldboot — see sysfs::coldboot_uevent_replay_into
    // for the ordering hole this closes and why it is per-socket).
    if sock.protocol == NETLINK_KOBJECT_UEVENT
        && groups & 1 != 0
        && !sock.coldboot_served.swap(true, core::sync::atomic::Ordering::AcqRel)
    {
        crate::fs::sysfs::coldboot_uevent_replay_into(sock);
    }
    if nl_pid != 0 {
        let old = sock.portid.load(core::sync::atomic::Ordering::Relaxed);
        if nl_pid != old {
            if let Some(other) = portid_lookup(sock.protocol, nl_pid) {
                if !Arc::ptr_eq(&other, sock) {
                    return Err(-98); // EADDRINUSE
                }
            }
            portid_unregister(sock, sock.protocol, old);
            sock.portid.store(nl_pid, core::sync::atomic::Ordering::Release);
            portid_register(sock, sock.protocol, nl_pid);
        } else {
            // Re-bind of the current id: make sure the registration
            // exists (idempotent).
            portid_register(sock, sock.protocol, nl_pid);
        }
        sock.bound.store(true, core::sync::atomic::Ordering::Release);
    } else {
        // bind with nl_pid 0 is the reference's netlink_autobind.
        netlink_autobind(sock)?;
    }
    Ok(())
}

/// User-to-user UNICAST: a sendmsg addressed to sockaddr_nl{nl_pid = P}
/// delivers the buffer verbatim to the socket bound at P (one recvmsg
/// per message — same contract as the multicast fanout). A dead or
/// never-bound port id is ECONNREFUSED, matching the reference
/// netlink_getsockbyportid miss in netlink_unicast.
pub fn netlink_send_unicast(
    sock: &Arc<NetlinkSocket>,
    buf: &[u8],
    dst_portid: u32,
) -> Result<usize, i32> {
    netlink_autobind(sock)?;
    let dst = match portid_lookup(sock.protocol, dst_portid) {
        Some(d) => d,
        None => return Err(-111), // ECONNREFUSED
    };
    // Self-unicast is legal (the reference delivers to the sender's own
    // queue too).
    dst.recv_queue.lock().push_back(NlMsg {
        data: buf.to_vec(),
        origin: NlOrigin::sender(sock, 0),
    });
    dst.wait_queue.wake_up_all();
    dst.notify_epoll();
    Ok(buf.len())
}

/// recvmsg/recvfrom/read: pop exactly one response message (blocking
/// per `nonblock`/`deadline`).
///
/// `peek` (MSG_PEEK): look at the FRONT message WITHOUT consuming it.
/// `report_full` (MSG_TRUNC): the RETURN value is the full datagram
/// size even when `buf` was shorter — Linux datagram recvmsg returns
/// skb->len under MSG_TRUNC (the "how big is the next datagram" probe:
/// systemd's next_datagram_size_fd() peeks with a zero-length iov and
/// sizes its buffer from the return; sd-device-monitor runs that probe
/// before EVERY receive). Without peek the probe CONSUMED each uevent
/// and reported 0 — "Invalid message length (0), ignoring message."
/// on every coldboot-replay add, udev db empty, dev-ttyS0.device dead.
/// The returned usize is the number of bytes actually written to
/// `buf`; callers needing the reported length use `min(ret, buf.len())`
/// scatter discipline or the tuple below.
pub fn netlink_recv(
    sock: &Arc<NetlinkSocket>,
    buf: &mut [u8],
    nonblock: bool,
    deadline: Option<u64>,
) -> Result<usize, i32> {
    netlink_recv_ext(sock, buf, nonblock, deadline, false, false).map(|(copied, _, _, _)| copied)
}

/// Extended receive with MSG_PEEK/MSG_TRUNC semantics; returns
/// (bytes_copied_into_buf, datagram_length, reported_length) — the
/// datagram length is the raw skb->len (the caller derives MSG_TRUNC
/// from it), the reported length is skb->len only under MSG_TRUNC.
pub fn netlink_recv_ext(
    sock: &Arc<NetlinkSocket>,
    buf: &mut [u8],
    nonblock: bool,
    deadline: Option<u64>,
    peek: bool,
    report_full: bool,
) -> Result<(usize, usize, usize, NlOrigin), i32> {
    loop {
        // MSG_PEEK: clone the front without popping; normal receive pops.
        // The queue lock is dropped before the copy (guard scoped).
        let front = {
            let mut q = sock.recv_queue.lock();
            if peek {
                q.front().map(|m| (m.data.clone(), m.origin))
            } else {
                q.pop_front().map(|m| (m.data, m.origin))
            }
        };
        if let Some((msg, origin)) = front {
            let copied = msg.len().min(buf.len());
            buf[..copied].copy_from_slice(&msg[..copied]);
            let reported = if report_full { msg.len() } else { copied };
            return Ok((copied, msg.len(), reported, origin));
        }
        if *sock.closed.lock() {
            return Ok((0, 0, 0, NlOrigin::kernel(0))); // EOF
        }
        if nonblock {
            return Err(-11); // EAGAIN
        }
        netlink_wait_round(sock, deadline)?;
    }
}

/// MSG_PEEK face of the receive queue: the front datagram's length
/// WITHOUT dequeuing it — the reference's skb_recv_datagram(MSG_PEEK)
/// (netlink_recvmsg). sd-netlink's datagram size probe
/// `recv(fd, NULL, 0, MSG_PEEK|MSG_TRUNC)` lands here; the caller
/// reports this length under MSG_TRUNC. Blocking/EAGAIN semantics
/// match netlink_recv (waits for the first datagram per `nonblock`/
/// `deadline`).
pub fn netlink_peek_len(
    sock: &Arc<NetlinkSocket>,
    nonblock: bool,
    deadline: Option<u64>,
) -> Result<usize, i32> {
    loop {
        // Front-message length under the queue lock (peek, not pop).
        if let Some(n) = sock.recv_queue.lock().front().map(|m| m.data.len()) {
            return Ok(n);
        }
        if *sock.closed.lock() {
            return Ok(0); // EOF
        }
        if nonblock {
            return Err(-11); // EAGAIN
        }
        netlink_wait_round(sock, deadline)?;
    }
}

/// close(): mark EOF and wake blocked receivers.
pub fn netlink_close(sock: &Arc<NetlinkSocket>) {
    // review F11: drop the portid registration (the Weak would prune it
    // too; doing it here keeps the table exact for collision checks).
    portid_unregister(
        sock,
        sock.protocol,
        sock.portid.load(core::sync::atomic::Ordering::Relaxed),
    );
    *sock.closed.lock() = true;
    sock.wait_queue.wake_up_all();
}

// ============================================================================
// NETLINK_KOBJECT_UEVENT (U1a)
// ============================================================================

/// Live uevent listener sockets (Weak: close drops them silently).
static UEVENT_LISTENERS: Spinlock<Vec<Weak<NetlinkSocket>>> = Spinlock::new(Vec::new());

/// Broadcast a kernel-originated uevent payload to every listener socket
/// SUBSCRIBED to the kernel event group (bit 0 of the bind-time mask).
///
/// Reference netlink_broadcast delivers only to sockets whose nl_groups
/// subscription covers the destination group; kernel uevents go to group
/// 1 (sd-device-monitor's MONITOR_GROUP_KERNEL). netlink_multicast_send
/// already filtered on this mask (gdmr23) — the kernel-side fanout did
/// not, so raw kernel-framed events also landed on group-2 (udev) monito-
/// sockets, which must only ever see the daemon's processed forward. A
/// socket that bound with nl_groups=0 receives nothing, exactly like the
/// un-subscribed socket in the reference.
///
/// The payload is pushed verbatim onto each socket's receive queue (one
/// recvmsg per message, matching the rtnetlink one-message-per-call ABI);
/// no nlmsghdr is prepended, exactly like the reference
/// kobject_uevent_net_broadcast().
pub fn uevent_broadcast(payload: &[u8]) {
    /// Kernel uevents are multicast to group 1 (MONITOR_GROUP_KERNEL).
    const UEVENT_GROUP_MASK: u32 = 1;
    let mut listeners = UEVENT_LISTENERS.lock();
    listeners.retain(|weak| match weak.upgrade() {
        Some(sock) => {
            if sock.groups.load(core::sync::atomic::Ordering::Acquire) & UEVENT_GROUP_MASK != 0 {
                sock.recv_queue.lock().push_back(NlMsg {
                    data: payload.to_vec(),
                    origin: NlOrigin::kernel(UEVENT_GROUP_MASK),
                });
                sock.wait_queue.wake_up_all();
                sock.notify_epoll();
            }
            true
        }
        None => false, // socket closed — drop the listener
    });
}

/// Push a kernel-originated uevent payload into ONE monitor socket (the
/// coldboot replay's delivery side — same queue semantics as
/// uevent_broadcast, single destination).
pub fn uevent_push_direct(sock: &Arc<NetlinkSocket>, payload: &[u8]) {
    sock.recv_queue.lock().push_back(NlMsg {
        data: payload.to_vec(),
        origin: NlOrigin::kernel(1),
    });
    sock.wait_queue.wake_up_all();
    sock.notify_epoll();
}

/// Userspace MULTICAST send — the monitor protocol's transmit half.
///
/// A sender addressing a nonzero nl_groups destination (systemd's
/// device_monitor_send_device(): iov = "libudev" monitor header +
/// property NULstr, destination sockaddr_nl{nl_pid=0,
/// nl_groups=MONITOR_GROUP_UDEV}) re-broadcasts a PROCESSED device to
/// every socket SUBSCRIBED to that group (Linux netlink_broadcast →
/// netlink_lookup filters on nlk->groups; the bind-time mask is stored
/// in NetlinkSocket::groups). The payload carries no nlmsghdr — it is
/// pushed verbatim like uevent_broadcast, and must never reach
/// netlink_send's rtnetlink request parser (the "libu" prefix reads as
/// a huge bogus nlmsg_len → EINVAL — gdmr22: udevd's "Failed to send
/// device to netlink monitor: Invalid argument", so logind's monitor
/// never saw a tagged card0). Linux's netlink_broadcast does not
/// deliver a multicast back to the sending socket — Arc identity skips
/// it here.
pub fn netlink_multicast_send(sender: &Arc<NetlinkSocket>, payload: &[u8], groups: u32) -> usize {
    if netlink_autobind(sender).is_err() {
        return 0;
    }
    let origin = NlOrigin::sender(sender, groups);
    let mut listeners = UEVENT_LISTENERS.lock();
    let mut delivered = 0usize;
    listeners.retain(|weak| match weak.upgrade() {
        Some(sock) => {
            if !Arc::ptr_eq(&sock, sender)
                && sock.groups.load(core::sync::atomic::Ordering::Acquire) & groups != 0
            {
                sock.recv_queue.lock().push_back(NlMsg {
                    data: payload.to_vec(),
                    origin,
                });
                sock.wait_queue.wake_up_all();
                sock.notify_epoll();
                delivered += 1;
            }
            true
        }
        None => false, // socket closed — drop the listener
    });
    delivered
}

// ============================================================================
// File operations
// ============================================================================

/// Recover a strong Arc<NetlinkSocket> from a File's private_data
/// (the shared net-family edge, INV-NETARC-1; the caller has
/// identity-checked the File against NETLINK_OPS).
fn netlink_of_file(file: &File) -> Option<Arc<NetlinkSocket>> {
    crate::net::file_arc::<NetlinkSocket>(file)
}

/// Register `task` on the netlink socket's wait queue (the sock's own
/// wake arm: every enqueue/delivery path in this file wakes
/// wait_queue). Without this registration every poll()/epoll_wait()
/// that watches a netlink fd (systemd-logind's udev monitor socket is
/// exactly one) took the NotWired path — the round unwound ALL its
/// queue registrations and fell back to the unregistered 10 ms slice,
/// whose one consumed wake parks the watcher forever (the logind
/// freeze recurrence on ubx124: logind's watch set had narrowed to
/// {netlink, unix-bus, timerfd}, the netlink leg forced NotWired every
/// round, ep.wq waiters=0 at the freeze, both wake legs no-op'd
/// silently).
pub(crate) fn netlink_poll_wait(file: &File, task: *mut crate::process::task::Task) -> bool {
    // SAFETY: the dispatcher identity-checked the File against
    // NETLINK_OPS; private_data was installed by netlink_socket_install
    // and stays valid while the File exists (INV-NETARC-1).
    let socket = match netlink_of_file(file) {
        Some(v) => v,
        None => return false,
    };
    socket
        .wait_queue
        .add(crate::process::wait::WaitQueueEntry::new(task, false));
    true
}

/// Remove a registration added by netlink_poll_wait.
pub(crate) fn netlink_poll_unwait(file: &File, task: *mut crate::process::task::Task) {
    // SAFETY: same contract as netlink_poll_wait.
    if let Some(socket) = netlink_of_file(file) {
        socket.wait_queue.remove(task);
    }
}

fn netlink_file_read(file: &File, buf: &mut [u8]) -> isize {
    // SAFETY: ops identity was verified — created by netlink_socket_install.
    let socket = match netlink_of_file(file) {
        Some(s) => s,
        None => return -9,
    };
    let nonblock = (file.flags().bits() & FileFlags::O_NONBLOCK) != 0;
    let deadline = socket.rcvtimeo_deadline();
    match netlink_recv(&socket, buf, nonblock, deadline) {
        Ok(n) => n as isize,
        Err(e) => e as isize,
    }
}

fn netlink_file_write(file: &File, buf: &[u8]) -> isize {
    // SAFETY: ops identity was verified (see netlink_file_read).
    let socket = match netlink_of_file(file) {
        Some(s) => s,
        None => return -9,
    };
    match netlink_send(&socket, buf) {
        Ok(n) => n as isize,
        Err(e) => e as isize,
    }
}

fn netlink_file_close(file: &File) -> i32 {
    // INV-NETARC-1: recover the stored Arc, run close, drop the ref.
    if let Some(socket) = crate::net::file_arc::<NetlinkSocket>(file) {
        netlink_close(&socket);
        // consume the extra ref and clear the slot
        drop(socket);
        crate::net::take_file_arc::<NetlinkSocket>(file);
    }
    0
}

fn netlink_file_poll(file: &File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    // SAFETY: ops identity was verified (see netlink_file_read).
    let socket = match netlink_of_file(file) {
        Some(s) => s,
        None => return POLLERR,
    };
    let mut ready = 0u16;
    if events & POLLIN != 0 && socket.recv_ready() {
        ready |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0 {
        ready |= POLLOUT | POLLWRNORM; // requests execute immediately
    }
    ready
}

/// AF_NETLINK socket file operations.
pub static NETLINK_OPS: FileOps = FileOps::builder()
    .read(netlink_file_read)
    .write(netlink_file_write)
    .close(netlink_file_close)
    .poll(netlink_file_poll)
    .splice(false, true)
    .build();

// ============================================================================
// Socket creation / fd plumbing
// ============================================================================

fn netlink_socket_install(
    socket: &Arc<NetlinkSocket>,
    nonblock: bool,
    cloexec: bool,
) -> Result<usize, i32> {
    let flags = FileFlags::O_RDWR | if nonblock { FileFlags::O_NONBLOCK } else { 0 };
    let file = Arc::new(File::new(FileFlags::new(flags)));
    file.set_ops(&NETLINK_OPS);
    file.set_private_data(Arc::into_raw(socket.clone()) as *mut u8);
    socket.set_epoll_fid(file.file_id);

    let fdtable = match crate::sched::get_current_fdtable() {
        Some(t) => t,
        None => {
            unwind_netlink_file(&file);
            return Err(-9);
        }
    };
    let fd = match fdtable.alloc_fd() {
        Some(f) => f,
        None => {
            unwind_netlink_file(&file);
            return Err(-24);
        }
    };
    if fdtable.install_fd(fd, file.clone()).is_err() {
        unwind_netlink_file(&file);
        return Err(-24);
    }
    if cloexec {
        fdtable.set_fd_cloexec(fd, true);
    }
    Ok(fd)
}

fn unwind_netlink_file(file: &Arc<File>) {
    // The slot holds the sole Arc reference (create failed before the
    // fd was published): take and drop it.
    crate::net::take_file_arc::<NetlinkSocket>(file);
}

/// socket(AF_NETLINK, type, protocol) — entry from sys_socket_create.
pub fn netlink_socket_create(type_: i32, protocol: i32) -> Result<usize, i32> {
    const KNOWN_TYPE_FLAGS: i32 = SOCK_NONBLOCK_FLAG | SOCK_CLOEXEC_FLAG;
    if type_ & !(SOCK_TYPE_MASK | KNOWN_TYPE_FLAGS) != 0 {
        return Err(-22); // EINVAL
    }
    match type_ & SOCK_TYPE_MASK {
        SOCK_RAW | crate::net::socket::SOCK_DGRAM => {}
        _ => return Err(-94), // ESOCKTNOSUPPORT
    }
    if protocol != NETLINK_ROUTE && protocol != NETLINK_KOBJECT_UEVENT && protocol != NETLINK_GENERIC
    {
        return Err(-93); // EPROTONOSUPPORT
    }
    let nonblock = (type_ & SOCK_NONBLOCK_FLAG) != 0;
    let cloexec = (type_ & SOCK_CLOEXEC_FLAG) != 0;
    let socket = Arc::new(NetlinkSocket::new(protocol));
    let fd = netlink_socket_install(&socket, nonblock, cloexec)?;
    // U1a: uevent sockets are broadcast receivers — track them so
    // uevent_broadcast() can fan kernel uevents out to udev.
    if protocol == NETLINK_KOBJECT_UEVENT {
        UEVENT_LISTENERS.lock().push(Arc::downgrade(&socket));
    }
    // review F11: register for portid-routed unicast when the
    // creating-pid key is free (a second socket from the same task
    // stays unregistered — see portid_register).
    {
        let pid = socket
            .portid
            .load(core::sync::atomic::Ordering::Relaxed);
        let mut t = NETLINK_PORTID_TABLE.lock();
        t.retain(|_, w| w.upgrade().is_some());
        if !t.contains_key(&(protocol, pid)) {
            t.insert((protocol, pid), Arc::downgrade(&socket));
            socket.bound.store(true, core::sync::atomic::Ordering::Release);
        }
    }
    Ok(fd)
}

/// Resolve a process fd to its NetlinkSocket (identity-checked).
pub fn netlink_socket_from_fd(fd: usize) -> Option<Arc<NetlinkSocket>> {
    let fdtable = crate::sched::get_current_fdtable()?;
    let file = fdtable.get_file(fd)?;
    {
        let ops = file.get_ops();
        match ops {
            Some(ops) if core::ptr::eq(ops, &NETLINK_OPS) => {}
            _ => return None,
        }
    }
    // SAFETY: ops identity confirmed; private_data is a leaked Arc.
    netlink_of_file(&file)
}

/// (NetlinkSocket, file O_NONBLOCK) for a fd.
pub fn netlink_file_of(fd: usize) -> Option<(Arc<NetlinkSocket>, bool)> {
    let fdtable = crate::sched::get_current_fdtable()?;
    let file = fdtable.get_file(fd)?;
    netlink_file_of_file(&file)
}

/// Leg-52 lever A: fd resolved once by the classification ladder head;
/// see unix_file_of_file for the amplification note.
pub fn netlink_file_of_file(file: &Arc<File>) -> Option<(Arc<NetlinkSocket>, bool)> {
    {
        let ops = file.get_ops();
        match ops {
            Some(ops) if core::ptr::eq(ops, &NETLINK_OPS) => {}
            _ => return None,
        }
    }
    let nonblock = (file.flags().bits() & FileFlags::O_NONBLOCK) != 0;
    // SAFETY: ops identity confirmed above.
    let socket = netlink_of_file(file)?;
    Some((socket, nonblock))
}

/// FIONREAD/SIOCINQ: the size of the FIRST queued datagram (Linux
/// netlink SIOCINQ reports the front skb's length — datagram sockets
/// answer per-message, not the summed byte count). sd-device-monitor's
/// next_datagram_size_fd falls back to this when recv(NULL,0) probing
/// is refused.
pub fn netlink_fionread(sock: &Arc<NetlinkSocket>) -> usize {
    sock.recv_queue.lock().front().map(|m| m.data.len()).unwrap_or(0)
}

/// Write a sockaddr_nl { AF_NETLINK, pid=portid, groups=0 } to user
/// (getsockname on a bound netlink socket).
/// Contract: addr_ptr/addrlen_ptr access_ok-validated for 12/4 bytes.
pub fn put_sockaddr_nl_bound(addr_ptr: *mut u8, addrlen_ptr: *mut u32, portid: u32) {
    put_sockaddr_nl_bound_groups(addr_ptr, addrlen_ptr, portid, 0);
}

/// Write a full sockaddr_nl { AF_NETLINK, pid=portid, groups=groups }.
/// review F6: move_addr_to_user discipline — the copy is clamped to the
/// CALLER's buffer length (the *addrlen value read here) while the stored
/// length is the full 12-byte kernel size; the old form wrote all 12
/// bytes unconditionally, clobbering whatever followed a short caller
/// object.
/// Contract: addr_ptr/addrlen_ptr access_ok-validated for 12/4 bytes;
/// the typed family is the exception-table copy path.
pub fn put_sockaddr_nl_bound_groups(
    addr_ptr: *mut u8,
    addrlen_ptr: *mut u32,
    portid: u32,
    groups: u32,
) {
    use crate::arch::uaccess_safe as ua;
    use crate::arch::uaccess::access_ok;
    let mut buf = [0u8; SOCKADDR_NL_LEN];
    buf[0] = AF_NETLINK as u8;
    buf[4..8].copy_from_slice(&portid.to_le_bytes());
    buf[8..12].copy_from_slice(&groups.to_le_bytes());
    // review F6: clamp to the caller's object (a faulting length read
    // falls back to the full write; the write_user below reports it).
    let copy_len = ua::read_user::<u32>(addrlen_ptr as usize)
        .map(|v| (v as usize).min(SOCKADDR_NL_LEN))
        .unwrap_or(SOCKADDR_NL_LEN);
    let _ = ua::copy_out(addr_ptr as usize, &buf[..copy_len]);
    let _ = ua::write_user(addrlen_ptr as usize, SOCKADDR_NL_LEN as u32);
}

// ============================================================================
// Interface management ioctls (SIOCGIFCONF family)
// ============================================================================

/// SIOCGIFCONF (0x8912)
const SIOCGIFCONF: u32 = 0x8912;
/// SIOCGIFFLAGS (0x8913)
const SIOCGIFFLAGS: u32 = 0x8913;
/// SIOCSIFFLAGS (0x8914)
const SIOCSIFFLAGS: u32 = 0x8914;
/// SIOCGIFADDR (0x8915)
const SIOCGIFADDR: u32 = 0x8915;
/// SIOCSIFADDR (0x8916)
const SIOCSIFADDR: u32 = 0x8916;
/// SIOCGIFDSTADDR (0x8917)
const SIOCGIFDSTADDR: u32 = 0x8917;
/// SIOCSIFDSTADDR (0x8918)
const SIOCSIFDSTADDR: u32 = 0x8918;
/// SIOCGIFBRDADDR (0x8919)
const SIOCGIFBRDADDR: u32 = 0x8919;
/// SIOCSIFBRDADDR (0x891a)
const SIOCSIFBRDADDR: u32 = 0x891A;
/// SIOCGIFNETMASK (0x891b)
const SIOCGIFNETMASK: u32 = 0x891B;
/// SIOCSIFNETMASK (0x891c)
const SIOCSIFNETMASK: u32 = 0x891C;
/// SIOCGIFMETRIC (0x891d)
const SIOCGIFMETRIC: u32 = 0x891D;
/// SIOCSIFMETRIC (0x891e)
const SIOCSIFMETRIC: u32 = 0x891E;
/// SIOCGIFMTU (0x8921)
const SIOCGIFMTU: u32 = 0x8921;
/// SIOCGIFHWADDR (0x8927)
const SIOCGIFHWADDR: u32 = 0x8927;
/// SIOCGIFINDEX (0x8933)
const SIOCGIFINDEX: u32 = 0x8933;
/// SIOCGIFNAME (0x8910)
const SIOCGIFNAME: u32 = 0x8910;
/// SIOCDIFADDR (0x8936) — ifconfig `del`
const SIOCDIFADDR: u32 = 0x8936;
/// SIOCGIFTXQLEN (0x8942)
const SIOCGIFTXQLEN: u32 = 0x8942;
/// SIOCSIFTXQLEN (0x8943)
const SIOCSIFTXQLEN: u32 = 0x8943;
/// SIOCGIFMAP (0x8970)
const SIOCGIFMAP: u32 = 0x8970;
/// SIOCSIFMAP (0x8971)
const SIOCSIFMAP: u32 = 0x8971;
/// SIOCADDRT (0x890b) — rtentry-based route add (busybox/net-tools route)
const SIOCADDRT: u32 = 0x890B;
/// SIOCDELRT (0x890c)
const SIOCDELRT: u32 = 0x890C;

/// sizeof(struct ifreq) on 64-bit Linux/musl (name[16] + 24-byte union).
pub(crate) const IFREQ_SIZE: usize = 40;
/// sizeof(struct rtentry) on LP64 (see net_if_ioctl's SIOCADDRT comment).
const RTENTRY_SIZE: usize = 112;

/// Is this request one of the interface-management ioctls we handle?
pub fn is_if_ioctl(request: u32) -> bool {
    matches!(
        request,
        SIOCGIFCONF
            | SIOCGIFFLAGS
            | SIOCSIFFLAGS
            | SIOCGIFADDR
            | SIOCSIFADDR
            | SIOCGIFDSTADDR
            | SIOCSIFDSTADDR
            | SIOCGIFBRDADDR
            | SIOCSIFBRDADDR
            | SIOCGIFNETMASK
            | SIOCSIFNETMASK
            | SIOCGIFMETRIC
            | SIOCSIFMETRIC
            | SIOCGIFMTU
            | SIOCGIFHWADDR
            | SIOCGIFINDEX
            | SIOCGIFNAME
            | SIOCDIFADDR
            | SIOCGIFTXQLEN
            | SIOCSIFTXQLEN
            | SIOCGIFMAP
            | SIOCSIFMAP
            | SIOCADDRT
            | SIOCDELRT
    )
}

/// Is this one of the interface-MUTATING ioctls? The reference kernel
/// gates every one of these behind CAP_NET_ADMIN (dev_ioctl /
/// devinet_ioctl / ip_rt_ioctl): EPERM for unprivileged callers, checked
/// after the request struct is copied in but before the device lookup
/// (EPERM wins over ENODEV).
pub fn is_if_write_ioctl(request: u32) -> bool {
    matches!(
        request,
        SIOCSIFFLAGS
            | SIOCSIFADDR
            | SIOCSIFDSTADDR
            | SIOCSIFBRDADDR
            | SIOCSIFNETMASK
            | SIOCSIFMETRIC
            | SIOCDIFADDR
            | SIOCSIFTXQLEN
            | SIOCSIFMAP
            | SIOCADDRT
            | SIOCDELRT
    )
}

/// Interface-management ioctl dispatcher. `arg` is the user pointer to an
/// ifreq (or an ifconf for SIOCGIFCONF). Returns 0 or a negative errno.
pub fn net_if_ioctl(request: u32, arg: usize) -> i64 {
    use crate::arch::uaccess_safe as ua;
    use crate::arch::uaccess::access_ok;

    if arg == 0 {
        // Linux dev_ioctl: a NULL user buffer for an interface request is
        // EFAULT, not EINVAL (LTP sockioctl01 "invalid option buffer").
        return -(constants::EFAULT as i64);
    }

    // ---- rtentry-based route ioctls (busybox/net-tools `route`) ----
    // struct rtentry (LP64):
    //   unsigned long rt_pad1;       // +0
    //   struct sockaddr rt_dst;      // +8
    //   struct sockaddr rt_gateway;  // +24
    //   struct sockaddr rt_genmask;  // +40
    //   unsigned short rt_flags;     // +56
    //   short rt_pad2;               // +58
    //   unsigned long rt_pad3;       // +60
    //   void *rt_pad4;               // +68
    //   short rt_metric;             // +76
    //   char *rt_dev;                // +80 (user pointer to ifname)
    //   unsigned long rt_mtu;        // +88
    //   unsigned long rt_window;     // +96
    //   unsigned short rt_irtt;      // +104
    if request == SIOCADDRT || request == SIOCDELRT {
        if !access_ok(arg, RTENTRY_SIZE) {
            return -(constants::EFAULT as i64);
        }
        let mut rt = [0u8; RTENTRY_SIZE];
        // SAFETY: access_ok(RTENTRY_SIZE) validated; exception-table copy.
        if ua::copy_in(&mut rt, arg) != 0 {
            return -(constants::EFAULT as i64);
        }
        // L3 wiring (sec-r1): ip_rt_ioctl checks CAP_NET_ADMIN after the
        // rtentry copy and before any route-table mutation. Boot-time
        // configuration (ifconfig/route as root) is unaffected: root
        // holds the full effective set.
        if !crate::security::capable(crate::security::CAP_NET_ADMIN) {
            return -(constants::EPERM as i64);
        }
        // sockaddr IPv4 payload: family(2B) at +0, address at +4 (BE).
        let sa_ip = |off: usize| -> Option<u32> {
            if off + 8 > RTENTRY_SIZE {
                return None;
            }
            Some(u32::from_be_bytes([rt[off + 4], rt[off + 5], rt[off + 6], rt[off + 7]]))
        };
        let dst = sa_ip(8).unwrap_or(0);
        let gateway = sa_ip(24).unwrap_or(0);
        let genmask = sa_ip(40).unwrap_or(0);
        let flags = u16::from_le_bytes([rt[56], rt[57]]);
        const RTF_HOST_FLAG: u16 = 0x0004;
        const RTF_GATEWAY_FLAG: u16 = 0x0002;

        // Output device: rt_dev names it (user pointer); default eth0.
        let mut oif = ETH0_INDEX;
        // SAFETY: checked via get_user below before any dereference.
        let dev_ptr = ua::read_user::<usize>(arg + 80).unwrap_or(0);
        if dev_ptr != 0 {
            let mut buf = [0u8; 16];
            match crate::arch::uaccess::strncpy_from_user(
                dev_ptr as *const u8,
                15,
                &mut buf,
            ) {
                Ok(bytes) => {
                    if let Ok(name) = core::str::from_utf8(bytes) {
                        if name == "lo" {
                            oif = LO_INDEX;
                        }
                    }
                }
                Err(_) => {}
            }
        }

        let mask = if flags & RTF_HOST_FLAG != 0 {
            0xFFFF_FFFF
        } else if genmask == 0xFFFF_FFFF {
            0xFFFF_FFFF
        } else {
            genmask
        };
        let gateway = if flags & RTF_GATEWAY_FLAG != 0 { gateway } else { 0 };

        if request == SIOCADDRT {
            return match crate::net::ipv4::route::route_add(dst, mask, gateway, oif, 1500) {
                Ok(()) => 0,
                Err(()) => -(constants::ENOMEM as i64),
            };
        } else if crate::net::ipv4::route::route_remove(dst, mask) {
            return 0;
        } else {
            return -(constants::ESRCH as i64);
        }
    }

    if request == SIOCGIFCONF {
        // struct ifconf { int len; pad; struct ifreq *ifc_req; }
        if !access_ok(arg, 16) {
            return -(constants::EFAULT as i64);
        }
        // SAFETY: access_ok(16) validated the range; exception-table copy.
        let len = ua::read_user::<i32>(arg).unwrap_or(0);
        // struct ifconf on 64-bit: { int len; pad(4); struct ifreq *req; }
        let req_ptr = ua::read_user::<usize>(arg + 8).unwrap_or(0);
        if len < 0 {
            return -(constants::EINVAL as i64);
        }
        if len == 0 || req_ptr == 0 {
            // len 0: report required size.
            let _ = ua::write_user(arg as usize, 2 * IFREQ_SIZE as i32);
            return 0;
        }
        let count = (len as usize / IFREQ_SIZE).min(2);
        if !access_ok(req_ptr, count * IFREQ_SIZE) {
            return -(constants::EFAULT as i64);
        }
        iface_init_locked();
        let entries: Vec<(u32, &'static str)> = IFACES
            .lock()
            .iter()
            .map(|i| (i.index, i.name))
            .collect();
        let mut used = 0usize;
        let mut kbuf = alloc::vec![0u8; count * IFREQ_SIZE];
        for (i, (index, name)) in entries.iter().enumerate().take(count) {
            let base = i * IFREQ_SIZE;
            kbuf[base..base + name.len()].copy_from_slice(name.as_bytes());
            // ifr_addr sockaddr_in at offset 16: family=AF_INET, port 0, addr BE
            let ip = iface_get_addr(*index).unwrap_or(0);
            kbuf[base + 16] = 2;
            kbuf[base + 17] = 0;
            let be = ip.to_be_bytes();
            kbuf[base + 20..base + 24].copy_from_slice(&be);
            used += IFREQ_SIZE;
        }
        if ua::copy_out(req_ptr, &kbuf[..used]) != 0 {
            return -(constants::EFAULT as i64);
        }
        let _ = ua::write_user(arg as usize, used as i32);
        return 0;
    }

    // Everything else operates on a struct ifreq.
    if !access_ok(arg, IFREQ_SIZE) {
        return -(constants::EFAULT as i64);
    }
    let mut ifreq = [0u8; IFREQ_SIZE];
    // SAFETY: access_ok(IFREQ_SIZE) validated; exception-table copy.
    if ua::copy_in(&mut ifreq, arg) != 0 {
        return -(constants::EFAULT as i64);
    }
    // L3 wiring (sec-r1): the write-side requests (SIOCSIF*) require
    // CAP_NET_ADMIN (dev_ioctl / devinet_ioctl); the gate sits after the
    // ifreq copy (EFAULT first) and before the device lookup (EPERM wins
    // over ENODEV, matching the reference order).
    if is_if_write_ioctl(request) && !crate::security::capable(crate::security::CAP_NET_ADMIN) {
        return -(constants::EPERM as i64);
    }
    // SIOCGIFNAME runs the other way round from the rest: the index comes
    // in the union and the name goes back to the head of the structure.
    if request == SIOCGIFNAME {
        return match ifreq_name_by_index(&mut ifreq) {
            Ok(()) => {
                // SAFETY: access_ok(IFREQ_SIZE) validated; exception-table copy.
                if ua::copy_out(arg, &ifreq[..]) != 0 {
                    -(constants::EFAULT as i64)
                } else {
                    0
                }
            }
            Err(e) => -(e as i64),
        };
    }
    let name_len = ifreq[..16].iter().position(|&c| c == 0).unwrap_or(16);
    let name = match core::str::from_utf8(&ifreq[..name_len]) {
        Ok(n) => n,
        Err(_) => return -(constants::EINVAL as i64),
    };
    let index = match iface_find(name) {
        Some(i) => i,
        None => return -(constants::ENODEV as i64),
    };

    let put_ifreq = |ifreq: &[u8; IFREQ_SIZE]| -> i64 {
        // SAFETY: arg validated with access_ok(IFREQ_SIZE).
        if ua::copy_out(arg, &ifreq[..]) != 0 {
            return -(constants::EFAULT as i64);
        }
        0
    };

    match request {
        SIOCGIFADDR => {
            let ip = iface_get_addr(index).unwrap_or(0);
            ifreq[16] = 2; // AF_INET
            let be = ip.to_be_bytes();
            ifreq[20..24].copy_from_slice(&be);
            put_ifreq(&ifreq)
        }
        SIOCSIFADDR => {
            // sockaddr_in at offset 16: family(2), port(2), addr(4) at +4
            if ifreq[16] != 2 {
                return -(constants::EINVAL as i64);
            }
            let ip = u32::from_be_bytes([
                ifreq[20], ifreq[21], ifreq[22], ifreq[23],
            ]);
            // prefix 0: keep the interface's netmask (ifconfig applies the
            // netmask separately via SIOCSIFNETMASK).
            if !iface_set_addr(index, ip, 0) {
                return -(constants::ENODEV as i64);
            }
            0
        }
        SIOCGIFNETMASK => {
            let mask = iface_get_netmask(index).unwrap_or(0);
            ifreq[16] = 2; // AF_INET
            let be = mask.to_be_bytes();
            ifreq[20..24].copy_from_slice(&be);
            put_ifreq(&ifreq)
        }
        SIOCSIFNETMASK => {
            if ifreq[16] != 2 {
                return -(constants::EINVAL as i64);
            }
            let mask = u32::from_be_bytes([
                ifreq[20], ifreq[21], ifreq[22], ifreq[23],
            ]);
            if !iface_set_netmask(index, mask) {
                return -(constants::ENODEV as i64);
            }
            0
        }
        SIOCGIFBRDADDR => {
            let ip = iface_get_addr(index).unwrap_or(0);
            let mask = iface_get_netmask(index).unwrap_or(0);
            let bcast = ip | !mask;
            ifreq[16] = 2; // AF_INET
            let be = bcast.to_be_bytes();
            ifreq[20..24].copy_from_slice(&be);
            put_ifreq(&ifreq)
        }
        SIOCSIFBRDADDR => 0, // stored model derives broadcast; accept
        SIOCGIFDSTADDR => {
            // Not a point-to-point device: report an unspecified sockaddr
            // (busybox only prints P-t-P when IFF_POINTOPOINT is set).
            ifreq[16] = 0;
            ifreq[17] = 0;
            put_ifreq(&ifreq)
        }
        SIOCSIFDSTADDR => 0, // accepted-and-ignored
        SIOCGIFMETRIC => {
            // int metric at the union start
            ifreq[16..20].copy_from_slice(&0i32.to_le_bytes());
            put_ifreq(&ifreq)
        }
        SIOCSIFMETRIC => 0, // accepted-and-ignored
        SIOCGIFTXQLEN => {
            ifreq[16..20].copy_from_slice(&1000i32.to_le_bytes());
            put_ifreq(&ifreq)
        }
        SIOCSIFTXQLEN => 0, // accepted-and-ignored
        SIOCGIFMAP => {
            // struct ifmap (24 bytes, zeroed) at the union start
            for b in ifreq[16..40].iter_mut() {
                *b = 0;
            }
            put_ifreq(&ifreq)
        }
        SIOCSIFMAP => 0, // accepted-and-ignored
        SIOCDIFADDR => {
            iface_init_locked();
            let mut ifaces = IFACES.lock();
            match ifaces.iter_mut().find(|i| i.index == index) {
                Some(entry) => {
                    entry.addrs.clear();
                    refresh_connected(entry);
                    drop(ifaces);
                    0
                }
                None => {
                    drop(ifaces);
                    -(constants::ENODEV as i64)
                }
            }
        }
        SIOCGIFFLAGS => {
            let (flags, _, _, _) = iface_hw(index);
            let f = (flags & 0xFFFF) as u16;
            ifreq[16..18].copy_from_slice(&f.to_le_bytes());
            put_ifreq(&ifreq)
        }
        SIOCSIFFLAGS => {
            let f = u16::from_le_bytes([ifreq[16], ifreq[17]]) as u32;
            iface_set_up(index, f & IFF_UP != 0);
            0
        }
        SIOCGIFMTU => {
            let (_, mtu, _, _) = iface_hw(index);
            ifreq[16..20].copy_from_slice(&mtu.to_le_bytes());
            put_ifreq(&ifreq)
        }
        SIOCGIFHWADDR => {
            let (_, _, mac, htype) = iface_hw(index);
            ifreq[16..18].copy_from_slice(&htype.to_le_bytes()); // sa_family = ARPHRD_*
            ifreq[18..24].copy_from_slice(&mac);
            put_ifreq(&ifreq)
        }
        SIOCGIFINDEX => {
            ifreq[16..20].copy_from_slice(&index.to_le_bytes());
            put_ifreq(&ifreq)
        }
        _ => -(constants::ENOTTY as i64),
    }
}
