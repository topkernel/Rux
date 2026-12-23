//! Boot-time unit test of the request that names an interface by its
//! index (SIOCGIFNAME).
//!
//! if_indextoname() of the libc of the image asks the socket with
//! SIOCGIFNAME. Nothing answered it (ENOTTY), so if_indextoname() gave no
//! name for the index of lo, and for the index 0 an error that is not the
//! ENXIO the reference ends with (LTP in6_02). The reference's dev_ifname
//! writes the name into the request and answers ENODEV for an index no
//! interface has.

use super::{test_fail, test_group_start, test_pass};
use crate::net::netlink::{ifreq_name_by_index, IFREQ_SIZE};

const GROUP: &str = "if-name-by-index";
const ENODEV: i32 = crate::errno::constants::ENODEV;

/// A request with `index` in its union.
fn request(index: i32) -> [u8; IFREQ_SIZE] {
    let mut ifreq = [0u8; IFREQ_SIZE];
    ifreq[16..20].copy_from_slice(&index.to_le_bytes());
    ifreq
}

/// The name at the head of the request, as far as the first zero.
fn name(ifreq: &[u8; IFREQ_SIZE]) -> &[u8] {
    let end = ifreq[..16].iter().position(|&c| c == 0).unwrap_or(16);
    &ifreq[..end]
}

pub fn test_if_name_by_index() {
    test_group_start(GROUP);

    for (index, want) in [(1, &b"lo"[..]), (2, &b"eth0"[..])] {
        let mut ifreq = request(index);
        let got = ifreq_name_by_index(&mut ifreq);
        let what = alloc::format!("SIOCGIFNAME of index {index} names {}/", alloc::string::String::from_utf8_lossy(want));
        match got {
            Ok(()) if name(&ifreq) == want => test_pass(&what),
            Ok(()) => test_fail(&what, &alloc::format!("named {}/", alloc::string::String::from_utf8_lossy(name(&ifreq)))),
            Err(e) => test_fail(&what, &alloc::format!("errno {}", e)),
        }
    }
    for index in [0, -1, 999] {
        let mut ifreq = request(index);
        let what = alloc::format!("SIOCGIFNAME of index {index} is ENODEV");
        match ifreq_name_by_index(&mut ifreq) {
            Err(e) if e == ENODEV => test_pass(&what),
            Err(e) => test_fail(&what, &alloc::format!("errno {}", e)),
            Ok(()) => test_fail(&what, "gave a name"),
        }
    }
}
