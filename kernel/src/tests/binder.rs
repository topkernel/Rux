//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Binder unit tests (kernel/src/tests/binder.rs).
//!
//! All binder unit tests live here per the test-layout policy — nothing
//! test-shaped stays inside kernel/src/ipc/binder.rs itself. The pieces
//! under test are crate-visible (pub(crate)) in ipc/binder.rs; test-only
//! infrastructure (the fake BinderAlloc with phys=0) must be mem::forget
//! at the end so Drop never hands the buddy allocator a bogus block.

use crate::fs::dev_t::{DevNo, MISC_MAJOR};
use alloc::vec;
use alloc::vec::Vec;
use crate::ipc::binder::{
    test_support::{self, Queued},
    devno_ctx, ev_name, BufBlock, BinderAlloc, BinderCtx, DEV_BINDER, DEV_HWBINDER,
    DEV_VNDBINDER, EV_BWR, EV_DEAD_REPLY, EV_ERR_RECV, EV_PARK, EV_REAP, EV_REKICK,
    EV_REPLY_GONE, EV_REPLY_POP, EV_REPLY_PUSHED, EV_REPLY_RECV, EV_TC_RECV,
    EV_TXN_PQUEUED, EV_TXN_PARKED_ASYNC, EV_TXN_RECV, EV_TXN_RECV_END, EV_TXN_SENT,
    EV_TXN_TQUEUED, EV_WAKE_RET,
};

/// The alloc-recycle lives, ported verbatim from the former in-module
/// test (ipc/binder.rs): a replied-then-BC_FREE'd sync block must NOT
/// carry reply_done into its next allocation — sweep_stale_async treats
/// txn==None && reply_done as "reclaim NOW (no grace)", so a stale
/// marker handed the block to a third transaction while the second was
/// still being processed.
fn test_alloc_recycle() {
    let mut alloc = BinderAlloc {
        // new_buf/free_buf never dereference kvirt; phys stays 0 so Drop
        // would be a no-op-free — but Drop runs put_page on null pages and
        // skips free_pages when still_pinned stays false... a zeroed phys
        // would free_pages(0, order). Leak the alloc instead: forget it.
        kvirt: core::ptr::null_mut(),
        phys: 0,
        npages: 4,
        order: 2,
        user_base: 0x1000,
        blocks: Vec::new(),
        free_async_space: 8192,
        last_sweep_j: 0,
        next_buf_id: 1,
    };
    alloc.blocks.push(BufBlock {
        off: 0,
        len: 16384,
        free: true,
        async_block: false,
        allow_user_free: false,
        data_size: 0,
        offsets_size: 0,
        extra_size: 0,
        buf_id: 0,
        txn: None,
        reply_done: false,
        objects: 0,
    });

    // Life 1: sync txn buffer, delivered (allow_user_free), replied
    // (reply_done), then freed by the server's BC_FREE_BUFFER — the
    // standard request-buffer flow of every binder server.
    let off1 = match alloc.new_buf(100, 0, 0, false) {
        Some(o) => o,
        None => {
            crate::tests::test_fail("binder_alloc_l1", "first sync alloc failed");
            return;
        }
    };
    {
        let b = alloc.blocks.iter_mut().find(|b| b.off == off1).unwrap();
        b.allow_user_free = true;
        b.reply_done = true; // set by the reply path (BC_REPLY)
    }
    match alloc.free_buf(alloc.user_base + off1 as u64) {
        Some(t) if t.is_none() => {}
        _ => {
            crate::tests::test_fail("binder_alloc_l1", "free of sync buffer failed");
            return;
        }
    }
    crate::tests::test_pass("binder_alloc_l1");

    // Life 2: the SAME block (first-fit from the low end) serves a new
    // sync txn. It must come back clean: reply_done false, no stale txn.
    let off2 = match alloc.new_buf(100, 0, 0, false) {
        Some(o) => o,
        None => {
            crate::tests::test_fail("binder_alloc_l2", "second sync alloc failed");
            return;
        }
    };
    crate::test_assert_eq!(off2, off1, "first-fit recycles the same block");
    let clean = alloc
        .blocks
        .iter()
        .find(|b| b.off == off2)
        .map(|b| !b.reply_done && b.txn.is_none() && !b.free)
        .unwrap_or(false);
    if clean {
        crate::tests::test_pass("binder_alloc_l2_clean");
    } else {
        crate::tests::test_fail(
            "binder_alloc_l2_clean",
            "recycled sync block carries stale reply_done/txn (sweep would reclaim an in-flight buffer)",
        );
    }

    // The allocation must never escape this test (phys==0 would hand the
    // buddy allocator a bogus block on Drop).
    core::mem::forget(alloc);
}

