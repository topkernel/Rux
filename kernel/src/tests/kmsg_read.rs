//! /proc/kmsg: a reader that must not wait, and one that can be ended.
//!
//! Regression (LTP proc01; every scan parked the boot the test ran in
//! until 2026-12-14): the read ignored O_NONBLOCK. A reader caught up
//! with the record ring waited in the poll loop for the next record for
//! ever, with a signal pending as well, so the process could not be
//! killed.
//!
//! The reads run in a kernel thread, not in the test runner: the runner
//! is the pid-0 context, and a wake timer armed for pid 0 wakes nobody,
//! so a read that waits in the runner would wait for ever. The runner
//! waits for the thread's result without sleeping itself, for a second
//! at most: a read that does not come back is a failed check, not a
//! suite that stops.

use super::{test_fail, test_group_start, test_pass, test_skip};
use crate::fs::file::{File, FileFlags};

const GROUP: &str = "kmsg read";
const EAGAIN: isize = crate::errno::constants::EAGAIN as isize;
/// The restart sentinel an interruptible wait ends with.
const ERESTARTSYS: isize = -512;
const SIGUSR1: i32 = 10;

const TEXT_AFTER: &[u8] = b"the record after EAGAIN";
const TEXT_LATE: &[u8] = b"the record that came while waiting";

/// What the reader thread is asked to do: the non-blocking bit, and
/// the text of the record it reads on to (0: none, 1, 2).
const NONBLOCK: u32 = 1;
const READ_TO_AFTER: u32 = 1 << 8;
const READ_TO_LATE: u32 = 2 << 8;

/// The reader thread's result: what its read returned, 1 when the
/// record it read on to came out, or `NOT_YET` while it is reading.
static READER_MODE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static READER_OUTCOME: core::sync::atomic::AtomicIsize =
    core::sync::atomic::AtomicIsize::new(NOT_YET);
const NOT_YET: isize = isize::MIN;
const NO_THREAD: isize = isize::MIN + 1;

/// A description carrying the /proc/kmsg stream, as procfs_open builds it.
fn kmsg_file(flags: u32) -> File {
    let file = File::new(FileFlags::new(flags));
    file.set_ops(&crate::printk::PROC_KMSG_OPS);
    file
}

/// Does the bytes read carry `text`? A record is the prefix line and
/// the text of one record.
fn carries(buf: &[u8], text: &[u8]) -> bool {
    buf.windows(text.len()).any(|w| w == text)
}

/// Put one record into the ring, at a level that is always kept.
fn emit(text: &str) {
    crate::printk::printk_ln(crate::printk::loglevel::KERN_NOTICE, format_args!("{}", text));
}

/// The reader thread: reads until the read returns nothing (EAGAIN, or
/// a code it ended with), or until the record it reads on to came out.
extern "C" fn kmsg_reader_fn(_arg: *mut core::ffi::c_void) -> i32 {
    use core::sync::atomic::Ordering;

    let mode = READER_MODE.load(Ordering::Acquire);
    let read_to = match mode >> 8 {
        1 => Some(TEXT_AFTER),
        2 => Some(TEXT_LATE),
        _ => None,
    };
    let flags = if mode & NONBLOCK != 0 {
        FileFlags::O_RDONLY | FileFlags::O_NONBLOCK
    } else {
        FileFlags::O_RDONLY
    };
    let reader = kmsg_file(flags);
    let mut buf = [0u8; 512];
    let mut outcome = -5; // EIO: the ring has more records than this
    for _ in 0..1_000_000 {
        let n = reader.read_slice(&mut buf);
        if n <= 0 {
            outcome = n;
            break;
        }
        if read_to.is_some_and(|text| carries(&buf[..n as usize], text)) {
            outcome = 1;
            break;
        }
    }
    READER_OUTCOME.store(outcome, Ordering::Release);
    0
}

fn start_reader(mode: u32) -> Option<&'static mut crate::process::task::Task> {
    use core::sync::atomic::Ordering;
    READER_MODE.store(mode, Ordering::Release);
    READER_OUTCOME.store(NOT_YET, Ordering::Release);
    crate::process::kthread::kthread_run(kmsg_reader_fn, core::ptr::null_mut(), "kmsgread")
}

