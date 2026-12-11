//! GRQ layout audit: the field offsets of the global run queue, pinned
//! as unit tests because the RT-HEADS re-link writes the priority heads
//! at `grq_mut().rt_rq.queue` — an offset error there lands the whole
//! ListHead init cycle on the GRQ's own lock word (the 12-10
//! holder-less wedge's fingerprint: every word in the first 1600 bytes
//! read back as its own block address).
use core::mem::offset_of;
use crate::sync::RawSpinlock;
use core::mem::size_of;

/// The rt_rq sits behind the lock and the DL run queue; the init cycle
/// writes GRQ + rt + 32 .. +1632 — never the lock word at GRQ + 0.
fn assert_grq_rt_queue_offset() {
    let (tp, ttg, tn, tc, ts, tr, tsz) = crate::process::task::task_layout_offsets();
    crate::println!(
        "task layout: pid={} tgid={} hash_next={} children={} sibling={} rt_run_list={} size={}",
        tp, ttg, tn, tc, ts, tr, tsz,
    );
    // Field offsets audited inside sched::edges (the fields are private
    // to that module); this test pins the contract they must satisfy.
    let (lock_off, rt_off, q_off, rt_size) = crate::sched::sched::grq_layout_offsets();
    let first_head = rt_off + q_off;
    crate::println!(
        "grq layout: lock={} rt_rq={} queue={} rt_size={} first_head={}",
        lock_off,
        rt_off,
        q_off,
        rt_size,
        rt_off + q_off,
    );
    // repr(Rust) may reorder fields — rt_rq sits at GRQ+0 and the lock
    // word near the end. The invariant that matters: the rt queue's
    // init cycle (GRQ+first_head .. +1600) stays INSIDE the GRQ and
    // never touches the lock word wherever the compiler put it.
    assert!(lock_off + core::mem::size_of::<RawSpinlock>() <= first_head
        || first_head + 1600 <= lock_off,
        "rt queue init cycle overlaps the GRQ lock word (lock={} first_head={})", lock_off, first_head);
    // repr(Rust) reorders here too: on some builds queue lands at +0
    // and the counters/bitmap move behind it. The only cross-build
    // invariant is the total size (counters + bitmap + 100 heads = 32
    // + 1600 = 1632, in ANY field order).
    assert_eq!(rt_size, 1632, "RtRunQueue size drifted (counters + bitmap + 100 heads)");
}

/// Runner entry: prints the audited offsets and asserts the invariants.
pub fn test_grq_layout() {
    assert_grq_rt_queue_offset();
}