/// ev_name must resolve every defined event id to its stable name — the
/// dfx/trace layers and the OH crash hunts key on these strings.
fn test_ev_names() {
    const CASES: &[(u8, &str)] = &[
        (EV_TXN_SENT, "TXN_SENT"),
        (EV_TXN_TQUEUED, "TXN_TQUEUED"),
        (EV_TXN_PQUEUED, "TXN_PQUEUED"),
        (EV_TXN_PARKED_ASYNC, "PARKED_ASYNC"),
        (EV_REPLY_POP, "REPLY_POP"),
        (EV_REPLY_PUSHED, "REPLY_PUSHED"),
        (EV_REPLY_GONE, "REPLY_GONE"),
        (EV_TXN_RECV, "TXN_RECV"),
        (EV_REPLY_RECV, "REPLY_RECV"),
        (EV_TC_RECV, "TC_RECV"),
        (EV_ERR_RECV, "ERR_RECV"),
        (EV_PARK, "PARK"),
        (EV_WAKE_RET, "WAKE_RET"),
        (EV_BWR, "BWR"),
        (EV_REAP, "REAP"),
        (EV_DEAD_REPLY, "DEAD_REPLY"),
        (EV_REKICK, "REKICK"),
        (EV_TXN_RECV_END, "TXN_RECV_END"),
    ];
    let mut all_ok = true;
    for (ev, name) in CASES {
        if ev_name(*ev) != *name {
            all_ok = false;
        }
    }
    if all_ok {
        crate::tests::test_pass("binder_ev_name_table");
    } else {
        crate::tests::test_fail("binder_ev_name_table", "ev_name drifted from the stable event names");
    }
    // Undefined ids map to "?" without panicking (they are printed in
    // crash dumps for arbitrary event bytes).
    crate::test_assert_eq!(ev_name(0), "?", "undefined event id maps to ?");
    crate::test_assert_eq!(ev_name(255), "?", "undefined event id maps to ?");
    crate::tests::test_pass("binder_ev_name_undefined_safe");
}

/// The three binder device contexts are distinct and unreachable from
/// any other device number: handle-0 resolution is per-context, so a
/// wrong devno_ctx mapping would cross-wire /dev/hwbinder nodes into
/// /dev/binder's context manager.
fn test_devno_ctx() {
    crate::test_assert_eq!(devno_ctx(&DEV_BINDER), Some(BinderCtx::Binder), "/dev/binder context");
    crate::test_assert_eq!(devno_ctx(&DEV_HWBINDER), Some(BinderCtx::HwBinder), "/dev/hwbinder context");
    crate::test_assert_eq!(devno_ctx(&DEV_VNDBINDER), Some(BinderCtx::VndBinder), "/dev/vndbinder context");
    // The minors must stay distinct — the three contexts collapse into
    // one if any two device numbers collide.
    crate::test_assert!(!(DEV_BINDER == DEV_HWBINDER), "binder/hwbinder minors distinct");
    crate::test_assert!(!(DEV_BINDER == DEV_VNDBINDER), "binder/vndbinder minors distinct");
    crate::test_assert!(!(DEV_HWBINDER == DEV_VNDBINDER), "hwbinder/vndbinder minors distinct");
    // An unrelated misc device number resolves to no binder context.
    let other = DevNo::new(MISC_MAJOR, 1);
    crate::test_assert_eq!(devno_ctx(&other), None, "non-binder device has no context");
}