/// A second of guest time, for `cond` to hold. No scheduler call from
/// the runner: the thread gets the processor by preemption.
fn wait_until(mut cond: impl FnMut() -> bool) -> bool {
    let start = crate::drivers::timer::get_jiffies();
    while !cond() && crate::drivers::timer::get_jiffies().saturating_sub(start) < 100 {}
    cond()
}

fn outcome_set() -> bool {
    READER_OUTCOME.load(core::sync::atomic::Ordering::Acquire) != NOT_YET
}

/// Collect a reader thread that returned; one still reading is left
/// alone (stopping it would wait for it).
fn collect(thread: &mut crate::process::task::Task) {
    let _ = crate::process::kthread::kthread_stop(thread);
}

/// Start a reader in `mode`, run it to its result, collect it.
fn run_reader(mode: u32) -> isize {
    match start_reader(mode) {
        Some(thread) => {
            wait_until(outcome_set);
            let outcome = READER_OUTCOME.load(core::sync::atomic::Ordering::Acquire);
            if outcome != NOT_YET {
                collect(thread);
            }
            outcome
        }
        None => NO_THREAD,
    }
}

pub fn test_kmsg_read() {
    test_group_start(GROUP);

    // A reader that must not wait: every call returns one record until
    // the ring is caught up, and then EAGAIN. A record that arrives
    // afterwards is the next one it gets.
    let drained = run_reader(NONBLOCK);
    if drained == NO_THREAD {
        test_skip(GROUP, "kthread spawn failed");
        return;
    }
    let caught_up = drained == -EAGAIN;
    let mut got = false;
    if caught_up {
        emit("kmsg read: the record after EAGAIN");
        got = run_reader(NONBLOCK | READ_TO_AFTER) == 1;
    }
    if caught_up && got {
        test_pass("a reader that must not wait gets EAGAIN");
    } else {
        test_fail(
            GROUP,
            &alloc::format!(
                "caught_up={} got={} (the drain ended with {})",
                caught_up, got, drained,
            ),
        );
    }

    // A reader that waits is released by a record. The reader parks, its
    // poll timer wakes it twice and finds nothing for it, and then the
    // record arrives.
    let mut released = false;
    let mut note = alloc::format!("kthread spawn failed");
    if let Some(thread) = start_reader(READ_TO_LATE) {
        let parked = wait_until(|| {
            thread.state().is_interruptible() || outcome_set()
        });
        // Two ticks with the reader parked and nothing for it.
        let start = crate::drivers::timer::get_jiffies();
        while crate::drivers::timer::get_jiffies().saturating_sub(start) < 2 {}
        let outcome = READER_OUTCOME.load(core::sync::atomic::Ordering::Acquire);
        if parked && outcome == NOT_YET {
            emit("kmsg read: the record that came while waiting");
            wait_until(outcome_set);
            let outcome = READER_OUTCOME.load(core::sync::atomic::Ordering::Acquire);
            released = outcome == 1;
            note = alloc::format!("the read of the waiting reader returned {}", outcome);
            if outcome != NOT_YET {
                collect(thread);
            }
        } else {
            note = alloc::format!(
                "parked={} with the reader's result {} before the record",
                parked, outcome,
            );
            if outcome != NOT_YET {
                collect(thread);
            }
        }
    }
    if released {
        test_pass("a reader that waits is released by a record");
    } else {
        test_fail(GROUP, &note);
    }

    // A reader that waits ends when it is sent a signal: the read returns
    // the restart sentinel (on the way out to user mode the signal path
    // restarts the read, or reports EINTR).
    let mut ended = false;
    let mut note = alloc::format!("kthread spawn failed");
    if let Some(thread) = start_reader(0) {
        let parked = wait_until(|| {
            thread.state().is_interruptible() || outcome_set()
        });
        let sent = crate::signal::send_signal(thread.pid(), SIGUSR1);
        wait_until(outcome_set);
        let outcome = READER_OUTCOME.load(core::sync::atomic::Ordering::Acquire);
        if outcome != NOT_YET {
            collect(thread);
        }
        ended = parked && sent.is_ok() && outcome == ERESTARTSYS;
        if !ended {
            note = alloc::format!(
                "parked={} sent={:?} with the reader's result {}",
                parked, sent, outcome,
            );
        }
    }
    if ended {
        test_pass("a reader that waits ends when it is sent a signal");
    } else {
        test_fail(GROUP, &note);
    }
}
