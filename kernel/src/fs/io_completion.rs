//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! I/O Completion — lightweight completion signal for async block I/O.
//!
//! Provides a wait/wakeup primitive for I/O completion notification.
//! extended with an I/O status code. Used to decouple I/O submission
//! from completion: the submitter creates an IoCompletion, passes it to
//! an async I/O function, then calls `wait()` later (or never, if polling).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use crate::drivers::timer::msecs_to_jiffies;
use crate::process::wait::WaitQueueHead;

/// Status returned by [`IoCompletion::wait`] when the bounded wait deadline
/// expired without the device signaling completion (-ETIMEDOUT).
///
/// Distinct from -EIO: a real device error means the chain COMPLETED (its
/// DMA writes are done); a timeout means the chain may STILL be in flight
/// on the device. Callers must therefore (a) rely on wait() itself having
/// retired the device-side pending entry (it calls
/// virtio::abandon_pending_completion, converting the entry into a
/// tombstone) so its late completion cannot fire into memory they are
/// about to stop owning, and (b) never free the request's DMA target
/// buffer — leak it instead.
pub const WAIT_TIMED_OUT: i32 = -110; // -ETIMEDOUT

/// I/O completion signal.
///
/// # Usage
/// ```ignore
/// let comp = IoCompletion::new();
/// // submit async I/O with &comp ...
/// let status = comp.wait();  // blocks until I/O finishes
/// ```
///
/// Thread-safe: `complete()` is called from interrupt context,
/// `wait()` from any kernel task.
pub struct IoCompletion {
    /// True when the I/O has finished.
    done: AtomicBool,
    /// 0 = success, negative = errno (e.g. -EIO).
    status: AtomicI32,
    /// In-flight delivery count (the walker-vs-abandon race fix).
    ///
    /// A completion walker takes a pending entry out of the device table
    /// under the table lock but DELIVERS (calls [`Self::complete`]) after
    /// dropping it. A waiter whose 10s deadline expires concurrently
    /// retires its entries via `abandon_pending_completion` — which scans
    /// the tables under the same locks and cannot see the already-taken
    /// entry. Without a handshake the waiter would return -ETIMEDOUT, its
    /// kernel-stack `IoCompletion` would be recycled, and the late
    /// `complete()` would fire a wake_up_all into freed stack memory —
    /// the wandering corruption behind ftest01's cross-file bad-verify.
    ///
    /// Protocol: the walker increments before dropping the table lock
    /// ([`Self::begin_delivery`]) and decrements after `complete()`
    /// ([`Self::end_delivery`]); `wait()` drains the count to zero before
    /// every return (its frame — and the completion with it — often dies
    /// at return), and abandon drains it before reporting -ETIMEDOUT.
    delivering: AtomicUsize,
    /// Device-truth token of the delivery that set `done` (the
    /// zero-serve guard): the DMA data-buffer pointer the DRIVER recorded
    /// in the pending entry, stamped by [`Self::complete_with_token`].
    ///
    /// 0 = the signal came from an internal path (bio cache hit,
    /// in-flight branch, dup-path re-settle) that did not go through a
    /// device completion walker. `wait()` drains deliveries before
    /// returning, so a subsequent [`Self::delivered_token`] load is
    /// stable. The waiter (bread_wait) compares the token against its own
    /// buffer: a mismatch means the walker delivered SOME OTHER chain's
    /// completion — the buffer's DMA may not have landed, so the waiter
    /// must NOT treat the data as valid (the no-journal ext4 root-lookup
    /// zero-serve family).
    token: AtomicUsize,
    /// Tasks sleeping for completion.
    wait_queue: WaitQueueHead,
}

impl IoCompletion {
    /// Create a new, not-done completion.
    pub const fn new() -> Self {
        Self {
            done: AtomicBool::new(false),
            status: AtomicI32::new(0),
            delivering: AtomicUsize::new(0),
            token: AtomicUsize::new(0),
            wait_queue: WaitQueueHead::new(),
        }
    }