/// The node work raised by translating a binder object goes on the
/// SENDING thread's own list, unmarked, ahead of the completion that the
/// same write queues afterwards (binder_translate_binder passes
/// &thread->todo; binder_transaction runs the object fixups before
/// binder_enqueue_thread_work(thread, tcomplete)). The sending thread's
/// read therefore returns BR_ACQUIRE before BR_TRANSACTION_COMPLETE, in
/// the same ioctl.
///
/// OH's binder loop handles one command per round and returns on the
/// completion, which releases the reply parcel holding the last local
/// reference of a service object handed out on demand. With the node
/// work on the process list instead, another thread had to take it
/// before that release; accountmgr's `*.IOsAccount` service object was
/// destroyed first on every fast boot, and each later call on its handle
/// failed with ERR_DEAD_OBJECT (32).
fn test_node_work_on_sending_thread() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x1111_0000;

    let desc = fix.translate(fix.sender(), PTR, fix.other(0), true);
    crate::test_assert!(desc != 0, "binder_translate_new_ref_desc");
    // Unmarked, on the thread's own list: a thread that queued no
    // completion yet has no work to return (the reference's deferred
    // entry).
    crate::test_assert_eq!(
        fix.thread_todo(),
        vec![Queued::Node(PTR)],
        "binder_node_work_on_sending_thread"
    );
    crate::test_assert!(!fix.thread_has_work(), "binder_node_work_unmarked");
    // Neither process list carries it.
    crate::test_assert_eq!(test_support::proc_todo(fix.sender()), vec![], "binder_sender_proc_list_untouched");
    crate::test_assert_eq!(test_support::proc_todo(fix.other(0)), vec![], "binder_target_proc_list_untouched");

    // The completion queued afterwards lands behind the node work.
    fix.complete();
    crate::test_assert_eq!(
        fix.thread_todo(),
        vec![Queued::Node(PTR), Queued::Complete],
        "binder_node_work_ahead_of_completion"
    );
    crate::test_assert!(fix.thread_has_work(), "binder_completion_marks_thread");
    // The target holds one strong reference on the new handle.
    crate::test_assert_eq!(test_support::ref_counts(fix.other(0), PTR), (1, 0), "binder_new_ref_is_strong");
    crate::test_assert_eq!(fix.node_state(PTR), (false, false, 1), "binder_new_ref_pins_node");
}

/// The owner is told about a reference kind once (binder_inc_node_nilocked:
/// `!node->has_strong_ref` / `!node->has_weak_ref`). A kind the read side
/// already reported raises the counts and queues nothing; a kind not
/// reported yet is queued even when the target already held a reference
/// of the other kind.
fn test_node_work_reported_once() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x2222_0000;

    fix.translate(fix.sender(), PTR, fix.other(0), true);
    fix.complete();
    fix.drain_thread();
    // The read side derived the commands: both kinds are reported.
    fix.mark_reported(PTR, true, true);

    fix.translate(fix.sender(), PTR, fix.other(1), true);
    fix.complete();
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Complete], "binder_reported_strong_not_requeued");
    crate::test_assert_eq!(test_support::proc_todo(fix.sender()), vec![], "binder_reported_strong_proc_list_empty");
    crate::test_assert_eq!(test_support::ref_counts(fix.other(1), PTR), (1, 0), "binder_second_target_ref");
    crate::test_assert_eq!(fix.node_state(PTR), (true, true, 2), "binder_second_target_pins_node");
    fix.drain_thread();

    // Strong reference not reported yet, weak one reported: the target's
    // weak reference turning strong is reported on the sending thread.
    const PTR2: u64 = 0x2222_0010;
    fix.translate(fix.sender(), PTR2, fix.other(0), false);
    fix.complete();
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Node(PTR2), Queued::Complete], "binder_weak_ref_reported");
    fix.drain_thread();
    fix.mark_reported(PTR2, false, true);
    fix.translate(fix.sender(), PTR2, fix.other(0), true);
    fix.complete();
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Node(PTR2), Queued::Complete], "binder_weak_to_strong_reported");
    crate::test_assert_eq!(test_support::ref_counts(fix.other(0), PTR2), (1, 1), "binder_weak_to_strong_counts");
    fix.drain_thread();
    fix.mark_reported(PTR2, true, true);
    fix.translate(fix.sender(), PTR2, fix.other(0), true);
    fix.complete();
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Complete], "binder_strong_to_strong_not_requeued");
    crate::test_assert_eq!(test_support::ref_counts(fix.other(0), PTR2), (2, 1), "binder_strong_to_strong_counts");
}

