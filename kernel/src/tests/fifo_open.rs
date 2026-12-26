//! A blocking open of a FIFO counts its end before it waits for the other
//! end.
//!
//! A reader that blocks waits for a writer, and a writer that blocks waits
//! for a reader (the reference's `fifo_open` and `wait_for_partner`). The
//! open counted its end after the wait: a reader waited for a writer and
//! the writer for the reader, neither was counted, and both slept for good
//! (LTP pipeio, killed at the time limit of the runner in every run; a
//! writer that did not block found no reader and answered ENXIO). The boot
//! task of the suite takes the end that blocks; a kernel thread looks at
//! the count while the boot task is inside its open and opens the other
//! end. If the open of the boot task does not come back, the thread opens
//! both ends and closes them, so that a row fails instead of the suite
//! hanging. The thread gets the processor only while the boot task
//! sleeps, and the boot task runs again only while the thread is parked:
//! the thread parks on a gate that the boot task wakes, with a timer of
//! its own as the bound.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::fifo::{fifo_open_file, forget, peer_for, FIFO_OPS};
use crate::fs::file::{File, FileFlags};
use crate::process::wait::WaitQueueHead;

const GROUP: &str = "fifo-open";
/// The registry entries of this test use a file-system number of their own.
const FS: u64 = 0xF1F1;
const READ: u32 = FileFlags::O_RDONLY;
const WRITE: u32 = FileFlags::O_WRONLY;
const NB: u32 = FileFlags::O_NONBLOCK;
/// The bound of the waits of this test, in jiffies. What is waited for
/// comes at once; the bound only shows when a row is about to fail.
const SOON: u64 = 20;

/// The queue the kernel thread parks on; the boot task wakes it when its
/// open came back.
static GATE: WaitQueueHead = WaitQueueHead::new();

/// What the kernel thread of a case does while the boot task is inside its
/// open. Static: the boot task may already be asleep in the open when the
/// thread reads it.
struct Plan {
    /// The FIFO the boot task opens.
    ino: AtomicU8,
    /// The end the boot task opens: 0 the read end, 1 the write end.
    end: AtomicU8,
    /// 0: the thread opens the other end and keeps it open. 1: the thread
    /// opens the other end and closes it at once. 2: the thread opens
    /// nothing, the other end is open already.
    kind: AtomicU8,
    /// The thread saw the end of the boot task counted.
    counted: AtomicBool,
    /// The open of the boot task came back.
    done: AtomicBool,
    /// The thread is through with this case.
    gone: AtomicBool,
    /// The open of the boot task did not come back and the thread brought
    /// it back by opening both ends.
    rescued: AtomicBool,
}

static PLAN: Plan = Plan {
    ino: AtomicU8::new(0),
    end: AtomicU8::new(0),
    kind: AtomicU8::new(0),
    counted: AtomicBool::new(false),
    done: AtomicBool::new(false),
    gone: AtomicBool::new(false),
    rescued: AtomicBool::new(false),
};

fn close(file: &Arc<File>) {
    let _ = FIFO_OPS.close.unwrap()(file);
}

/// Yield the processor until `ready` holds, for at most `jiffies`.
fn spin_until(jiffies: u64, ready: impl Fn() -> bool) -> bool {
    let start = crate::drivers::timer::get_jiffies();
    while !ready() {
        if crate::drivers::timer::get_jiffies().saturating_sub(start) >= jiffies {
            return false;
        }
        crate::sched::yield_cpu();
    }
    true
}

/// Park the kernel thread that calls it on the gate until `wake()` holds
/// (the boot task stores what it waits for and wakes the gate), for at
/// most `jiffies`: a timer of the thread wakes it. The thread that waits
/// in a loop of yields keeps the processor, and the boot task of the
/// suite, woken by the thread, never runs. Without a timer the thread
/// does not park (nothing would bring it back).
fn park_until(jiffies: u64, wake: impl Fn() -> bool) {
    let Some(cur) = crate::sched::current() else {
        return;
    };
    let timer = crate::timer::add_timer_wakeup(
        crate::drivers::timer::get_jiffies() + jiffies,
        crate::sched::get_current_pid(),
    );
    GATE.prepare_to_wait(cur, false, true);
    // Re-check after registering (the lost-wakeup discipline).
    if timer != 0 && !wake() {
        // R54: re-arm IRQs across the schedule so the timer reaches this CPU.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
    }
    GATE.finish_wait(cur);
    if timer != 0 {
        crate::timer::del_timer(timer);
    }
}

extern "C" fn partner(_arg: *mut core::ffi::c_void) -> i32 {
    let peer = peer_for(FS, PLAN.ino.load(Ordering::Acquire) as u64);
    let end = PLAN.end.load(Ordering::Acquire);
    let kind = PLAN.kind.load(Ordering::Acquire);
    // The end the thread opens, without blocking: the other one.
    let other = if end == 0 { WRITE | NB } else { READ | NB };
    let mut held: Option<Arc<File>> = None;
    if kind != 2 {
        // The end of the boot task is counted before its open waits.
        let seen = spin_until(SOON, || {
            let counted = if end == 0 { peer.readers() } else { peer.writers() };
            counted == 1
        });
        PLAN.counted.store(seen, Ordering::Release);
        if seen {
            // The other end, opened without blocking, finds its partner.
            if let Ok(file) = fifo_open_file(&peer, other) {
                if kind == 1 {
                    close(&file);
                } else {
                    held = Some(file);
                }
            }
        }
    }
    // The boot task comes back from its open, stores it and wakes the
    // gate; it runs only while this thread is parked.
    park_until(SOON, || PLAN.done.load(Ordering::Acquire));
    if !PLAN.done.load(Ordering::Acquire) {
        // The open of the boot task did not come back: open both ends
        // and close them, whatever it waits for.
        PLAN.rescued.store(true, Ordering::Release);
        if let Ok(file) = fifo_open_file(&peer, FileFlags::O_RDWR | NB) {
            close(&file);
        }
    }
    if let Some(file) = held {
        close(&file);
    }
    PLAN.gone.store(true, Ordering::Release);
    0
}

