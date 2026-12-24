//! The direct requests of an inode against the changes that remove its
//! blocks.
//!
//! The reference counts every direct request in `i_dio_count`
//! (`inode_dio_begin` to `inode_dio_end`), and a truncate or a punch
//! waits for the count (`inode_dio_wait`) before it frees a block: a
//! direct read holds the blocks it resolved until its device request is
//! done, and they have to stay the inode's for as long. A write of this
//! kernel runs its whole core under the ext4 big lock, as a truncate
//! does, so those two were in step already; a direct read takes no lock,
//! and nothing waited for it. LTP dio_truncate found that (2026-12-24):
//! sixteen readers against a file that was written, truncated and
//! written again, and one of them was handed the bytes another file had
//! put into the blocks the truncate freed under its request.
//!
//! One word on the inode, `Inode::dio_state`. Its low bits count the
//! requests in flight and its top bit is a gate. A direct read counts
//! itself before it reads the size and resolves its blocks, and stops
//! when the device has delivered. A truncate holds the gate, waits for
//! the count, frees the blocks and lifts the gate; a read that comes in
//! between waits for the gate, so none resolves blocks the truncate is
//! going to free. (The reference needs no gate: its truncate publishes
//! the new size before its wait, and a read that starts after that reads
//! the new size and resolves kept blocks only. The size the direct
//! readers of this kernel see is the cached copy of the inode, which is
//! refreshed when the truncate is over.)
//!
//! Who sleeps holds nothing the other side needs. The read waits for the
//! gate before it takes the lock of its description and before it
//! resolves a block. The truncate waits for the count before it takes
//! the big lock, because a counted read may sleep on that lock
//! (`extent::tree_read`). The gate is held across the big lock section
//! of the truncate, and a second truncate of the inode waits for the
//! gate, holding nothing.

use core::sync::atomic::Ordering;

use crate::fs::inode::Inode;

/// The gate: the top bit of the state word.
const GATE: u32 = 1 << 31;
/// The count: the bits under the gate.
const COUNT: u32 = GATE - 1;

/// The queue the three waits sleep on. One for every inode: a wake is
/// rare (a truncate), and a woken task asks its own inode's word again.
static DIO_WAIT: crate::process::wait::WaitQueueHead =
    crate::process::wait::WaitQueueHead::new();

/// Can this context sleep on the queue? The test the sleeping mutexes
/// make: a task that holds a spinlock, or no task at all, must not
/// sleep. Such a caller spins instead.
fn can_wait() -> bool {
    crate::sched::current().is_some() && crate::interrupt::preempt::preempt_count() == 0
}

/// A direct request in flight on the inode: `Inode::dio_begin` makes it,
/// and the count leaves with it.
#[must_use = "the request is counted until the guard is dropped"]
pub struct DioCounted<'a> {
    inode: &'a Inode,
}

/// The gate of an inode, held by a change that removes its blocks:
/// `gate` takes it, and it is lifted when the guard is dropped.
#[must_use = "the gate stays until the guard is dropped"]
pub struct DioGate<'a> {
    inode: &'a Inode,
}

/// Hold the gate of `inode`: the direct requests in flight finish
/// (`DioGate::wait`), and none begins until the guard is dropped. A
/// second caller waits for the first one's guard.
pub fn gate(inode: &Inode) -> DioGate<'_> {
    loop {
        let mut state = inode.dio_state.load(Ordering::Relaxed);
        while state & GATE == 0 {
            match inode.dio_state.compare_exchange_weak(
                state,
                state | GATE,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return DioGate { inode },
                Err(now) => state = now,
            }
        }
        wait_until(|| inode.dio_state.load(Ordering::Acquire) & GATE == 0);
    }
}

/// Sleep until `cond` holds. The condition is read again after the task
/// is on the queue, so a wake that comes in between is not lost.
fn wait_until(cond: impl Fn() -> bool) {
    if cond() {
        return;
    }
    if can_wait() {
        crate::wait_event!(&DIO_WAIT, cond());
    } else {
        while !cond() {
            core::hint::spin_loop();
        }
    }
}

impl Inode {
    /// Count a direct request of this inode. Taken before the size is
    /// read and the blocks are resolved; the count leaves when the
    /// guard is dropped.
    pub fn dio_begin(&self) -> DioCounted<'_> {
        loop {
            if let Some(counted) = self.dio_try_begin() {
                return counted;
            }
            wait_until(|| self.dio_state.load(Ordering::Acquire) & GATE == 0);
        }
    }

    /// The same without waiting: `None` while the gate is held.
    pub fn dio_try_begin(&self) -> Option<DioCounted<'_>> {
        let mut state = self.dio_state.load(Ordering::Relaxed);
        while state & GATE == 0 {
            if state & COUNT == COUNT {
                panic!(
                    "fs::dio: the count of the direct requests of inode {} is full",
                    self.ino
                );
            }
            match self.dio_state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(DioCounted { inode: self }),
                Err(now) => state = now,
            }
        }
        None
    }

    /// The direct requests of the inode in flight.
    pub fn dio_in_flight(&self) -> u32 {
        self.dio_state.load(Ordering::Acquire) & COUNT
    }

    /// Whether the gate of the inode is held.
    pub fn dio_gated(&self) -> bool {
        self.dio_state.load(Ordering::Acquire) & GATE != 0
    }
}

impl Drop for DioCounted<'_> {
    fn drop(&mut self) {
        let before = self.inode.dio_state.fetch_sub(1, Ordering::AcqRel);
        if before & COUNT == 0 {
            panic!(
                "fs::dio: a direct request of inode {} ended that was not counted",
                self.inode.ino
            );
        }
        // The last one: a truncate waits for exactly this.
        if before & COUNT == 1 {
            DIO_WAIT.wake_up_all();
        }
    }
}

impl DioGate<'_> {
    /// Wait until no direct request of the inode is in flight. Taken
    /// before the big lock of the filesystem: a request in flight may
    /// sleep on that lock.
    pub fn wait(&self) {
        wait_until(|| self.inode.dio_in_flight() == 0);
    }
}

impl Drop for DioGate<'_> {
    fn drop(&mut self) {
        let mut state = self.inode.dio_state.load(Ordering::Relaxed);
        while state & GATE != 0 {
            match self.inode.dio_state.compare_exchange_weak(
                state,
                state & !GATE,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(now) => state = now,
            }
        }
        // The reads held at the gate, and a second truncate waiting for
        // the gate, ask their conditions again.
        DIO_WAIT.wake_up_all();
    }
}