/// A handle passed on to another process takes the reference in the new
/// holder and reports nothing (binder_translate_handle passes no target
/// list): the report of the reference the passer holds was read by the
/// owner or still waits for it, so the new one changes nothing the owner
/// is told. The counts move as for any reference.
fn test_node_work_for_passed_handle() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x3333_0000;
    let (target, second, third) = (fix.other(0), fix.other(1), fix.other(2));

    // target holds a strong reference to the node; the owner's report of
    // it was read.
    let desc = fix.translate(fix.sender(), PTR, target, true);
    fix.complete();
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Node(PTR), Queued::Complete], "binder_passed_handle_owner_report");
    fix.drain_thread();
    fix.mark_reported(PTR, true, true);

    // target passes the handle on: the reference is taken, no list grows.
    let second_desc = fix.pass_handle(target, desc, second, true);
    crate::test_assert!(second_desc != 0, "binder_passed_handle_desc");
    crate::test_assert_eq!(test_support::proc_todo(fix.sender()), vec![], "binder_passed_handle_owner_list_empty");
    crate::test_assert_eq!(fix.thread_todo(), vec![], "binder_passed_handle_not_on_sender_list");
    crate::test_assert_eq!(test_support::ref_counts(second, PTR), (1, 0), "binder_passed_handle_ref");
    crate::test_assert_eq!(fix.node_state(PTR), (true, true, 2), "binder_passed_handle_pins_node");

    // Passed on again.
    fix.pass_handle(second, second_desc, third, true);
    crate::test_assert_eq!(test_support::proc_todo(fix.sender()), vec![], "binder_passed_on_owner_list_empty");
    crate::test_assert_eq!(fix.thread_todo(), vec![], "binder_passed_on_not_on_sender_list");
    crate::test_assert_eq!(test_support::ref_counts(third, PTR), (1, 0), "binder_passed_on_ref");
    crate::test_assert_eq!(fix.node_state(PTR), (true, true, 3), "binder_passed_on_pins_node");
}

/// A node goes with the last reference on it (binder_dec_node_nilocked
/// and binder_thread_read's BINDER_WORK_NODE arm). An owner that was told
/// of its references reads BR_RELEASE and BR_DECREFS, and the node leaves
/// its table: the next object at the address is a new node with its own
/// cookie. Kept, the node was found again by that object, and the owner
/// was asked to acquire, and called, with the cookie of the destroyed one
/// (on OH: "OnAcquireObject ... is invalid", and the call is lost).
fn test_node_goes_with_last_reference() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x4444_0000;
    let holder = fix.other(0);

    fix.translate(fix.sender(), PTR, holder, true);
    fix.drain_thread();
    crate::test_assert_eq!(fix.report(PTR), (true, true, false, false), "binder_acquire_reported");
    fix.done(PTR, false);
    fix.done(PTR, true);

    // The holder takes a weak and a strong reference of its own, the
    // buffer gives its strong one back, the holder lets its own go: the
    // owner's list gets the node's work, and the node stays until that
    // work is read.
    crate::test_assert!(test_support::bump_ref(holder, PTR, false, true), "binder_holder_increfs");
    crate::test_assert!(test_support::bump_ref(holder, PTR, true, true), "binder_holder_acquire");
    crate::test_assert!(test_support::bump_ref(holder, PTR, true, false), "binder_buffer_released");
    crate::test_assert!(test_support::bump_ref(holder, PTR, true, false), "binder_holder_release");
    crate::test_assert!(test_support::bump_ref(holder, PTR, false, false), "binder_holder_decrefs");
    crate::test_assert_eq!(fix.node_state(PTR), (true, true, 0), "binder_node_waits_for_its_release");
    let todo = test_support::proc_todo(fix.sender());
    crate::test_assert!(
        !todo.is_empty() && todo.iter().all(|q| *q == Queued::Node(PTR)),
        "binder_release_work_on_owner_list"
    );

    crate::test_assert_eq!(fix.report(PTR), (false, false, true, true), "binder_release_reported");
    crate::test_assert_eq!(fix.node_state(PTR), (false, false, -1), "binder_node_left_its_table");

    // The next object at the address is a node of its own.
    crate::test_assert!(
        fix.translate_cookie(fix.sender(), PTR, PTR + 5, holder, true),
        "binder_next_object_sent"
    );
    crate::test_assert_eq!(fix.node_cookie(PTR), PTR + 5, "binder_next_object_new_node");
    crate::test_assert_eq!(test_support::ref_counts(holder, PTR), (1, 0), "binder_next_object_ref");
}

