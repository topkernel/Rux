//! kjournald-shaped background commit thread (reference fs/jbd2/journal.c,
//! kjournald2): transaction commits run on a kernel thread, not in the
//! stopping task's context. A handle stop that exceeds the lazy batch
//! limits hands the running transaction over and returns immediately; the
//! thread performs the journal commit (write-through device writes).
//!
//! Scope: revoke-free transactions only (journal_stop enforces it). The
//! thread therefore runs the commit's write-through fast path
//! exclusively; revoke-carrying commits touch journal-area log positions
//! that must not overlap, so they stay inline in the stopping task.
//!
//! h_sync stops (fsync) deliberately stay inline: they run under
//! EXT4_BIG_LOCK (ext4_sync_file_inner holds it across the journal stop),
//! and waiting here for the thread from under that lock would deadlock —
//! the thread takes the same lock for its write-through window
//! (commit.rs's batched write-through). An h_sync stop that finds the
//! transaction already handed over skips the commit instead of waiting:
//! the fsync's own durability obligations are met by the direct per-block
//! syncs ext4_sync_file performs above the journal stop, and the
//! write-through design keeps the buffer cache authoritative (the commit
//! writes no journal-area blocks, so recovery never replays over them).
//!
//! Use only: [`ensure_thread`] once a journal is installed (mount),
//! [`hand_over`] from the stop path.

use crate::sync::semaphore::Semaphore;
use crate::sync::spinlock::Spinlock;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use super::journal::{Journal, Transaction, TransactionState};

/// Transactions handed over and waiting for the commit thread. One kick
/// token is raised per enqueue; the thread drains the whole queue per
/// wake, so extra tokens only cause harmless empty passes. Each entry
/// carries its own journal Arc, so multiple mounts share one thread.
static COMMIT_QUEUE: Spinlock<VecDeque<Arc<Transaction>>> =
    Spinlock::new(VecDeque::new());

/// Wake token for [`COMMIT_QUEUE`] (fdreapd's TICKET pattern: an idle
/// kthread parks interruptible on a counting semaphore — the reference
/// kjournald2 waits the same way, so the hung-task detector never flags
/// the idle wait).
static COMMIT_KICK: Semaphore = Semaphore::new(0);

static THREAD_STARTING: AtomicBool = AtomicBool::new(false);
static THREAD_ALIVE: AtomicBool = AtomicBool::new(false);

/// Start the commit thread once; true when the thread exists (or came
/// up). Called lazily at the first handover, NOT at journal install:
/// the root filesystem mounts before the scheduler exists, and the
/// fork a kthread_run performs touches the run queue (the reference
/// starts kjournald2 from init, after sched_init). A failed fork
/// resets the attempt so a later stop retries; the caller falls back
/// to the inline commit meanwhile.
pub fn ensure_thread() -> bool {
    if THREAD_ALIVE.load(Ordering::Acquire) {
        return true;
    }
    if THREAD_STARTING.swap(true, Ordering::AcqRel) {
        // Another task is mid-fork; treat the thread as absent for this
        // handover (inline fallback — correct, just not offloaded).
        return THREAD_ALIVE.load(Ordering::Acquire);
    }
    match crate::process::kthread::kthread_run(jbd2d_fn, core::ptr::null_mut(), "jbd2d") {
        Some(_) => {
            THREAD_ALIVE.store(true, Ordering::Release);
            true
        }
        None => {
            THREAD_STARTING.store(false, Ordering::Release);
            false
        }
    }
}

/// Hand a transaction over to the commit thread (reference
/// jbd2_journal_start_commit): take the running slot so late joiners get
/// a fresh transaction, claim the transaction (Running → Locked) so a
/// concurrent stop of the same transaction can never commit it a second
/// time, then queue + wake. Returns false if another stopper claimed it
/// first (the caller then has nothing left to commit).
pub fn hand_over(journal: &Arc<Journal>, txn: &Arc<Transaction>) -> bool {
    // The thread must exist before anything is queued: a kick raised
    // while no thread runs would strand the entry until the next
    // handover. false here sends the caller to the inline commit.
    if !ensure_thread() {
        return false;
    }
    // Take the running slot first (reference jbd2_journal_switch_transaction
    // head): start_this_handle between here and the claim would otherwise
    // attach a new handle to a transaction that is already queued.
    {
        let mut running = journal.j_running_transaction.lock();
        if let Some(ref r) = *running {
            if r.t_tid == txn.t_tid {
                *running = None;
            }
        }
    }
    let claimed = {
        let mut st = txn.t_state.lock();
        if *st == TransactionState::Running {
            *st = TransactionState::Locked;
            true
        } else {
            false
        }
    };
    if !claimed {
        return false;
    }
    // Queue before the kick: a token raised before the push could let the
    // thread drain an empty queue and strand this entry until the next
    // commit.
    COMMIT_QUEUE.lock().push_back(txn.clone());
    COMMIT_KICK.up();
    true
}

extern "C" fn jbd2d_fn(_arg: *mut core::ffi::c_void) -> i32 {
    loop {
        if crate::process::kthread::kthread_should_stop() {
            break;
        }
        // INTERRUPTIBLE park (reference kjournald2's wait; see COMMIT_KICK).
        let _ = COMMIT_KICK.down_interruptible();
        loop {
            let txn = {
                let mut q = COMMIT_QUEUE.lock();
                q.pop_front()
            };
            let Some(txn) = txn else { break };
            commit_one(&txn);
        }
    }
    0
}

/// Commit one handed-over transaction (reference kjournald2's
/// jbd2_journal_commit_transaction call + jbd2_end_commit tracepoint).
fn commit_one(txn: &Arc<Transaction>) {
    let journal = match &txn.t_journal {
        Some(j) => j.clone(),
        None => return,
    };
    // jbd2_end_commit fires from here now — jbd2_start_commit fires at the
    // handover site (journal_stop), so the pair brackets the async commit
    // exactly like the reference's thread-side tracepoints.
    let dev = if crate::trace::EVENT_JBD2_END_COMMIT.armed() {
        journal
            .j_bio_device
            .map(|d| (d.major << 20) | d.first_minor)
    } else {
        None
    };
    let res = super::commit::jbd2_journal_commit_transaction(&journal, txn);
    if let Some(d) = dev {
        crate::trace::trace_jbd2_end_commit(
            d,
            txn.t_tid,
            0, // async commit — the reference's t_synchronous_commit is 0 here
            journal.j_tail_sequence.load(Ordering::SeqCst),
        );
    }
    if let Err(_e) = res {
        // commit.rs already aborted the journal on its error paths; the
        // next jbd2_journal_start returns EROFS through is_aborted().
    }
}
