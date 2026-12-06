//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! A synchronous block request keeps its buffer when a chain built from
//! it was abandoned unfinished (tests/blkdev_request.rs).
//!
//! `blkdev::Request::buffer` is the DMA memory of the chain the device
//! driver builds for a synchronous read or write. When the driver reports
//! that such a chain may still be in flight (`mark_chain_in_flight`), the
//! Request must not hand the buffer back to the allocator: the device
//! would later read it for a write — landing whatever the memory holds by
//! then on the request's sector — or write into it for a read. The heap
//! allocator's used byte count makes the difference visible: 64 dropped
//! requests of one block keep 256 KiB when marked, nothing when not.

#![forbid(unsafe_code)]

use super::{test_fail, test_group_start, test_pass};
use crate::drivers::blkdev::{GenDisk, ReqCmd, Request};
use crate::mm::buddy_allocator::buddy_stats;

/// Requests dropped per round: with `BUF`, 256 KiB of buffers.
const ROUNDS: usize = 64;
/// One filesystem block: one page of the heap allocator per request.
const BUF: usize = 4096;
/// Heap use drift other allocators may add between two reads (KiB).
const NOISE_KIB: i64 = 64;

/// Drop `ROUNDS` requests and return the change of the heap's used bytes
/// (KiB).
fn used_delta(mark: bool, disk: &'static GenDisk) -> i64 {
    let before = buddy_stats().used_bytes as i64;
    for _ in 0..ROUNDS {
        let mut req = Request::new(ReqCmd::Write, 0, alloc::vec![0u8; BUF], disk);
        req.error.store(-5, core::sync::atomic::Ordering::Release);
        if mark {
            req.mark_chain_in_flight();
        }
        drop(req);
    }
    (buddy_stats().used_bytes as i64 - before) / 1024
}

pub fn test_blkdev_request_buffer() {
    test_group_start("blkdev: request buffer");

    // A disk handle for the requests; it is never submitted to.
    let disk: &'static GenDisk =
        alloc::boxed::Box::leak(alloc::boxed::Box::new(GenDisk::new("rqlt", 251, 1, 512, None)));

    let kept = ROUNDS as i64 * (BUF / 1024) as i64;
    let unmarked = used_delta(false, disk);
    let marked = used_delta(true, disk);

    // An ordinary request gives its buffer back when it is dropped.
    if unmarked.abs() <= NOISE_KIB {
        test_pass(&alloc::format!(
            "an unmarked request releases its buffer ({unmarked:+} KiB of heap over {ROUNDS} requests)"
        ));
    } else {
        test_fail(
            "an unmarked request releases its buffer",
            &alloc::format!(
                "heap use changed by {unmarked:+} KiB over {ROUNDS} dropped requests (tolerance {NOISE_KIB} KiB)"
            ),
        );
    }

    // A request whose chain the device may still hold keeps its buffer.
    if marked >= kept - NOISE_KIB {
        test_pass(&alloc::format!(
            "a request with a chain in flight keeps its buffer ({marked:+} KiB of heap over {ROUNDS} requests, {kept} kept)"
        ));
    } else {
        test_fail(
            "a request with a chain in flight keeps its buffer",
            &alloc::format!(
                "heap use changed by {marked:+} KiB over {ROUNDS} dropped requests, at least {} expected",
                kept - NOISE_KIB
            ),
        );
    }
}