/// An owner that was told of nothing has nothing to read when the only
/// reference on its node goes (binder_dec_node_nilocked's "refless node
/// deleted"): the node leaves the table at the decrement, together with
/// the acquire commands still queued for the owner. Left in place, those
/// commands would be read later for an object that no longer exists.
fn test_unreported_node_goes_at_decrement() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x5555_0000;
    let holder = fix.other(0);

    fix.translate(fix.sender(), PTR, holder, true);
    crate::test_assert_eq!(fix.thread_todo(), vec![Queued::Node(PTR)], "binder_unreported_work_queued");

    // The holder frees the buffer without acquiring: the buffer's
    // reference is the last one.
    crate::test_assert!(test_support::bump_ref(holder, PTR, true, false), "binder_unreported_buffer_freed");
    crate::test_assert_eq!(fix.node_state(PTR), (false, false, -1), "binder_unreported_node_left");
    crate::test_assert_eq!(fix.thread_todo(), vec![], "binder_unreported_work_gone");
    crate::test_assert_eq!(test_support::ref_counts(holder, PTR), (0, 0), "binder_unreported_ref_gone");

    crate::test_assert!(
        fix.translate_cookie(fix.sender(), PTR, PTR + 7, holder, true),
        "binder_unreported_next_object_sent"
    );
    crate::test_assert_eq!(fix.node_cookie(PTR), PTR + 7, "binder_unreported_next_object_new_node");
}

/// An object whose pointer names an existing node with another cookie is
/// refused (binder_translate_binder's "cookie mismatch"): a node is never
/// taken for an object it was not created for. A node whose release the
/// owner has not read yet is such a node; the object it was made for goes
/// on being sent through it.
fn test_object_with_another_cookie_is_refused() {
    let fix = test_support::fixture();
    const PTR: u64 = 0x6666_0000;
    let (holder, later) = (fix.other(0), fix.other(1));

    fix.translate(fix.sender(), PTR, holder, true);
    fix.drain_thread();
    crate::test_assert_eq!(fix.report(PTR), (true, true, false, false), "binder_mismatch_acquire_reported");
    fix.done(PTR, false);
    fix.done(PTR, true);

    // The holder lets go; the owner has not read the release.
    crate::test_assert!(test_support::bump_ref(holder, PTR, true, false), "binder_mismatch_release");
    crate::test_assert_eq!(fix.node_state(PTR), (true, true, 0), "binder_mismatch_node_waits");

    crate::test_assert!(
        !fix.translate_cookie(fix.sender(), PTR, PTR + 2, later, true),
        "binder_other_cookie_refused"
    );
    crate::test_assert_eq!(test_support::ref_counts(later, PTR), (0, 0), "binder_other_cookie_takes_nothing");
    crate::test_assert!(
        fix.translate_cookie(fix.sender(), PTR, PTR + 1, later, true),
        "binder_same_cookie_sent"
    );
    crate::test_assert_eq!(test_support::ref_counts(later, PTR), (1, 0), "binder_same_cookie_ref");

    // The owner reads the release once the last reference is gone; from
    // then on the object with the other cookie has a node of its own.
    crate::test_assert_eq!(fix.report(PTR), (false, false, false, false), "binder_mismatch_no_release_yet");
    crate::test_assert!(test_support::bump_ref(later, PTR, true, false), "binder_mismatch_last_release");
    crate::test_assert_eq!(fix.report(PTR), (false, false, true, true), "binder_mismatch_release_reported");
    crate::test_assert_eq!(fix.node_state(PTR), (false, false, -1), "binder_mismatch_node_left");
    crate::test_assert!(
        fix.translate_cookie(fix.sender(), PTR, PTR + 2, later, true),
        "binder_other_cookie_new_node_sent"
    );
    crate::test_assert_eq!(fix.node_cookie(PTR), PTR + 2, "binder_other_cookie_new_node");
}

pub fn test_binder() {
    crate::tests::test_group_start("binder");
    test_alloc_recycle();
    test_ev_names();
    test_devno_ctx();
    test_node_work_on_sending_thread();
    test_node_work_reported_once();
    test_node_work_for_passed_handle();
    test_node_goes_with_last_reference();
    test_unreported_node_goes_at_decrement();
    test_object_with_another_cookie_is_refused();
}