    /// Delivery-protocol arm: called by a completion walker under the
    /// device pending-table lock, before the entry leaves the table.
    ///
    /// probe-slow: the increment is Relaxed. The ordering the protocol
    /// needs against `abandon_pending_completion` ("if the entry is gone
    /// from the table, the increment is already visible") is carried by
    /// the pending-table lock itself: the walker increments while holding
    /// the table lock, and abandon scans the table under the same lock —
    /// its lock ACQUIRE synchronizes with the walker's lock RELEASE, so
    /// the increment is ordered ahead of abandon's read without a fence
    /// in the RMW. Both call sites (PCI and MMIO walkers) hold the table
    /// lock across this call.
    pub fn begin_delivery(&self) {
        self.delivering.fetch_add(1, Ordering::Relaxed);
    }

    /// Delivery-protocol release: called after `complete()` returned.
    ///
    /// Release (kept from the original): `wait_deliveries` loads the
    /// count with Acquire, so observing the decrement must make
    /// `complete()`'s status store (Release, before this call) visible —
    /// a Relaxed decrement could publish "delivered" ahead of the status.
    pub fn end_delivery(&self) {
        self.delivering.fetch_sub(1, Ordering::Release);
    }

    /// Spin until every in-flight delivery of this completion has called
    /// `complete()` and released it. Returns false only if the bounded
    /// spin expired (a walker wedged mid-delivery) — callers log loudly;
    /// correctness no longer depends on the bound under the fixed wake
    /// discipline, but the residual case must stay visible.
    pub fn wait_deliveries(&self) -> bool {
        let mut spins = 0u64;
        while self.delivering.load(Ordering::Acquire) != 0 {
            core::hint::spin_loop();
            spins += 1;
            if spins >= 800_000_000 {
                return false;
            }
        }
        true
    }

    /// Mark completion as done with the given status (internal signal:
    /// not attributed to a device chain).
    ///
    /// Wakes all waiters. Safe to call from interrupt context
    /// (no allocation, no BKL).
    ///
    /// VIRTIO-WQ-1 (virtio-blk ABBA fix): callers must NOT hold a virtio
    /// driver lock — wake_up_all takes the wait-queue lock across
    /// wake_up_process for every waiter, and nesting that inside
    /// VIRTIO_PCI_BLK_LOCK (or the MMIO virtqueue lock) is the final6
    /// GNOME deadlock family. Debug builds panic at the violation point
    /// instead of wedging the machine.
    pub fn complete(&self, status: i32) {
        self.complete_with_token(status, 0);
    }

    /// Mark completion as done with the given status, stamped with the
    /// device-truth token of the chain whose completion is being
    /// delivered (the pending entry's DMA data-buffer pointer).
    ///
    /// Called by the completion walkers (PCI and MMIO) with the pending
    /// entry's data pointer. `bread_wait` compares [`Self::delivered_token`]
    /// against its own buffer and refuses to publish data whose DMA the
    /// delivery did not prove — a misattributed delivery (wrong pending
    /// entry fired by another chain's used-ring entry) must surface as a
    /// loud EIO, never as silent zeros (the no-journal ext4 root-lookup
    /// zero-serve family).
    pub fn complete_with_token(&self, status: i32, token: usize) {
        #[cfg(debug_assertions)]
        crate::drivers::virtio::assert_no_virtio_lock("IoCompletion::complete");
        self.status.store(status, Ordering::Release);
        self.token.store(token, Ordering::Release);
        self.done.store(true, Ordering::Release);
        self.wait_queue.wake_up_all();
    }

    /// Device-truth token of the delivery that set `done`. Only meaningful
    /// after `wait()` returned: the delivery-drain handshake guarantees the
    /// delivering walker finished, so the load is stable.
    pub fn delivered_token(&self) -> usize {
        self.token.load(Ordering::Acquire)
    }