/// The boot task opens `end` (0 the read end, 1 the write end) of the FIFO
/// `ino` with a blocking open while the thread does what `kind` says
/// (Plan::kind). Returns false when the thread could not be made.
fn blocking_open(ino: u64, end: u8, kind: u8) -> Option<Result<Arc<File>, i32>> {
    let peer = peer_for(FS, ino);
    PLAN.ino.store(ino as u8, Ordering::Release);
    PLAN.end.store(end, Ordering::Release);
    PLAN.kind.store(kind, Ordering::Release);
    for flag in [&PLAN.counted, &PLAN.done, &PLAN.gone, &PLAN.rescued] {
        flag.store(false, Ordering::Release);
    }
    if crate::process::kthread::kthread_run(partner, core::ptr::null_mut(), "fifo_partner").is_none() {
        test_skip(GROUP, "the kernel thread of the test could not be made");
        return None;
    }
    let flags = if end == 0 { READ } else { WRITE };
    let file = fifo_open_file(&peer, flags);
    PLAN.done.store(true, Ordering::Release);
    GATE.wake_up_all();
    spin_until(SOON, || PLAN.gone.load(Ordering::Acquire));
    Some(file)
}

/// The rows of an open that came back: one pass row, or a fail row with
/// the errno.
fn came_back(name: &str, file: &Result<Arc<File>, i32>) {
    match file {
        Ok(f) => {
            test_pass(name);
            close(f);
        }
        Err(e) => test_fail(name, &format!("errno {}", -e)),
    }
}

/// A case where the thread opens the other end and keeps it: the end of
/// the boot task was counted before it waited, and its open came back.
fn counted_and_back(what: &str, ino: u64, end: u8) {
    let Some(file) = blocking_open(ino, end, 0) else {
        return;
    };
    let counted = PLAN.counted.load(Ordering::Acquire) && !PLAN.rescued.load(Ordering::Acquire);
    let name = format!("a {what} that blocks is counted before it waits");
    if counted {
        test_pass(&name);
    } else {
        test_fail(&name, "the thread did not see the count");
    }
    came_back(
        &format!("the open of a {what} that blocks comes back when the other end opens"),
        &file,
    );
}

/// A blocking open of `end` comes back at once while the other end is
/// open.
fn no_wait(what: &str, ino: u64, end: u8) {
    let peer = peer_for(FS, ino);
    // The ends open already, without blocking. A writer without blocking
    // needs a reader, so when the boot task is the reader a reader comes
    // first and stays open under the writer.
    let mut open: Vec<Arc<File>> = Vec::new();
    let wanted: &[u32] = if end == 0 { &[READ | NB, WRITE | NB] } else { &[READ | NB] };
    for flags in wanted {
        match fifo_open_file(&peer, *flags) {
            Ok(f) => open.push(f),
            Err(e) => {
                test_skip(what, &format!("the open end answered errno {}", -e));
                for f in &open {
                    close(f);
                }
                return;
            }
        }
    }
    let Some(file) = blocking_open(ino, end, 2) else {
        for f in &open {
            close(f);
        }
        return;
    };
    let name = format!("a {what} that blocks does not wait while the other end is open");
    if PLAN.rescued.load(Ordering::Acquire) {
        test_fail(&name, "the open waited");
        if let Ok(f) = &file {
            close(f);
        }
    } else {
        came_back(&name, &file);
    }
    for f in &open {
        close(f);
    }
}

pub fn test_fifo_open() {
    test_group_start(GROUP);

    // A writer that does not block answers ENXIO and is not counted.
    let peer = peer_for(FS, 1);
    let enxio = fifo_open_file(&peer, WRITE | NB);
    if enxio.is_err() && peer.writers() == 0 && peer.readers() == 0 {
        test_pass("a writer that does not block is ENXIO and is not counted");
    } else {
        test_fail("a writer that does not block is ENXIO and is not counted", "counted");
    }

    counted_and_back("reader", 2, 0);
    counted_and_back("writer", 3, 1);

    // A writer that opens without blocking and closes at once brings the
    // open of a reader back (the wait is for the number of opens to move),
    // and the reader then reads the end of its file.
    let Some(file) = blocking_open(4, 0, 1) else {
        forget(FS, 1);
        return;
    };
    let name = "the open of a reader that blocks comes back when a writer opens and closes at once";
    let came = !PLAN.rescued.load(Ordering::Acquire);
    match &file {
        Ok(f) => {
            if came {
                test_pass(name);
            } else {
                test_fail(name, "the thread brought it back");
            }
            let mut byte = [0u8; 1];
            let n = (FIFO_OPS.read.unwrap())(f, &mut byte);
            if came && n == 0 {
                test_pass("that reader reads the end of its file: no writer is open");
            } else {
                test_fail("that reader reads the end of its file: no writer is open", &format!("read {}", n));
            }
            close(f);
        }
        Err(e) => test_fail(name, &format!("errno {}", -e)),
    }

    no_wait("reader", 5, 0);
    no_wait("writer", 6, 1);

    for ino in 1..=6 {
        forget(FS, ino);
    }
}
