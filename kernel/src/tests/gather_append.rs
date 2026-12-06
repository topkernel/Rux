//! writev(2) gather append (tests/gather_append.rs).
//!
//! fs::file::gather_append_with is the helper behind writev(2) on unix
//! datagram and sequenced-packet sockets: one record is gathered from
//! the iovec array into a Vec, one append per entry, and the Vec is then
//! handed to the socket. The length commit at the end of the append was
//! unreachable code for nine days: `dst` stayed empty, the syscall
//! returned 0, nothing was sent, and the OH guest lost every hilog
//! record (libhilog writes each record as writev(header, tag,
//! content)). The copy-in is supplied by the caller here so the commit
//! itself runs in the kernel test context (which has no user mappings).

use super::test_group_start;
use crate::fs::file::gather_append_with;

pub fn test_gather_append() {
    test_group_start("fs: writev gather append");

    let mut gathered: alloc::vec::Vec<u8> = alloc::vec::Vec::new();

    // ---- the first append is committed -----------------------------------
    let ok = gather_append_with(&mut gathered, 6, |w| {
        w.copy_from_slice(b"hello ");
        true
    });
    crate::test_assert!(ok, "gather: a filled window reports success");
    crate::test_assert!(
        gathered == b"hello ",
        "gather: the first append commits its bytes and length"
    );

    // ---- the next appends land behind the earlier ones -------------------
    let ok = gather_append_with(&mut gathered, 5, |w| {
        w.copy_from_slice(b"from ");
        true
    });
    crate::test_assert!(ok, "gather: the second append reports success");
    let ok = gather_append_with(&mut gathered, 7, |w| {
        w.copy_from_slice(b"writev\n");
        true
    });
    crate::test_assert!(ok, "gather: the third append reports success");
    crate::test_assert!(
        gathered == b"hello from writev\n",
        "gather: three appends concatenate in order (one record, 18 bytes)"
    );

    // ---- a faulting entry appends nothing --------------------------------
    let ok = gather_append_with(&mut gathered, 4, |_| false);
    crate::test_assert!(!ok, "gather: a faulting fill reports failure");
    crate::test_assert!(
        gathered == b"hello from writev\n" && gathered.len() == 18,
        "gather: a failed append leaves the Vec unchanged"
    );

    // ---- a good entry after a failed one still lands at the end ----------
    let ok = gather_append_with(&mut gathered, 2, |w| {
        w.copy_from_slice(b"!!");
        true
    });
    crate::test_assert!(ok, "gather: an append after a fault reports success");
    crate::test_assert!(
        gathered == b"hello from writev\n!!",
        "gather: the append after a fault lands at the committed length"
    );

    // ---- a zero-length entry commits nothing -----------------------------
    let ok = gather_append_with(&mut gathered, 0, |_| true);
    crate::test_assert!(ok, "gather: a zero-length append reports success");
    crate::test_assert!(gathered.len() == 20, "gather: a zero-length append adds nothing");
}

/// The syscall-level shape: the gathered Vec handed to the datagram
/// send path is the one writev(2) built, not an empty one.
pub fn test_gather_append_record() {
    test_group_start("fs: writev gather record");

    let parts: [&[u8]; 3] = [b"header", b"tag", b"content"];
    let mut record: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    for p in parts {
        let ok = gather_append_with(&mut record, p.len(), |w| {
            w.copy_from_slice(p);
            true
        });
        crate::test_assert!(ok, "gather record: every part is appended");
    }
    crate::test_assert!(
        record == b"headertagcontent" && record.len() == 16,
        "gather record: three iovecs arrive as one 16-byte record"
    );
}