    /// Block until completion is signaled. Returns the status code, or
    /// [`WAIT_TIMED_OUT`] if the bounded deadline expires first.
    ///
    /// Follows the standard BKL discipline: release BKL, schedule,
    /// re-acquire BKL.
    pub fn wait(&self) -> i32 {
        // SUBMIT-2X (lever E): bounded poll-before-sleep. A synchronous
        // depth-1 waiter has nothing else to run; the device completes
        // under KVM in the ~10-25 us the sleep/wake machinery itself
        // costs (schedule-out, IRQ wake on another CPU, schedule-in,
        // wait-queue teardown). Polling the done flag for a bounded
        // window first trades idle CPU for that whole path — the same
        // trade the reference kernel's polled / HIPRI modes make, here
        // applied to every sync I/O wait with a small fixed budget.
        // Budget: 1536 pause iterations ~= 14 us on the 3.7 GHz KVM rig
        // (each PAUSE ~35 cycles); completions slower than the budget
        // fall through to the sleeping loop unchanged. Preemption and
        // IRQs stay on: the completion IRQ itself interrupts the loop,
        // retires the chain, and the next load observes done.
        {
            const POLL_BUDGET: u32 = 1536;
            let mut i = 0u32;
            while i < POLL_BUDGET {
                if self.done.load(Ordering::Acquire) {
                    // Fall through to the wait loop below: its first
                    // check sees `done` and leaves through the common
                    // tail, which drains the deliveries. Returning here
                    // used to skip that drain (see the tail).
                    break;
                }
                core::hint::spin_loop();
                i += 1;
            }
        }
        let mut deadline_timer = 0u64; // 0 = not armed (or arm failed)
        let mut deadline_armed = false;
        let mut poll_fallback = false; // timer budget exhausted: 1-jiffy re-arms
        let mut deadline = 0u64;
        let result;
        loop {
            if self.done.load(Ordering::Acquire) {
                result = self.status.load(Ordering::Acquire);
                break;
            }

            let current = match crate::sched::current() {
                Some(task) => task,
                None => {
                    core::hint::spin_loop();
                    continue;
                }
            };

            // WEDGE fix (LTP inode02/ftest family): an unbounded
            // kernel-side wait is unkillable — signals are delivered only
            // on the return to userspace, so a lost completion wedged the
            // whole sweep. Bound the wait (10s of jiffies); a lost
            // completion then reports ETIMEDOUT and the syscall unwinds.
            //
            // GSD fix (10s-deadline UAF): returning with the I/O still
            // queued left the virtio pending tables holding a raw pointer
            // to this (usually stack-allocated) completion; later
            // completion walkers called complete() through freed stack
            // memory (wild wake_up_all -> KERNPANIC under gnome-session).
            // Before unwinding (see the deadline check below): (1) kick +
            // drain one last time — recovers lost-kick stalls; (2) abandon
            // our pending-table entries so nothing dereferences this
            // memory after we return. Callers must likewise NOT free the
            // I/O's DMA buffers on ETIMEDOUT.
            if !deadline_armed && !poll_fallback {
                deadline = crate::drivers::timer::get_jiffies()
                    .saturating_add(msecs_to_jiffies(10_000));
                // Arm a wakeup AT THE DEADLINE itself. The deadline check
                // below only runs after schedule() returns, so without this
                // timer a completion that never arrives (and no other wake)
                // would sleep forever — unkillable, and with no timeout
                // print: exactly the silent-strand shape behind the freed
                // kernel-stack completion fires (the r2/r4 rounds).
                let pid = crate::sched::get_current_pid();
                deadline_timer = crate::timer::add_timer_wakeup(deadline, pid);
                if deadline_timer != 0 {
                    deadline_armed = true;
                } else {
                    // Timer table full: degrade to per-iteration 1-jiffy
                    // re-arms (wait_buffer_io_done discipline) so the
                    // deadline check still runs.
                    poll_fallback = true;
                }
            }

            // Use prepare_to_wait to atomically set INTERRUPTIBLE and
            // add to queue, preventing lost-wakeup race.
            // might_sleep parity: a softirq-context caller parking here
            // is the count-migration leak's producer class (schedule()
            // now panics at the switch, SCHEDULE-ATOMIC).
            crate::interrupt::preempt::might_sleep_check("IoCompletion::wait");
            self.wait_queue.prepare_to_wait(current, false, true);

            // Recheck after setting state (waker may have fired)
            if self.done.load(Ordering::Acquire) {
                self.wait_queue.finish_wait(current);
                // R36-B2 (R8-5 NEW-C2 discipline, missed here): a complete()
                // that raced between prepare_to_wait and this recheck woke
                // and enqueued us while we never slept — take ourselves
                // back off the GRQ (no-op via on_rq guards otherwise) or
                // nr_running stays inflated until our next context switch.
                crate::sched::dequeue_task(&*current);
                result = self.status.load(Ordering::Acquire);
                break;
            }

            // Deadline check AFTER prepare_to_wait: we are about to sleep,
            // so this is the last point the deadline can abort without a
            // wake. A concurrent complete() between the recheck above and
            // here is caught by the loop-top check on the next iteration
            // only if we get woken — the deadline timer covers that too.
            //
            // NO-HEAL (2026-12-04): the old deadline leg kicked the device
            // and drained once more here and reported success when that
            // recovered it ("recovered by final kick/drain") — a retry of
            // a lost kick, i.e. the submission bug papered over at the
            // failure edge. The reference fails the request at its
            // timeout (blk-mq -> EIO); it does not re-kick. The final
            // WALK stays (delivering real landed completions before the
            // abandon is correctness, not recovery); the kick is gone.
            if (deadline_armed || poll_fallback)
                && crate::drivers::timer::get_jiffies() >= deadline
            {
                self.wait_queue.finish_wait(current);
                // Same R36-B2 compensation as the recheck exit: a racing
                // fire may have enqueued us between prepare and finish.
                crate::sched::dequeue_task(&*current);
                // Last consumption of real completions (no re-kick — the
                // device was kicked at submit; a completion that needs a
                // second kick is the kick producer's bug and surfaces as
                // the timeout below).
                crate::drivers::virtio::vw_report("async-deadline");
                crate::drivers::virtio::pci_process_async_completions();
                if self.done.load(Ordering::Acquire) {
                    crate::pr_err!("io_completion: completion landed unconsumed at deadline (walker lag) — delivered");
                    result = self.status.load(Ordering::Acquire);
                    break;
                }
                crate::pr_err!(
                    "io_completion: lost completion — reporting ETIMEDOUT (wedge fix)"
                );
                // Abandon our pending-table entries so nothing
                // dereferences this memory after we return (GSD fix).
                // This also waits out any walker delivery of OUR entries
                // that is still in flight (see `delivering`).
                crate::drivers::virtio::abandon_pending_completion(
                    self as *const _ as *mut _,
                );
                // The drained delivery may have completed us after the
                // re-check above — prefer the real status if so.
                if self.done.load(Ordering::Acquire) {
                    result = self.status.load(Ordering::Acquire);
                } else {
                    result = WAIT_TIMED_OUT;
                }
                break;
            }

            if poll_fallback {
                // Re-arm a 1-jiffy wake so the deadline check above runs
                // every jiffy even without a completion wake.
                let pid = crate::sched::get_current_pid();
                let dl = crate::drivers::timer::get_jiffies().saturating_add(1);
                let id = crate::timer::add_timer_wakeup(dl, pid);
                if id != 0 {
                    // R54: schedule() now restores the caller's SIE state;
                    // wait-path callers re-arm explicitly (semaphore.rs
                    // discipline) so ticks/IPIs reach this CPU across the
                    // wait loop.
                    crate::arch::cpu::restore_irq(true);
                    crate::sched::schedule();
                    crate::timer::del_timer(id);
                } else {
                    // Timer table STILL exhausted: never schedule() without
                    // a wake source — that is exactly the silent forever-
                    // sleep the deadline timer exists to prevent. Spin one
                    // bounded interval with interrupts enabled (so the
                    // completion walker can run) and re-check.
                    self.wait_queue.finish_wait(current);
                    crate::arch::cpu::restore_irq(true);
                    for _ in 0..100_000 {
                        core::hint::spin_loop();
                    }
                    continue;
                }
            } else {
                // NO-HEAL (2026-12-04): the 250 ms recover-wake arm is
                // deleted. It existed to re-drive the re-kick/rescue
                // legs during a silent delivery failure (a lost
                // interrupt engine kept the waiter asleep until the
                // 10 s deadline); keeping the wait alive through a dead
                // engine is exactly the masked-failure shape the
                // no-heal directive removes. A lost engine now
                // surfaces at the deadline as ETIMEDOUT with the
                // abandon protocol. Normal boots (IRQs working) never
                // observe the difference: completions wake this sleep.
                // R54: schedule() restores the caller's SIE state;
                // wait-path callers re-arm explicitly (semaphore.rs
                // discipline) so ticks/IPIs reach this CPU across the
                // wait loop.
                crate::arch::cpu::restore_irq(true);
                crate::sched::schedule();
            }

            self.wait_queue.finish_wait(current);

            // Waiter-side rescue (VW-EXT4LOCK wedge lesson, the sync
            // path's ftest01 fix applied to async): a wake whose data is
            // still pending can mean the used ring is ahead of the
            // completion walker AND no interrupt is coming (device idle,
            // softirq bits clear). Drain the lag ourselves before
            // re-sleeping — cheap when caught up, and it converts any
            // lost-IRQ engine into at most one extra 250 ms poll round
            // instead of a 10 s deadline batch stall.
            crate::drivers::virtio::pci_rescue_all_lagged();
        }
        if deadline_armed && deadline_timer != 0 {
            crate::timer::del_timer(deadline_timer);
        }
        // Frame-safety handshake on EVERY return path (the poll window
        // above falls through to the loop and so through here): a walker
        // may still be inside complete() or between complete() and
        // end_delivery(), and it owns a reference to `self`, which lives
        // on THIS stack frame or in a block the caller frees at return.
        // The poll window used to return here without this drain. The
        // direct-read path then freed its heap array of completions and
        // handed the block to its next request (or to any other
        // allocation) while the walker was still about to wake the queue
        // and decrement `delivering`: the decrement landed on the new
        // owner's count (0 - 1, and that owner's own wait spun out the
        // whole budget), and the wake took the list lock of memory that
        // was no longer a completion: a hard-interrupt spin on a garbage
        // lock word, with the completion CPU no longer servicing the
        // device and every other I/O waiter running into its 10 s
        // deadline.
        if !self.wait_deliveries() {
            crate::pr_err!("io_completion: delivery handoff overran spin budget");
        }
        result
    }

    /// Non-blocking check: returns Some(status) if done, None otherwise.
    pub fn try_wait(&self) -> Option<i32> {
        if self.done.load(Ordering::Acquire) {
            Some(self.status.load(Ordering::Acquire))
        } else {
            None
        }
    }

    /// Check if completion is done without returning status.
    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    /// Reset to initial (not-done) state for reuse.
    pub fn reset(&self) {
        self.done.store(false, Ordering::Release);
        self.status.store(0, Ordering::Release);
        self.token.store(0, Ordering::Release);
    }
}

/// Wait for all completions in a slice. Returns 0 if all succeeded,
/// or the first error encountered.
pub fn wait_for_all(completions: &[&IoCompletion]) -> i32 {
    let mut first_error = 0;
    for comp in completions {
        let status = comp.wait();
        if status < 0 && first_error == 0 {
            first_error = status;
        }
    }
    first_error
}
