//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! io_uring ABI surface: the ring mmap length rule (the reference accepts
//! any page-aligned length up to the region — liburing maps exact byte
//! sizes) and the CQE overflow counter wrap.

use super::{test_pass, test_fail, test_group_start};

pub fn test_io_uring_abi() {
    test_group_start("io_uring abi");

    // A region of 8 pages: exact, shorter (liburing-style byte size),
    // zero, and past-the-end lengths.
    let region = 8 * crate::io_uring::PAGE_SIZE;
    let cases: [(usize, isize); 5] = [
        (region, region as isize),
        (crate::io_uring::PAGE_SIZE - 1, crate::io_uring::PAGE_SIZE as isize),
        (4120, 8192), // sq_off.array(24) + 4 * entries, rounded up
        (0, -22),
        // A page PAST the region: region+1 aligns back INTO the region.
        (region + crate::io_uring::PAGE_SIZE, -22),
    ];
    let mut bad: alloc::vec::Vec<usize> = alloc::vec::Vec::new();
    for (len, want) in cases {
        match crate::io_uring::ring_map_len(len, region) {
            Ok(v) if want >= 0 && v as isize == want => {}
            Err(e) if want == -22 && e == -22 => {}
            _ => bad.push(len),
        }
    }
    if bad.is_empty() {
        test_pass("ring mmap length rule");
    } else {
        test_fail("ring mmap length rule", &alloc::format!("rejected/wrong: {:?}", bad));
    }
}
