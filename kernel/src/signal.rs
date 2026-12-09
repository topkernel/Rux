//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Signal Handling Mechanism
//!
//!
//! Core Concepts:
//! - `struct signal_struct`: Signal handling descriptor
//! - `struct sigpending`: Pending signal queue
//! - `struct sigaction`: Signal handling action
//! - Signal sending (kill) and processing (do_signal)
//!
//! Zero-unsafe (mainline minimal-first collection, 2026-11-27): the
//! UAPI handler type, the queue's Send/Sync declaration, the trap-frame
//! edge, the POD frame template, the file-dentry slot read and the
//! trap.S entry symbol live in the root audited file
//! `crate::boot_edges` (INV-SIG-* families). The remaining blocks'
//! callees (TaskBorrow::from_raw, ptrace::ptrace_stop,
//! Task::address_space_arc) are safe framework fns — their former
//! unsafe wrappers were dropped, not moved.

#![forbid(unsafe_code)]

use crate::safety::bytes as cbytes;
use crate::sync::rwlock::RwSpinlock;
use core::sync::atomic::{AtomicU64, Ordering};
extern crate alloc;
use alloc::boxed::Box;
use crate::process::task::TaskState;

/// Signal number type
pub type SigType = i32;

/// Standard signal definitions (1-31)
///
#[repr(i32)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum Signal {
    /// SIGHUP - Hangup
    SIGHUP = 1,
    /// SIGINT - Interrupt (Ctrl+C)
    SIGINT = 2,
    /// SIGQUIT - Quit
    SIGQUIT = 3,
    /// SIGILL - Illegal instruction
    SIGILL = 4,
    /// SIGTRAP - Breakpoint trap
    SIGTRAP = 5,
    /// SIGABRT - Abnormal termination
    SIGABRT = 6,
    /// SIGBUS - Bus error
    SIGBUS = 7,
    /// SIGFPE - Floating-point exception
    SIGFPE = 8,
    /// SIGKILL - Force kill (cannot be caught/ignored)
    SIGKILL = 9,
    /// SIGUSR1 - User-defined signal 1
    SIGUSR1 = 10,
    /// SIGSEGV - Segmentation fault
    SIGSEGV = 11,
    /// SIGUSR2 - User-defined signal 2
    SIGUSR2 = 12,
    /// SIGPIPE - Broken pipe
    SIGPIPE = 13,
    /// SIGALRM - Timer
    SIGALRM = 14,
    /// SIGTERM - Terminate
    SIGTERM = 15,
    /// SIGSTKFLT - Stack fault
    SIGSTKFLT = 16,
    /// SIGCHLD - Child process status changed
    SIGCHLD = 17,
    /// SIGCONT - Continue
    SIGCONT = 18,
    /// SIGSTOP - Stop (cannot be caught/ignored)
    SIGSTOP = 19,
    /// SIGTSTP - Terminal stop (Ctrl+Z)
    SIGTSTP = 20,
    /// SIGTTIN - Background read
    SIGTTIN = 21,
    /// SIGTTOU - Background write
    SIGTTOU = 22,
    /// SIGURG - Urgent data on socket
    SIGURG = 23,
    /// SIGXCPU - CPU time limit exceeded
    SIGXCPU = 24,
    /// SIGXFSZ - File size limit exceeded
    SIGXFSZ = 25,
    /// SIGVTALRM - Virtual timer expired
    SIGVTALRM = 26,
    /// SIGPROF - Profiling timer expired
    SIGPROF = 27,
    /// SIGWINCH - Window size change
    SIGWINCH = 28,
    /// SIGIO - I/O now possible
    SIGIO = 29,
    /// SIGPWR - Power failure
    SIGPWR = 30,
    /// SIGSYS - Bad system call
    SIGSYS = 31,
}

/// Real-time signal range (32-64)
pub const SIGRTMIN: i32 = 32;
pub const SIGRTMAX: i32 = 64;

/// Signal set (sigset_t)
///
/// Uses 64-bit signal set, can represent 64 signals
pub type SigSet = u64;

/// Signal mask operation modes
///
pub mod sigprocmask_how {
    pub const SIG_BLOCK: i32 = 0;     // Add signals to block mask
    pub const SIG_UNBLOCK: i32 = 1;   // Remove signals from block mask
    pub const SIG_SETMASK: i32 = 2;   // Set new block mask
}

/// Signal flags
///
/// ...
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub struct SigFlags(u64);

impl SigFlags {
    pub const SA_NOCLDSTOP: u64 = 0x00000001;  // Don't send SIGCHLD when child stops
    pub const SA_NOCLDWAIT: u64 = 0x00000002;  // Don't create zombie on child exit
    pub const SA_SIGINFO: u64 = 0x00000004;    // Provide extra info
    pub const SA_ONSTACK: u64 = 0x08000000;    // Use alternate stack
    pub const SA_RESTART: u64 = 0x10000000;    // Restart system call
    pub const SA_NODEFER: u64 = 0x40000000;    // Don't block self during handler
    pub const SA_RESETHAND: u64 = 0x80000000;  // Reset to default after handling
    #[cfg_attr(not(any(feature = "x86_64", feature = "aarch64")), allow(dead_code))] // riscv64 has no SA_RESTORER
    pub const SA_RESTORER: u64 = 0x04000000;   // x86_64/aarch64 ABI: sa_restorer
                                              // is valid (unused on riscv64)

    pub fn new(flags: u64) -> Self {
        Self(flags)
    }

    pub fn bits(&self) -> u64 {
        self.0
    }
}

/// Signal handling action
///
#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum SigActionKind {
    /// Default handling
    Default = 0,
    /// Ignore signal
    Ignore = 1,
    /// Catch signal (handler function pointer)
    Handler = 2,
}

/// Signal handler function type
///
/// The `unsafe extern "C" fn` type definition lives in the root audited
/// file (crate::boot_edges, INV-SIG-HANDLER-1); the re-export keeps the
/// historical `crate::signal::SigHandler` path.
pub use crate::boot_edges::SigHandler;

/// sigaction structure
///
/// RISC-V has no SA_RESTORER: the rt_sigaction user ABI carries no
/// sa_restorer field at all, and the kernel ALWAYS returns from handlers
/// through its own trampoline (Linux uses the vDSO stub; we map a fixed
/// SIGTRAMP_BASE page).
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SigAction {
    /// Signal handler function pointer
    pub sa_handler: usize,
    /// Signal flags
    pub sa_flags: SigFlags,
    /// Signal mask
    pub sa_mask: u64,
    /// Userspace restorer (x86_64/aarch64 SA_RESTORER ABI; always 0 on
    /// riscv64, where the kernel-owned SIGTRAMP page is the only return
    /// path — on aarch64 it is the fallback for restorer-less callers)
    pub sa_restorer: usize,
}

impl SigAction {
    /// Create default sigaction
    pub fn new() -> Self {
        Self {
            sa_handler: SigAction::default_handler() as usize,
            sa_flags: SigFlags::new(0),
            sa_mask: 0,
            sa_restorer: 0,
        }
    }

    /// Create ignore action
    pub fn ignore() -> Self {
        Self {
            sa_handler: SigAction::ignore_handler() as usize,
            sa_flags: SigFlags::new(0),
            sa_mask: 0,
            sa_restorer: 0,
        }
    }

    /// Create handler action
    pub fn handler(handler: SigHandler, flags: SigFlags) -> Self {
        Self {
            sa_handler: handler as usize,
            sa_flags: flags,
            sa_mask: 0,
            sa_restorer: 0,
        }
    }

    /// Default handler address
    fn default_handler() -> usize {
        SigActionKind::Default as usize
    }

    /// Ignore handler address
    fn ignore_handler() -> usize {
        SigActionKind::Ignore as usize
    }

    /// Get action type
    pub fn action(&self) -> SigActionKind {
        if self.sa_handler == SigAction::default_handler() as usize {
            SigActionKind::Default
        } else if self.sa_handler == SigAction::ignore_handler() as usize {
            SigActionKind::Ignore
        } else {
            SigActionKind::Handler
        }
    }

    /// Check if has custom handler
    pub fn has_handler(&self) -> bool {
        self.action() == SigActionKind::Handler
    }
}

/// Pending signal set
///
#[repr(C)]
pub struct SigPending {
    /// Pending signal bitmap (64-bit, supports signals 1-64)
    pub signal: AtomicU64,
    /// Signal info queue (for saving siginfo)
    /// For standard signals, only one is saved
    /// For real-time signals, multiple can be queued
    pub queue: SigQueue,
}

/// Signal queue backed by Spinlock<VecDeque<SigInfo>>
///
/// Every access takes the lock with `lock_irqsave`. The queue is also
/// taken from hardirq context — a high-resolution timer that expires in
/// the clock interrupt (`timer::expire_hres_inline`) delivers its
/// SIGEV_SIGNAL right there — so a plain-lock holder interrupted by its
/// own CPU's timer interrupt re-enters `enqueue` and spins on the lock
/// it holds, at IF=0, forever (the rs `--timer` storm's
/// `DEADLOCK: spinlock stuck` in `SigPending::add`). The reference's
/// siglock is taken with irqs disabled for the same reason
/// (`posix_timer_fn` runs under `spin_lock_irqsave(&timr->it_lock)`).
pub struct SigQueue {
    inner: crate::sync::spinlock::Spinlock<alloc::collections::VecDeque<SigInfo>>,
}

// Send/Sync are declared in the root audited file (crate::boot_edges,
// INV-SIG-QUEUE-1 — all access serialized by the inner Spinlock).

impl SigQueue {
    pub const fn new() -> Self {
        Self {
            inner: crate::sync::spinlock::Spinlock::new(alloc::collections::VecDeque::new()),
        }
    }

    /// Check if queue is empty
    pub fn is_empty(&self) -> bool {
        self.inner.lock_irqsave().is_empty()
    }

    /// Take the queue with room for one more entry.
    ///
    /// A deque at capacity is replaced by a bigger one BEFORE the lock is
    /// taken again, and the old buffer is released after the section: no
    /// allocator call runs inside the irqsave section (the 115th
    /// discipline — a container growth under such a section took the
    /// allocator's class lock with interrupts off).
    fn lock_with_room(
        &self,
    ) -> crate::sync::spinlock::SpinlockIrqGuard<'_, alloc::collections::VecDeque<SigInfo>> {
        use alloc::collections::VecDeque;
        loop {
            let mut q = self.inner.lock_irqsave();
            if q.len() < q.capacity() {
                return q;
            }
            let cap = q.capacity().max(8) * 2;
            drop(q);
            let mut bigger: VecDeque<SigInfo> = VecDeque::with_capacity(cap);
            let mut q = self.inner.lock_irqsave();
            // Another enqueuer may have grown the queue meanwhile; the
            // replacement is installed only when every entry fits it
            // without an allocation.
            if q.len() < bigger.capacity() {
                bigger.append(&mut *q);
                let old = core::mem::replace(&mut *q, bigger);
                drop(q);
                drop(old);
                continue;
            }
            drop(q);
        }
    }

    /// Enqueue: Add signal info to queue tail
    pub fn enqueue(&self, info: SigInfo) {
        self.lock_with_room().push_back(info);
    }

    /// Dequeue: Remove signal info from queue head
    pub fn dequeue(&self) -> Option<SigInfo> {
        self.inner.lock_irqsave().pop_front()
    }

    /// Peek at queue head signal info (without removing)
    pub fn peek(&self) -> Option<SigInfo> {
        self.inner.lock_irqsave().front().cloned()
    }
}

impl SigPending {
    /// Create new pending signal set
    pub fn new() -> Self {
        Self {
            signal: AtomicU64::new(0),
            queue: SigQueue::new(),
        }
    }

    /// Add signal (standard signals keep one, real-time signals can queue)
    pub fn add(&self, sig: i32) {
        if sig < 1 || sig > 64 {
            return;
        }

        // Distinguish standard and real-time signals
        if sig < SIGRTMIN {
            // Standard signals (1-31): only set bitmap, don't queue
            let mask = 1u64 << (sig - 1);
            self.signal.fetch_or(mask, Ordering::AcqRel);
        } else {
            // Real-time signals (32-64): both queue and set bitmap
            let mask = 1u64 << (sig - 1);
            self.signal.fetch_or(mask, Ordering::AcqRel);

            // Add to queue (for sigqueue syscall)
            let info = SigInfo::new(sig, si_code::SI_USER, 0, 0);
            self.queue.enqueue(info);
        }
    }

    /// Add signal with info (for sigqueue)
    pub fn add_info(&self, info: SigInfo) {
        let sig = info.si_signo;
        if sig < 1 || sig > 64 {
            return;
        }

        // Set bitmap
        let mask = 1u64 << (sig - 1);
        self.signal.fetch_or(mask, Ordering::AcqRel);

        // Real-time signals need queuing
        if sig >= SIGRTMIN {
            self.queue.enqueue(info);
        } else {
            // Standard signals coalesce to one pending instance — keep the
            // LATEST siginfo (e.g. SIGCHLD exit status) so an SA_SIGINFO
            // handler sees the most recent child state. Linux mirrors this:
            // the bitmap collapses duplicates while the queued info carries
            // the payload the delivery frame needs.
            let mut queue = self.queue.lock_with_room();
            queue.retain(|i| i.si_signo != sig);
            queue.push_back(info);
        }
    }

    /// Peek at the queued siginfo for a signal WITHOUT consuming it.
    ///
    /// Delivery-path helper: the frame builder needs the payload (e.g.
    /// SIGCHLD si_status/si_code) while the signal stays pending until
    /// the disposition completes.
    pub fn peek_info(&self, sig: i32) -> Option<SigInfo> {
        let queue = self.queue.inner.lock_irqsave();
        queue.iter().find(|i| i.si_signo == sig).copied()
    }

    /// Queued real-time signal count (Linux's per-sigqueue-alloc
    /// sigpending accounting, approximated per task). Consulted by the
    /// send path against RLIMIT_SIGPENDING before queueing an RT signal
    /// with a user-class si_code (LTP tgkill02: rlimit 0 + blocked
    /// SIGRTMIN must yield EAGAIN).
    pub fn rt_queued_count(&self) -> usize {
        let queue = self.queue.inner.lock_irqsave();
        queue.iter().filter(|i| i.si_signo >= SIGRTMIN).count()
    }

    /// Remove signal (from bitmap and queue)
    pub fn remove(&self, sig: i32) {
        if sig < 1 || sig > 64 {
            return;
        }

        let mask = 1u64 << (sig - 1);

        // Drop every queued siginfo for this signal number: RT FIFO
        // entries (old behavior popped only from the head) and the single
        // coalesced standard-signal entry alike, so a consumed SIGCHLD
        // never leaks its payload into a later delivery.
        {
            let mut queue = self.queue.inner.lock_irqsave();
            queue.retain(|i| i.si_signo != sig);
        }

        // Clear bitmap
        self.signal.fetch_and(!mask, Ordering::AcqRel);
    }

    /// Check if signal is pending
    pub fn has(&self, sig: i32) -> bool {
        if sig < 1 || sig > 64 {
            return false;
        }
        let mask = 1u64 << (sig - 1);
        (self.signal.load(Ordering::Acquire) & mask) != 0
    }

    /// Get first pending signal (from bitmap)
    pub fn first(&self) -> Option<i32> {
        let signals = self.signal.load(Ordering::Acquire);
        if signals == 0 {
            return None;
        }
        // Find lowest set bit
        let sig = signals.trailing_zeros() as i32 + 1;
        Some(sig)
    }

    /// Get first pending signal that is not blocked by the given mask
    pub fn first_unmasked(&self, mask: u64) -> Option<i32> {
        let signals = self.signal.load(Ordering::Acquire);
        let deliverable = signals & !mask;
        if deliverable == 0 {
            return None;
        }
        let sig = deliverable.trailing_zeros() as i32 + 1;
        Some(sig)
    }

    /// Get first pending signal's detailed info (from queue)
    pub fn first_info(&self) -> Option<SigInfo> {
        self.queue.dequeue()
    }

    /// Clear all signals
    pub fn clear(&self) {
        self.signal.store(0, Ordering::Release);
        // Clear queue
        while self.queue.dequeue().is_some() {}
    }

    /// Get all pending signals (bitmap)
    pub fn get_all(&self) -> u64 {
        self.signal.load(Ordering::Acquire)
    }

    /// Atomically dequeue one specific signal: clears its bitmap bit and
    /// removes the matching queued SigInfo (if any). Used by
    /// rt_sigtimedwait/sigwait, which CONSUME the signal instead of
    /// letting the delivery path run a handler.
    pub fn remove_one(&self, sig: i32) -> Option<SigInfo> {
        let bit = 1u64 << ((sig as u32) - 1);
        let mut queue = self.queue.inner.lock_irqsave();
        self.signal.fetch_and(!bit, Ordering::AcqRel);
        if let Some(pos) = queue.iter().position(|i| i.si_signo == sig) {
            return queue.remove(pos);
        }
        None
    }
}

/// Signal handling structure
///
#[repr(C)]
#[derive(Debug)]
pub struct SignalStruct {
    /// Action for each signal (64 signals)
    /// Use RwLock for interior mutability (needed for Arc sharing)
    action: RwSpinlock<[SigAction; 64]>,
    /// Signal mask
    pub mask: AtomicU64,
    /// Whether this process is a child subreaper (init-style reaper)
    pub is_child_subreaper: core::sync::atomic::AtomicBool,
    /// PR_SET_TIMERSLACK value in nanoseconds (default 50 us). Linux keeps
    /// this per task_struct, inherited across fork and reset to the default
    /// by PR_SET_TIMERSLACK(0). Stored on the shared signal struct so every
    /// thread of the group sees writes, which matches LTP's single-threaded
    /// prctl09 usage; the value only feeds sleep-deadline rounding.
    pub timer_slack_ns: core::sync::atomic::AtomicU64,
    /// The "default" timerslack PR_SET_TIMERSLACK(0) resets the current
    /// value to (Linux task_struct default_timer_slack_ns). At fork the
    /// child's default becomes the parent's CURRENT value (kernel/fork.c
    /// copy_process: p->default_timer_slack_ns = current->timer_slack_ns),
    /// so a forked child that resets its slack lands on the inherited
    /// value, not the boot 50 us — LTP prctl08 "Child process" case.
    pub timer_slack_default_ns: core::sync::atomic::AtomicU64,
    /// exit_group in progress: every member of the group must die with
    /// THIS status (Linux signal_group_exit). Without it, the SIGKILL
    /// that exit_group uses to stop siblings makes the group LEADER die
    /// as "killed by signal 9" — a clean exit(0) from a non-leader
    /// thread then reported TBROK "Test killed!" (LTP mq_notify03).
    pub group_exiting: core::sync::atomic::AtomicBool,
    pub group_exit_code: core::sync::atomic::AtomicI32,
    /// Where the threads of the group park in wait4/waitid until a child
    /// of any of them exits or stops (the reference's
    /// signal->wait_chldexit). One queue for the whole group: the exit
    /// paths wake it without walking the thread ring.
    pub wait_chldexit: crate::process::wait::WaitQueueHead,
}

impl SignalStruct {
    /// Create new signal handling structure
    pub fn new() -> Self {
        let mut actions = [SigAction::new(); 64];

        // Set default actions
        actions[Signal::SIGKILL as usize - 1] = SigAction::new();  // SIGKILL: default kill
        actions[Signal::SIGSTOP as usize - 1] = SigAction::new();  // SIGSTOP: default stop

        // SIGCHLD default ignore
        actions[Signal::SIGCHLD as usize - 1] = SigAction::ignore();

        Self {
            action: RwSpinlock::new(actions),
            mask: AtomicU64::new(0),
            is_child_subreaper: core::sync::atomic::AtomicBool::new(false),
            timer_slack_ns: core::sync::atomic::AtomicU64::new(50_000),
            timer_slack_default_ns: core::sync::atomic::AtomicU64::new(50_000),
            group_exiting: core::sync::atomic::AtomicBool::new(false),
            group_exit_code: core::sync::atomic::AtomicI32::new(0),
            wait_chldexit: crate::process::wait::WaitQueueHead::new(),
        }
    }

    /// Set signal handling action
    pub fn set_action(&self, sig: i32, action: SigAction) -> Result<(), ()> {
        if sig < 1 || sig > 64 {
            return Err(());
        }

        // SIGKILL and SIGSTOP cannot be caught or ignored
        if sig == Signal::SIGKILL as i32 || sig == Signal::SIGSTOP as i32 {
            return Err(());
        }

        let mut actions = self.action.write();
        actions[(sig - 1) as usize] = action;
        Ok(())
    }

    /// CLONE_CLEAR_SIGHAND (kernel flush_signal_handlers(t, 0), called
    /// from copy_sighand): reset every signal disposition that is not
    /// SIG_IGN to SIG_DFL, clearing flags and mask. Used by glibc's
    /// posix_spawn (via clone3) to give the spawn helper a clean signal
    /// state without a helper syscall — the flag rides along CLONE_VM
    /// where the child cannot run sigaction code before exec. SIG_IGN
    /// dispositions SURVIVE (reference passes force_default=0: "Reset
    /// all signal handler not set to SIG_IGN to SIG_DFL"); SIGCHLD is
    /// NOT special-cased.
    pub fn reset_all_handlers_default(&self) {
        let mut actions = self.action.write();
        for a in actions.iter_mut() {
            let keep_ign = a.action() == SigActionKind::Ignore;
            *a = if keep_ign { SigAction::ignore() } else { SigAction::new() };
        }
    }

    /// Get signal handling action
    pub fn get_action(&self, sig: i32) -> Option<SigAction> {
        if sig < 1 || sig > 64 {
            return None;
        }
        let actions = self.action.read();
        Some(actions[(sig - 1) as usize])
    }

    /// Compute the /proc/[pid]/status SigIgn and SigCgt mask pair in one
    /// lock hold: SigIgn has a bit per signal disposed to SIG_IGN, SigCgt
    /// a bit per signal with a user handler installed.
    pub fn ign_cgt_masks(&self) -> (u64, u64) {
        let actions = self.action.read();
        let mut ign = 0u64;
        let mut cgt = 0u64;
        for (i, a) in actions.iter().enumerate() {
            match a.action() {
                SigActionKind::Ignore => ign |= 1u64 << i,
                SigActionKind::Handler => cgt |= 1u64 << i,
                SigActionKind::Default => {}
            }
        }
        (ign, cgt)
    }

    /// Add signal mask
    pub fn add_mask(&self, sig: i32) {
        if sig < 1 || sig > 64 {
            return;
        }
        let mask = 1u64 << (sig - 1);
        self.mask.fetch_or(mask, Ordering::AcqRel);
    }

    /// Remove signal mask
    pub fn remove_mask(&self, sig: i32) {
        if sig < 1 || sig > 64 {
            return;
        }
        let mask = 1u64 << (sig - 1);
        self.mask.fetch_and(!mask, Ordering::AcqRel);
    }

    /// Check if signal is masked
    pub fn is_masked(&self, sig: i32) -> bool {
        if sig < 1 || sig > 64 {
            return false;
        }
        let mask = 1u64 << (sig - 1);
        (self.mask.load(Ordering::Acquire) & mask) != 0
    }

    /// Reset signal handlers to SIG_DFL on execve (POSIX requirement)
    ///
    /// POSIX: "Signals set to the default action shall be set to the default
    /// for the new process image. Signals set to be caught by the calling
    /// process shall be set to the default action. Signals set to SIG_IGN
    /// shall be set to SIG_IGN."
    ///
    /// If `force_default` is true, even SIG_IGN handlers are reset (used by
    /// some privileged exec paths).
    pub fn flush_handlers(&self, force_default: bool) {
        let mut actions = self.action.write();
        for i in 0..64 {
            let sig = (i + 1) as i32;
            // SIGKILL and SIGSTOP cannot be caught/ignored, skip
            if sig == Signal::SIGKILL as i32 || sig == Signal::SIGSTOP as i32 {
                continue;
            }
            if !force_default && actions[i].action() == SigActionKind::Ignore {
                continue;  // Preserve SIG_IGN across exec
            }
            actions[i] = SigAction::new();  // Reset to SIG_DFL
        }
    }
}

impl Clone for SignalStruct {
    fn clone(&self) -> Self {
        // Read the actions and create a new RwLock with copied data
        let actions = self.action.read();
        Self {
            action: RwSpinlock::new(*actions),
            mask: AtomicU64::new(self.mask.load(Ordering::Acquire)),
            // Linux copy_signal() does NOT inherit the subreaper flag at
            // fork — only the cached has_child_subreaper bit derives from
            // the parent (fork.c: p->signal->has_child_subreaper =
            // real_parent's has_child_subreaper || is_child_subreaper).
            // Our reparent walk checks each ancestor's is_child_subreaper
            // directly (exit.rs), so leaving the child's flag clear keeps
            // both semantics: the child is not itself a subreaper, but its
            // orphans still climb to the subreaper ancestor — LTP prctl03
            // expects GET to return 0 in a forked child.
            is_child_subreaper: core::sync::atomic::AtomicBool::new(false),
            timer_slack_ns: core::sync::atomic::AtomicU64::new(
                self.timer_slack_ns.load(Ordering::Acquire),
            ),
            // fork.c copy_process: the child's DEFAULT slack is the
            // parent's CURRENT slack (not the parent's default).
            timer_slack_default_ns: core::sync::atomic::AtomicU64::new(
                self.timer_slack_ns.load(Ordering::Acquire),
            ),
            group_exiting: core::sync::atomic::AtomicBool::new(false),
            group_exit_code: core::sync::atomic::AtomicI32::new(0),
            // A forked process starts with no waiter.
            wait_chldexit: crate::process::wait::WaitQueueHead::new(),
        }
    }
}

/// Signal info structure
///
/// Signal info structure (siginfo_t), 128 bytes matching Linux ABI.
///
/// Layout on RISC-V (little-endian):
///   [0..4]   si_signo   i32
///   [4..8]   si_errno   i32  (always 0 for kernel-generated)
///   [8..12]  si_code    i32
///   [12..16] _pad0      i32
///   [16..24] _sifields._kill.si_pid   i32 (+ padding)
///   [24..32] _sifields._kill.si_uid   u32 (+ padding)
///   [32..128] remaining union/padding  96 bytes
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SigInfo {
    pub si_signo: i32,
    pub si_errno: i32,
    pub si_code: i32,
    _pad0: i32,
    // _sifields union starts at offset 16. _kill layout:
    //   si_pid @16 (i32), si_uid @20 (u32) — review IPC-M15: si_uid used
    //   to sit at 24 (one word too far).
    pub si_pid: i32,
    pub si_uid: u32,
    // _sigchld continues with si_status @24 (i32) — was written at 32.
    // Remaining 104 bytes to reach 128 total.
    _rest: [u8; 104],
}

impl SigInfo {
    /// Create new signal info
    pub fn new(signo: i32, code: i32, pid: u32, uid: u32) -> Self {
        Self {
            si_signo: signo,
            si_errno: 0,
            si_code: code,
            _pad0: 0,
            si_pid: pid as i32,
            si_uid: uid,
            _rest: [0u8; 104],
        }
    }

    /// Store the si_value payload (siginfo offset 24, 8 bytes — sival_int
    /// or sival_ptr) as sent by the rt_sigqueueinfo caller. SA_SIGINFO
    /// handlers and sigwaitinfo consumers read it verbatim.
    pub fn set_value_bytes(&mut self, bytes: &[u8; 8]) {
        self._rest[..8].copy_from_slice(bytes);
    }

    /// Synchronous fault siginfo (Linux force_sig_fault semantics):
    /// si_code is a fault class (SEGV_*/BUS_*/ILL_*/FPE_* or SI_KERNEL)
    /// and si_addr carries the faulting address. The kernel siginfo
    /// _sigfault layout puts the 8-byte _addr at offset 16 — the same
    /// words si_pid/si_uid occupy in the kill layout, so the address is
    /// stored through those fields.
    ///
    /// This is LOAD-BEARING for any SEGV handler that maps memory at the
    /// faulting address (userfaultfd-style demand paging — OpenHarmony
    /// FFRT arenas, Boehm/JSC GC guard pages, LTP mmap05): without
    /// si_addr the handler cannot know which page to install and the
    /// faulting instruction retries into the same fault forever (the OH
    /// 0x7ff1 arena fault-loop family, arena-mmap lane 2026-11-14).
    pub fn fault(signo: i32, code: i32, addr: u64) -> Self {
        let mut info = Self::new(signo, code, 0, 0);
        info.si_pid = (addr & 0xFFFF_FFFF) as i32;
        info.si_uid = (addr >> 32) as u32;
        info
    }

    /// Create child process exit signal info
    pub fn child(pid: u32, uid: u32, status: i32) -> Self {
        let mut info = Self::new(Signal::SIGCHLD as i32, 1, pid, uid);
        // si_status lives at _sifields offset 8 → absolute offset 24
        // (the start of _rest; review IPC-M15: it used to land at 32).
        info._rest[..4].copy_from_slice(&status.to_le_bytes());
        info
    }

    /// Create the SIGCHLD siginfo a parent's SA_SIGINFO handler must see
    /// when a child exits (Linux do_notify_parent semantics).
    ///
    /// - `raw_exit >= 0`: normal exit → si_code = CLD_EXITED,
    ///   si_status = (code & 0xFF) << 8 (the waitpid WSTATUS encoding, so
    ///   WEXITSTATUS(si_status) == code and waitid consumers work).
    /// - `raw_exit < 0`: signal death → si_code = CLD_DUMPED when a core
    ///   was dumped, else CLD_KILLED; si_status = the plain signal number
    ///   (no core bit — the distinction rides on si_code; e.g. toybox
    ///   timeout computes 128+WTERMSIG from si_status).
    pub fn child_exit(pid: u32, uid: u32, raw_exit: i32, core_dumped: bool) -> Self {
        // si_status semantics (waitid SIGCHLD): the raw 0-255 exit code
        // for CLD_EXITED (not the shifted wait status — sys_exit already
        // pre-shifted the code into bits 8-15, so shift back down), or
        // the signal number for CLD_KILLED/CLD_DUMPED.
        let (code, status) = if raw_exit >= 0 {
            (si_code::CLD_EXITED, ((raw_exit as u32) >> 8) & 0xFF)
        } else {
            let sig = (-(raw_exit as i64)) as u32 & 0x7F;
            let c = if core_dumped { si_code::CLD_DUMPED } else { si_code::CLD_KILLED };
            (c, sig)
        };
        let mut info = Self::new(Signal::SIGCHLD as i32, code, pid, uid);
        info._rest[..4].copy_from_slice(&status.to_le_bytes());
        info
    }
}

/// Code values used by kill syscall
pub mod si_code {
    /// Signal sent by user (kill)
    pub const SI_USER: i32 = 0;
    /// Signal sent by kernel
    pub const SI_KERNEL: i32 = 0x80;
    /// Signal sent by tkill/tgkill (and glibc raise(), which is tgkill)
    pub const SI_TKILL: i32 = -6;
    /// Signal sent by rt_sigqueueinfo/sigqueue
    pub const SI_QUEUE: i32 = -1;
    /// Signal sent by POSIX timer expiry
    pub const SI_TIMER: i32 = -2;
    /// Signal sent by POSIX message queue notification (mq_notify).
    /// UAPI value is -3 (asm-generic/siginfo.h); -4 is SI_ASYNCIO — the
    /// mixup failed every SA_SIGINFO check of mq notify payloads (LTP
    /// pidns30/pidns31 compare si_code against SI_MESGQ).
    pub const SI_MESGQ: i32 = -3;
    /// Child process exited
    pub const CLD_EXITED: i32 = 1;
    /// Child process killed
    pub const CLD_KILLED: i32 = 2;
    /// Child process abnormal termination
    pub const CLD_DUMPED: i32 = 3;
    /// Child process traced/stopped (SIGCHLD si_code; si_status = stop sig)
    pub const CLD_STOPPED: i32 = 5;
    /// Child process continued (SIGCHLD si_code; si_status = SIGCONT)
    pub const CLD_CONTINUED: i32 = 6;
    /// SEGV: address not mapped (bad_area / SEGV_MAPERR)
    pub const SEGV_MAPERR: i32 = 1;
    /// SEGV: invalid permissions (SEGV_ACCERR)
    pub const SEGV_ACCERR: i32 = 2;
    /// BUS: nonexistent address (SIGBUS on a truncated file mapping —
    /// the reference's filemap_fault past-EOF force_sig_bus code)
    pub const BUS_ADRERR: i32 = 2;
    /// SIGTRAP: process trace trap — a trap-flag single step (the
    /// reference's send_sigtrap with DR_STEP, read by a tracer through
    /// PTRACE_GETSIGINFO)
    pub const TRAP_TRACE: i32 = 2;
}

// ============================================================================
// Signal Frame Structures
// ============================================================================

/// RISC-V sigcontext structure
///
/// Layout matches `struct sigcontext` from `arch/riscv/include/uapi/asm/sigcontext.h`.
#[cfg(feature = "riscv64")]
/// The sc_regs field maps to `struct user_regs_struct` (32 u64 values):
///   [0]=pc, [1]=ra, [2]=sp, [3]=gp, [4]=tp, [5]=t0, ..., [31]=t6
#[cfg(feature = "riscv64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SigContext {
    /// General-purpose registers: [pc, ra, sp, gp, tp, t0-t6, s0-s11, a0-a7] (32 entries)
    pub sc_regs: [u64; 32],
    /// Floating-point registers f0-f31, directly after sc_regs — the
    /// RISC-V uapi sigcontext has NO sstatus field between them; the old
    /// extra sc_status shifted the FP state 8 bytes off the ABI (review
    /// M-03). sstatus is stashed in SignalFrame.reserved[3] instead.
    /// Width note: the reference union __riscv_fp_state is sized by
    /// __riscv_q_ext_state (f[64] + fcsr + reserved = 528 bytes), but
    /// the KERNEL and glibc both access the D layout — fcsr at
    /// sc+512 — which this field order keeps (see the q_tail below).
    pub sc_fpregs: [u64; 32],
    /// Floating-point control and status register (D-layout position:
    /// sc+512, where save_fp_state/glibc both put it)
    pub sc_fcsr: u64,
    /// Q-extension tail (264 bytes) — RESERVED, never written by Rux.
    /// The reference sigcontext is 784 bytes (256 regs + the
    /// q-sized FP union); sc_fcsr above ends at 520, so this tail
    /// grows the rt_sigframe to the reference's footprint. This is
    /// the riscv64 twin of the x86_64 fpstate reservation: the frame
    /// must reserve every byte Linux reserves below ss_top or a
    /// signal handler runs closer to the sigaltstack top than the ABI
    /// promises (the huks-wedge Edge-B class — a handler's over-read
    /// past ss_top that lands harmlessly inside Linux's reserved FP
    /// bytes faults under a short frame).
    pub sc_q_tail: [u8; 264],
}

#[cfg(feature = "riscv64")]
impl Default for SigContext {
    fn default() -> Self {
        Self { sc_regs: [0u64; 32], sc_fpregs: [0u64; 32], sc_fcsr: 0, sc_q_tail: [0; 264] }
    }
}

#[cfg(feature = "riscv64")]
impl SigContext {
    pub fn new() -> Self {
        Self::default()
    }
}

// Layout assertions (riscv64 ABI): regs at 0, f0..f31 at 256, fcsr at
// 512 (the D layout the reference kernel's save_fp_state and glibc
// both use), sigcontext 784 bytes — the reference footprint (256 +
// q-sized FP union 528), reached via the reserved q tail.
#[cfg(feature = "riscv64")]
const _: () = {
    assert!(core::mem::offset_of!(SigContext, sc_fpregs) == 256);
    assert!(core::mem::offset_of!(SigContext, sc_fcsr) == 512);
    assert!(core::mem::size_of::<SigContext>() == 784);
};

/// aarch64 sigcontext — arm64 uapi shape: fault_address, the 31 GPRs,
/// sp, pc, pstate, then the 4KB extension-record block.
///
/// The extension block mirrors the reference arm64 ABI exactly: it
/// starts at offset 0x120 (8 bytes of ABI padding follow pstate at
/// 0x118, because the block is 16-byte aligned — an fpsimd_context's
/// vregs are only stp/ldp-reachable at 16-byte granularity), and holds
/// a list of tagged records `{ u32 magic, u32 size, payload }`,
/// terminated by a null record (magic 0). Stage-2 fills one record:
/// the fpsimd_context (live v0-v31 + fpsr/fpcr) at offset 0 of the
/// block, exactly like the reference `fpsimd_signal_preserve`.
#[cfg(feature = "aarch64")]
#[repr(C, align(16))]
#[derive(Debug, Copy, Clone)]
pub struct SigReservedBlock([u8; 4096]);

#[cfg(feature = "aarch64")]
impl Default for SigReservedBlock {
    fn default() -> Self {
        Self([0u8; 4096])
    }
}

/// arm64 extension-record header (`struct _aarch64_ctx`)
#[cfg(feature = "aarch64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct Aarch64Ctx {
    pub magic: u32,
    pub size: u32,
}

/// Extension-record magics (arm64 uapi sigcontext.h)
#[cfg(feature = "aarch64")]
pub mod aarch64_ctx_magic {
    /// FPSIMD register state record
    pub const FPSIMD: u32 = 0x4650_8001;
    /// ESR_ELx exception context record (not written by Rux today)
    pub const ESR: u32 = 0x4553_5201;
    /// Additional context (SVE pointer) record (not written today)
    pub const EXTRA: u32 = 0x4558_5401;
}

/// fpsimd_context record: `_aarch64_ctx` head followed by
/// `struct user_fpsimd_state` — 32 x 128-bit vregs, fpsr, fpcr.
/// Total size 0x210 (528 bytes); must sit 16-byte aligned inside the
/// sigcontext reserved block.
#[cfg(feature = "aarch64")]
#[repr(C, align(16))]
#[derive(Debug, Copy, Clone)]
pub struct FpsimdContext {
    /// Record header: { magic = FPSIMD, size = 0x210 }
    pub head: Aarch64Ctx,
    /// v0..v31 (32 x 128-bit, little-endian halves)
    pub vregs: [u64; 64],
    /// FPSR
    pub fpsr: u32,
    /// FPCR
    pub fpcr: u32,
}

#[cfg(feature = "aarch64")]
impl FpsimdContext {
    /// sizeof(struct fpsimd_context) — the value written to head.size
    pub const SIZE: u32 = core::mem::size_of::<FpsimdContext>() as u32;

    /// All-zero state (fresh-task image)
    pub const fn zeroed() -> Self {
        Self {
            head: Aarch64Ctx { magic: 0, size: 0 },
            vregs: [0; 64],
            fpsr: 0,
            fpcr: 0,
        }
    }
}

#[cfg(feature = "aarch64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SigContext {
    /// FAR at fault time
    pub fault_address: u64,
    /// x0..x30
    pub regs: [u64; 31],
    /// stack pointer
    pub sp: u64,
    /// program counter
    pub pc: u64,
    /// PSTATE
    pub pstate: u64,
    /// 4KB extension-record block (fpsimd_context here; 16-aligned,
    /// padded from 0x118 — see the struct doc)
    pub reserved: SigReservedBlock,
}

#[cfg(feature = "aarch64")]
impl Default for SigContext {
    fn default() -> Self {
        Self {
            fault_address: 0,
            regs: [0u64; 31],
            sp: 0,
            pc: 0,
            pstate: 0,
            reserved: SigReservedBlock::default(),
        }
    }
}

#[cfg(feature = "aarch64")]
impl SigContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write the fpsimd_context record at the head of the extension
    /// block and terminate the list (null record right after). The
    /// reference kernel writes exactly this pair.
    pub fn set_fpsimd(&mut self, fpsimd: &FpsimdContext) {
        let bytes = cbytes::bytes_of_mut(&mut self.reserved.0);
        bytes[..core::mem::size_of::<FpsimdContext>()]
            .copy_from_slice(cbytes::bytes_of(fpsimd));
        // null terminator immediately after the record
        let after = core::mem::size_of::<FpsimdContext>();
        bytes[after..after + core::mem::size_of::<Aarch64Ctx>()].fill(0);
    }

    /// Read the fpsimd_context record back out of the extension block
    /// (returns None when the block holds no FPSIMD record — a handler
    /// that swapped ucontexts, or a forged frame).
    pub fn get_fpsimd(&self) -> Option<FpsimdContext> {
        let mut off: usize = 0;
        let bytes = cbytes::bytes_of(&self.reserved.0);
        while off + core::mem::size_of::<Aarch64Ctx>() <= bytes.len() {
            let head: Aarch64Ctx = cbytes::read_at(bytes, off)?;
            if head.magic == 0 || head.size == 0 {
                return None; // terminator / empty
            }
            if head.magic == aarch64_ctx_magic::FPSIMD
                && head.size == FpsimdContext::SIZE
                && off + head.size as usize <= bytes.len()
            {
                return cbytes::read_at(bytes, off); // size validated above
            }
            off = off.checked_add(head.size as usize)?; // skip unknown records
        }
        None
    }
}

/// aarch64 ucontext — arm64 uapi field order: the sigmask (+ its
/// 120-byte glibc padding) sits BETWEEN uc_stack and uc_mcontext, and
/// uc_mcontext lands at offset 176 (0xB0, 16-aligned). glibc SA_SIGINFO
/// handlers and swapcontext readers take register state at that fixed
/// offset; the riscv-style mcontext-first order would put the GPR array
/// where glibc reads the sigmask.
#[cfg(feature = "aarch64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct UContext {
    pub uc_flags: u64,
    pub uc_link: u64,
    pub uc_stack: SignalStack,
    pub uc_sigmask: u64,
    __unused: [u8; 120],
    pub uc_mcontext: SigContext,
}

#[cfg(feature = "aarch64")]
impl UContext {
    pub fn new() -> Self {
        Self {
            uc_flags: 0,
            uc_link: 0,
            uc_stack: SignalStack::new(),
            uc_sigmask: 0,
            __unused: [0u8; 120],
            uc_mcontext: SigContext::new(),
        }
    }
}

/// aarch64 rt_sigframe — arm64: { siginfo, ucontext }, handler entered
/// with lr = restorer (glibc/musl always pass sa_restorer; restorer-less
/// raw-syscall callers fall back to the kernel SIGTRAMP page) and
/// x0=sig, x1=&info, x2=&uc per AAPCS64.
#[cfg(feature = "aarch64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SignalFrame {
    /// signal info
    pub info: SigInfo,
    /// user context
    pub uc: UContext,
}

#[cfg(feature = "aarch64")]
impl SignalFrame {
    pub const fn size() -> usize {
        core::mem::size_of::<SignalFrame>()
    }
}

// Layout assertions (arm64 ABI): sigcontext extension block at 0x120,
// ucontext mcontext at 176, siginfo 128 bytes, fpsimd record 0x210.
#[cfg(feature = "aarch64")]
const _: () = {
    assert!(core::mem::offset_of!(SigContext, reserved) == 0x120);
    assert!(core::mem::size_of::<SigContext>() == 0x1120);
    assert!(core::mem::offset_of!(UContext, uc_mcontext) == 176);
    assert!(core::mem::size_of::<SigInfo>() == 128);
    assert!(core::mem::size_of::<FpsimdContext>() == 0x210);
    assert!(core::mem::size_of::<SignalStack>() == 24);
};

/// User context - register state saved during signal handling
///
/// Layout matches `struct ucontext` from `arch/riscv/include/uapi/asm/ucontext.h`:
///   uc_flags, uc_link, uc_stack, uc_sigmask, __unused, uc_mcontext
#[cfg(feature = "riscv64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct UContext {
    /// Flags
    pub uc_flags: u64,
    /// Link to next ucontext (for swapcontext)
    pub uc_link: u64,
    /// Signal stack (stack_t layout: ss_sp, ss_flags, ss_size)
    pub uc_stack: SignalStack,
    /// Signal context (RISC-V registers) — MUST sit at uc+40: the kernel
    /// ABI (asm/ucontext.h) puts uc_mcontext directly after uc_stack;
    /// glibc SA_SIGINFO handlers and libgcc unwinders read registers at
    /// this fixed offset. The old field order inserted uc_sigmask+padding
    /// between them, so every handler saw the signal MASK where the
    /// register array should be (garbage pointers → the whole abort
    /// family).
    pub uc_mcontext: SigContext,
    /// Signal mask (sigset_t = 1 × u64 on RV64 with 64 signals) — after
    /// mcontext per the ABI.
    pub uc_sigmask: u64,
    /// Padding to 1024 bits of sigset space.
    __unused: [u8; 120],
}

#[cfg(feature = "riscv64")]
impl UContext {
    /// Create new user context
    pub fn new() -> Self {
        Self {
            uc_flags: 0,
            uc_link: 0,
            uc_stack: SignalStack::new(),
            uc_sigmask: 0,
            __unused: [0u8; 120],
            uc_mcontext: SigContext::new(),
        }
    }
}

/// Signal stack (stack_t / struct sigaltstack)
///
/// Layout matches Linux: ss_sp, ss_flags, ss_size
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SignalStack {
    /// Stack start address
    pub ss_sp: u64,
    /// Stack flags
    pub ss_flags: i32,
    /// Stack size
    pub ss_size: u64,
}

impl SignalStack {
    /// Create new signal stack
    pub fn new() -> Self {
        Self {
            ss_sp: 0,
            ss_flags: 0,
            ss_size: 0,
        }
    }

    /// Check if disabled
    pub fn is_disabled(&self) -> bool {
        (self.ss_flags as u32 & crate::signal::ss_flags::SS_DISABLE) != 0
    }

    /// Check if on stack
    pub fn is_on_stack(&self) -> bool {
        (self.ss_flags as u32 & crate::signal::ss_flags::SS_ONSTACK) != 0
    }
}

/// Signal stack flags
pub mod ss_flags {
    /// Disable signal stack
    pub const SS_ONSTACK: u32 = 0x00000001;
    /// Disable signal stack
    pub const SS_DISABLE: u32 = 0x00000002;
    /// Auto-disable flag
    pub const SS_AUTODISABLE: u32 = 0x00000004;
}

/// Signal stack minimum size
pub const SIGSTKSZ: usize = 8192;
/// Signal stack minimum size
pub const MINSIGSTKSZ: usize = 2048;

/// Signal frame - constructed on user stack (riscv64 layout)
///
#[cfg(feature = "riscv64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SignalFrame {
    /// Reserved words (alignment and magic)
    pub reserved: [u64; 4],
    /// Signal info
    pub info: SigInfo,
    /// User context
    pub uc: UContext,
    /// Trampoline code (8 bytes for RISC-V: li a7,139 + ecall)
    pub trampoline: [u8; 8],
}

#[cfg(feature = "riscv64")]
impl SignalFrame {
    /// Calculate total size of signal frame
    pub const fn size() -> usize {
        core::mem::size_of::<SignalFrame>()
    }
}

// ============================================================================
// x86_64 rt_sigframe (Linux x86_64 user ABI)
// ============================================================================

/// x86_64 sigcontext (`uc_mcontext`).
///
/// NOTE (bring-up layout): all fields are full u64s per the pinned x86_64
/// port plan. The strict Linux ABI packs cs/gs/fs (+__pad0) into one 8-byte
/// word (sizeof(sigcontext) = 256, glibc's CSGSFS greg); this layout is 8
/// u64s longer (272). Register words r8..cr2 share their ABI offsets, so
/// glibc's greg-indexed accesses are unaffected; the divergence only shows
/// up if user code reads mcontext fields PAST fs directly, or dereferences
/// fpstate_ptr (0 here — FP state is a bring-up stretch goal).
#[cfg(feature = "x86_64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SigContext {
    pub r8: u64, pub r9: u64, pub r10: u64, pub r11: u64,
    pub r12: u64, pub r13: u64, pub r14: u64, pub r15: u64,
    pub rdi: u64, pub rsi: u64, pub rbp: u64, pub rbx: u64,
    pub rdx: u64, pub rax: u64, pub rcx: u64, pub rsp: u64,
    pub rip: u64,
    pub eflags: u64,
    pub cs: u64, pub gs: u64, pub fs: u64,
    pub err: u64, pub trapno: u64, pub oldmask: u64, pub cr2: u64,
    /// Pointer to the fpstate area (0 = none; bring-up placeholder)
    pub fpstate_ptr: u64,
    pub reserved: [u64; 8],
}

#[cfg(feature = "x86_64")]
impl SigContext {
    fn zeroed() -> Self {
        Self {
            r8: 0, r9: 0, r10: 0, r11: 0, r12: 0, r13: 0, r14: 0, r15: 0,
            rdi: 0, rsi: 0, rbp: 0, rbx: 0, rdx: 0, rax: 0, rcx: 0, rsp: 0,
            rip: 0, eflags: 0, cs: 0, gs: 0, fs: 0,
            err: 0, trapno: 0, oldmask: 0, cr2: 0,
            fpstate_ptr: 0,
            reserved: [0; 8],
        }
    }
}

/// x86_64 stack_t: ss_sp, ss_flags(i32 + pad), ss_size = 24 bytes
#[cfg(feature = "x86_64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct X86StackT {
    pub ss_sp: u64,
    pub ss_flags: i32,
    pub _pad: i32,
    pub ss_size: u64,
}

/// x86_64 ucontext_t: flags, link, stack(24), mcontext(272), sigmask(128)
#[cfg(feature = "x86_64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct UContext {
    pub uc_flags: u64,
    pub uc_link: u64,
    pub uc_stack: X86StackT,
    pub uc_mcontext: SigContext,
    /// sigset_t = 8 × u64 (kernel ABI; word 0 is the live mask)
    pub uc_sigmask: [u64; 16],
}

#[cfg(feature = "x86_64")]
impl UContext {
    fn zeroed() -> Self {
        Self {
            uc_flags: 0,
            uc_link: 0,
            uc_stack: X86StackT { ss_sp: 0, ss_flags: 0, _pad: 0, ss_size: 0 },
            uc_mcontext: SigContext::zeroed(),
            uc_sigmask: [0; 16],
        }
    }
}

/// x86_64 rt_sigframe — built on the user stack:
/// `pretcode, pad, ucontext, siginfo, retcode[]`
#[cfg(feature = "x86_64")]
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct SignalFrame {
    /// Handler `ret` pops this: userspace restorer (SA_RESTORER, the
    /// glibc path) or the in-frame kernel trampoline below.
    pub pretcode: u64,
    pub _pad: u64,
    pub uc: UContext,
    pub info: SigInfo,
    /// Classic trampoline: `mov rax, 15; syscall` (rt_sigreturn, NR 15)
    pub retcode: [u8; 16],
}

#[cfg(feature = "x86_64")]
impl SignalFrame {
    /// mov rax, 15 (48 c7 c0 0f 00 00 00); syscall (0f 05)
    const TRAMPOLINE: [u8; 9] = [0x48, 0xc7, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05];

    /// Calculate total size of signal frame
    pub const fn size() -> usize {
        core::mem::size_of::<SignalFrame>()
    }
}

/// Signal handling related constants
pub mod consts {
    /// Alternate stack size for signal handling
    pub const SIGSTKSZ: usize = 8192;
    /// Minimum alternate stack size
    pub const MINSIGSTKSZ: usize = 2048;

    /// Default signal stack size
    pub const DEFAULT_SIGSTACK_SIZE: usize = SIGSTKSZ;
}

// ============================================================================
// Signal Handling and Delivery
// ============================================================================

/// Check and handle pending signals
///
///
/// # Arguments
///
/// * `regs` - PtRegs pointer, used to modify user context
///
/// # Returns
///
/// * `true` - If there are pending signals
/// * `false` - If no pending signals
pub fn do_signal(regs: *mut crate::arch::pt_regs::PtRegs) -> bool {
    use crate::sched;
    use crate::process::task::TaskState;

    let current = match sched::current() {
        Some(c) => c,
        None => return false,
    };
    // INV-SIG-REGS-1 (the one frame edge): regs comes from the arch trap
    // handler and is the running task's live frame for the whole of
    // do_signal; every later use is a plain struct access through this
    // reference. The raw edge lives in the root audited file.
    let regs: &mut crate::arch::pt_regs::PtRegs = crate::boot_edges::live_pt_regs(regs);

    // The body is a LOOP, not a single pass: a signal whose disposition
    // parks the task (group stop, ptrace signal-delivery-stop) resumes
    // execution inside this loop, and the signals that arrived while it
    // was stopped must be re-selected (Linux get_signal() discipline).
    // delivered tracks whether ANY pass consumed a signal, so a resume
    // that empties the queue still reports truthfully.
    let mut delivered = false;
    loop {
    // SMP lost-wait fix (Linux restore_saved_sigmask discipline):
    // rt_sigsuspend parks the task with a TEMPORARY mask and arms
    // sigmask_restore. The restore must happen on EVERY trip back to
    // userspace, delivered or not — the old code never restored when
    // no signal was selected, leaking the suspend mask PERMANENTLY
    // (dash's SIGCHLD left blocked, `wait` wedged). Ordering matters:
    // signal SELECTION uses the mask that was active when the syscall
    // decided to return (for a sigsuspend return that is the SUSPEND
    // mask — POSIX), so the restore runs AFTER selection: right before
    // the handler frame is built (uc_sigmask and the during-handler
    // mask then derive from the REAL mask) and on every no-delivery
    // exit. This mirrors Linux's get_signal()/restore_saved_sigmask()
    // split; restoring before the filter re-blocked the very signal
    // that made sigsuspend return, turning every wait into a hot
    // EINTR livelock (observed with dash).
    let blocked = current.sigmask;
    let sig = match current.pending.first_unmasked(blocked) {
        Some(s) => s,
        None => {
            if current.sigmask_restore_valid {
                current.sigmask = current.sigmask_restore;
                current.sigmask_restore_valid = false;
            }
            return delivered;
        }
    };
    if current.sigmask_restore_valid {
        current.sigmask = current.sigmask_restore;
        current.sigmask_restore_valid = false;
    }

    // gdm bring-up r16: name the dequeued fatal signal's queued info
    // (non-destructive front PEEK — first_info() would consume it).
    // si_code/si_pid distinguish a real sender (SI_USER/SI_TKILL
    // carry one) from a bare/stale bitmap bit (empty queue). The
    // storm's SIGKILLs bypassed every send-path print; this is the
    // delivery-side ground truth. 110th: rides the rux:sigtrace tracepoint (retired token rux:sigtrace (retired dfx=sigtrace)) (the
    // kill-storm census printed on the crash-restart loops of every
    // perf boot).
    if (sig == 9 || sig == 15)
        && crate::trace::EVENT_SIGTRACE.armed()
    {
        static DQ_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if DQ_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
            let qi = {
                let q = current.pending.queue.inner.lock_irqsave();
                q.front().cloned()
            };
            crate::pr_err!(
                "DEQUEUE sig={} pid={} comm='{}' info={}",
                sig,
                current.pid(),
                current.comm_str(),
                match &qi {
                    Some(i) => {
                        // Short read in syscall context: TaskBorrow's
                        // lookup contract (the reaper cannot run here).
                        let scomm = match crate::process::task_ref::TaskBorrow::lookup(
                            i.si_pid as u32,
                        ) {
                            Some(t) => alloc::string::String::from(t.comm_str()),
                            None => alloc::string::String::from("GONE"),
                        };
                        alloc::format!(
                            "signo={} code={:#x} pid={}({}) uid={}",
                            i.si_signo, i.si_code, i.si_pid, scomm, i.si_uid
                        )
                    }
                    None => alloc::string::String::from("NONE (bare bitmap)"),
                }
            );
        }
    }

    // If a handler is already active (sigframe armed), a recorded
    // frame whose region the current sp sits inside MIGHT be live.
    // SMP livelock fix: do NOT drop the delivery on this heuristic.
    // setup_frame always places the new frame BELOW the current sp,
    // so a nested delivery can never overwrite the recorded frame;
    // blocking delivery instead wedged any task whose sp stayed below
    // a stale (abandoned) frame_addr forever — the pending signal was
    // never consumed, and rt_sigsuspend hot-looped on EINTR with the
    // zombies unreapable (observed with dash `wait`). sigreturn reads
    // its restore data from the user-side frame it returns through,
    // so arming a newer frame is safe. This mirrors Linux, which
    // allows nested signal delivery.
    if current.sigframe.is_some() {
        current.sigframe = None;
        current.sigframe_addr = 0;
    }

    // PTRACE interception (P1): a traced task does not run the
    // disposition itself — it stops for its tracer instead. The
    // signal is dequeued into task.ptrace_siginfo so PTRACE_CONT(0)
    // swallows it and CONT(sig) re-injects it. A signal re-injected
    // by CONT is marked ptrace_sigdeliver and delivered for real.
    // SIGKILL is never intercepted (cannot be traced away).
    if current.tracer_pid() != 0 && sig != Signal::SIGKILL as i32 {
        // Peek first, consume only on match: a different signal
        // arriving before the re-injected one must not eat the mark.
        if current.ptrace_sigdeliver_peek() != sig as u32 {
            // No handler frame is built for a traced stop, so convert
            // any syscall-restart sentinel HERE (else the raw -512
            // leaks to userspace as a bogus errno when the tracee
            // resumes — same engine as review syscallb-H-06).
            restart_syscall_no_handler(regs);
            let info = current.pending.peek_info(sig)
                .unwrap_or_else(|| SigInfo::new(sig, si_code::SI_KERNEL, current.pid(), 0));
            current.pending.remove(sig);
            // ptrace_stop is a safe framework fn now (the ptrace lane
            // converted it): current is the running task.
            crate::process::ptrace::ptrace_stop(current, sig, info);
            // ptrace_stop parked the task; on resume re-select — the
            // tracer may have re-injected a signal or sent SIGKILL.
            delivered = true;
            continue;
        }
        current.take_ptrace_sigdeliver();
    }

    // Get signal handling action (clone needed data)
    let action = current.signal.as_ref()
        .and_then(|s| s.get_action(sig));

    // Global-init delivery filter (Linux get_signal()'s
    // SIGNAL_UNKILLABLE rule, signal(7): "the only signals that can be
    // delivered to process ID 1 are those for which it has installed a
    // handler"). For pid 1, a dequeued signal with no installed
    // handler is DISCARDED here instead of executed — SIGKILL/SIGSTOP
    // included (no handler can exist for those), so a userspace
    // broadcast/process-group kill (LTP kill10) still cannot take PID
    // 1 down. This is deliberately on the DELIVERY path only: at send
    // time the signal is queued like for any task, so a BLOCKED
    // signal on init stays pending and remains observable through
    // signalfd/sigwaitinfo — the systemd/OH-init reaper pattern
    // (block SIGCHLD + read it via signalfd, no handler installed)
    // depends on exactly that. Kernel-forced kills of a crashing init
    // bypass do_signal (trap path calls do_exit directly).
    if is_unkillable_init(&*current) {
        let handled = action
            .as_ref()
            .map(|a| a.action() == SigActionKind::Handler)
            .unwrap_or(false);
        // Only kernel-forced SIGKILL and user SIGKILLs from OUTSIDE
        // the receiver's namespace pierce the rule (reference
        // __send_signal's from_ancestor_ns: same-namespace user kills
        // of a pid-namespace init are discarded — LTP pidns04's
        // kill(1, SIGKILL) — while an ancestor-namespace user kill
        // DOES take the init down — LTP pidns05's parent kill). The
        // queue-time si_pid translation already encodes the sender's
        // visibility: a cross-namespace sender's pid reads 0.
        let same_ns_user_kill = current
            .pending
            .peek_info(sig)
            .map(|i| {
                (i.si_code == si_code::SI_USER || i.si_code == si_code::SI_TKILL)
                    && i.si_pid != 0
            })
            .unwrap_or(false);
        let forced_kill = sig == Signal::SIGKILL as i32 && !same_ns_user_kill;
        // SIGNAL_UNKILLABLE protects only FATAL default actions
        // (terminate/core). The group-stop family STOPS a pid-ns
        // init and SIGCONT resumes it (reference get_signal():
        // sig_kernel_stop -> do_group_stop with no UNKILLABLE
        // consult; SIGCONT acts at send time in prepare_signal) —
        // a container init honors SIGSTOP/SIGCONT even with no
        // handler installed. kselftest memfd's nested-sysctl legs
        // park their helper children exactly this way.
        let stop_or_cont = matches!(sig, 18 | 19 | 20 | 21 | 22);
        if !handled && !forced_kill && !stop_or_cont {
            // Discard without running a disposition. No handler frame
            // is built, so convert any syscall-restart sentinel now
            // (else the raw -512 could leak to userspace as a bogus
            // errno — same engine as the traced-stop path above).
            restart_syscall_no_handler(regs);
            current.pending.remove(sig);
            // Re-select: more signals may be pending behind this one.
            delivered = true;
            continue;
        }
    }

    // Snapshot the queued siginfo payload for this signal (kernel-
    // generated signals like SIGCHLD carry si_code/si_status here).
    // It is consumed together with the bitmap bit at the remove()
    // below once the disposition has been taken.
    let queued_info: Option<SigInfo> = current.pending.peek_info(sig);

    // Handle signal
    if let Some(action) = action {
        // Check if has custom handler
        if action.has_handler() {
            // Call signal handler
            if !setup_frame(current, sig, &action, regs, queued_info) {
                // Setup failed, execute default action
                handle_default_signal(sig);
            } else if action.sa_flags.bits() & SigFlags::SA_RESETHAND != 0 {
                // POSIX SA_RESETHAND (System V semantics): the
                // disposition resets to SIG_DFL once delivery has
                // started, so a second occurrence of the signal takes
                // the default action unless re-armed. Linux
                // (kernel/signal.c get_signal) resets ONLY the
                // sa_handler field — sa_flags/sa_mask survive, so a
                // subsequent sigaction(NULL, &oact) query still
                // reports e.g. SA_SIGINFO (LTP sigaction01 case 1:
                // SA_RESETHAND must not clear SA_SIGINFO).
                if let Some(sig_struct) = current.signal.as_ref() {
                    let mut reset = action;
                    reset.sa_handler = SigAction::default_handler();
                    let _ = sig_struct.set_action(sig, reset);
                }
            }
        } else if action.action() == SigActionKind::Ignore {
            // SIG_IGN disposition: nothing to execute. Do NOT fall
            // through to handle_default_signal — its terminate list
            // would kill a process that explicitly ignores the signal
            // (reachable when rt_sigaction races the queued signal).
            // No handler frame is built, so convert any syscall
            // restart sentinel here instead of leaking it to userspace.
            restart_syscall_no_handler(regs);
        } else {
            // Execute default action. No handler frame is built here,
            // and only setup_frame converts syscall restart sentinels
            // — so a default-ignore signal (SIGCHLD/SIGURG/SIGWINCH/
            // SIGCONT) interrupting a wait_event_interruptible loop
            // returned the raw -ERESTARTSYS (-512) to userspace as a
            // bogus errno. Linux's do_signal() restarts the syscall
            // on this no-handler path; mirror it.
            restart_syscall_no_handler(regs);
            handle_default_signal(sig);
        }
    }

    // Remove signal from pending queue
    current.pending.remove(sig);

    // Group stop (SIGSTOP/SIGTSTP/SIGTTIN/SIGTTOU default action):
    // handle_default_signal did the bookkeeping and marked this task
    // STOPPED — park until continued, then re-select like Linux's
    // get_signal() loop (signals arriving while stopped are handled
    // after the resume).
    if current.state().contains(TaskState::STOPPED) {
        park_stopped_task(current);
        delivered = true;
        continue;
    }

    // If process is set to ZOMBIE or STOPPED, set need_resched flag
    // The actual schedule() call happens in trap.S when returning to user mode
    let task_state = current.state();
    if task_state.is_dead() || task_state.contains(TaskState::STOPPED) {
        // Set need_resched flag - schedule() will be called in trap.S
        crate::sched::set_need_resched();
    }

        return true;
    }
}

/// Syscall restart for signal delivery without a handler (Linux pattern).
///
/// `setup_frame` converts -ERESTARTSYS/-ERESTARTNOHAND only when a handler
/// frame is built. When the disposition is Default/Ignore nothing did the
/// conversion, and the sentinel set by wait_event_interruptible (wait.rs
/// breaks with -512) leaked to userspace verbatim as a bogus errno.
///
/// Mirrors Linux arch/riscv do_signal()'s "restart the system call — no
/// handlers present" path: rewind epc to the ecall and restore orig_a0 so
/// the syscall re-executes transparently.
///
/// `regs` is the current task's live PtRegs (from the trap path) — the
/// one audited frame edge below; the body itself is plain struct access.
fn restart_syscall_no_handler(regs: *mut crate::arch::pt_regs::PtRegs) {
    const ERESTARTSYS: i64 = -512;
    const ERESTARTNOHAND: i64 = -514;
    // INV-SIG-REGS-1: the trap path's live frame for the current task,
    // same contract do_signal's frame edge documents. The raw edge
    // lives in the root audited file.
    let regs: &mut crate::arch::pt_regs::PtRegs = crate::boot_edges::live_pt_regs(regs);

    #[cfg(feature = "riscv64")]
    {
        use crate::arch::pt_regs::Cause;
        // Only syscall frames (cause still EcallUser at trap exit) carry a
        // restart sentinel in a0; interrupt/page-fault frames hold user data
        // that may coincidentally equal -512.
        if Cause::from_cause(regs.cause) != Cause::EcallUser {
            return;
        }
        let a0 = regs.a0 as i64;
        if a0 == ERESTARTSYS || a0 == ERESTARTNOHAND {
            // ecall is a 4-byte instruction (there is no compressed encoding),
            // and handle_syscall advanced epc by exactly 4 on this path.
            if regs.epc >= 4 {
                regs.epc -= 4;
                regs.a0 = regs.orig_a0;
            }
        }
    }
    #[cfg(feature = "x86_64")]
    {
        // x86_64 has no trap-cause field in PtRegs: verify the interrupted
        // rip really sits right after a `syscall` (0f 05) instruction —
        // only those frames can carry a restart sentinel in rax.
        // A frame with rip < 2 can never sit right after a 2-byte
        // syscall: rip=0 is exactly the NULL-function-pointer-call fault
        // face (OS_IPC threads of a restarting SA). The unchecked
        // `regs.rip - 2` below underflowed on that face and PANICKED the
        // kernel during SIGSEGV delivery (debug-assertions arithmetic
        // check, signal.rs:1613) — a userspace crash killed the whole
        // boot (hp108o2x1: panic at 21.1s, panic path held CPU5 IF=0
        // for 26s, soft-lockup cascade, no ladder). riscv64/aarch64
        // already guard their `epc/pc - 4` the same way.
        if regs.rip < 2 {
            return;
        }
        let mut insn = [0u8; 2];
        let bad = crate::arch::uaccess_safe::copy_in(&mut insn, (regs.rip - 2) as usize);
        if bad != 0 || insn != [0x0f, 0x05] {
            return;
        }
        let rax = regs.rax as i64;
        if rax == ERESTARTSYS || rax == ERESTARTNOHAND {
            if regs.rip >= 2 {
                regs.rip -= 2;
                regs.rax = regs.orig_rax;
            }
        }
    }
    #[cfg(feature = "aarch64")]
    {
        use crate::arch::pt_regs::Cause;
        // Only SVC frames (ESR still EC 0x15) carry a restart sentinel in
        // x0; interrupt/fault frames hold user data that may coincidentally
        // equal -512 (same discipline as the riscv64 cause check).
        if Cause::from_cause(regs.esr) != Cause::EcallUser {
            return;
        }
        let x0 = regs.regs[0] as i64;
        if x0 == ERESTARTSYS || x0 == ERESTARTNOHAND {
            // ELR_EL1 points AT the svc (aarch64 does not auto-advance),
            // and arch/aarch64/trap.rs handle_syscall advanced pc by
            // exactly 4 — rewind to the svc and restore the original
            // first argument so the re-executed syscall sees arg0, not the
            // -512 sentinel (arm64 reference do_signal: restart_addr =
            // continue_addr - AARCH64_INSN_SIZE).
            if regs.pc >= 4 {
                regs.pc -= 4;
                regs.regs[0] = regs.orig_x0;
            }
        }
    }
}

/// Set up signal frame and prepare to call signal handler (RISC-V version)
///
/// # Arguments
///
/// * `task` - Current task
/// * `sig` - Signal number
/// * `action` - Signal handling action
/// * `regs` - PtRegs pointer, used to modify trap frame
///
/// # Returns
///
/// * `true` - Setup successful
/// * `false` - Setup failed
/// Fixed virtual address of the per-process signal-return trampoline page.
/// RISC-V glibc installs handlers WITHOUT sa_restorer (the kernel normally
/// points ra at the vDSO __vdso_rt_sigreturn stub); Rux's vDSO is disabled,
/// so the old stack-trampoline fallback returned into an NX stack page and
/// every glibc signal handler died with SIGSEGV (dash exiting status=11
/// the moment a child sent SIGCHLD was this bug).
/// aarch64 carries the same kernel-owned page as the fallback for
/// restorer-less rt_sigaction callers: arm64 glibc/musl normally ALWAYS
/// pass SA_RESTORER with their own `mov x8,#139; svc #0` stub, but a raw
/// syscall user that skips SA_RESTORER must still have somewhere
/// executable to land — the reference arm64 kernel points those at the
/// vDSO sigtramp; Rux points them here.
#[cfg(any(feature = "riscv64", feature = "aarch64"))]
pub const SIGTRAMP_BASE: u64 = 0x3FBE_0000_00;

/// Set up the arch-specific signal frame and redirect the trap frame into
/// the handler.
fn setup_frame(
    task: &mut crate::process::task::Task,
    sig: i32,
    action: &SigAction,
    regs: &mut crate::arch::pt_regs::PtRegs,
    queued_info: Option<SigInfo>,
) -> bool {
    #[cfg(feature = "riscv64")]
    {
        setup_frame_riscv64(task, sig, action, regs, queued_info)
    }
    #[cfg(feature = "x86_64")]
    {
        setup_frame_x86_64(task, sig, action, regs, queued_info)
    }
    #[cfg(feature = "aarch64")]
    {
        setup_frame_aarch64(task, sig, action, regs, queued_info)
    }
}

/// aarch64 frame construction — arm64 rt_sigframe ABI.
///
/// Frame = { siginfo(128B), ucontext } built on the user stack at
/// `round_down(sp - frame_size, 16) - 128` (the reference arm64
/// get_sigframe's 16-byte AAPCS64 alignment plus its 128-byte bias
/// below sp), handler entered with x0=sig (x1=&info, x2=&uc for
/// SA_SIGINFO), lr = the caller's sa_restorer when it passed one
/// (glibc/musl always do — their own `mov x8,#139; svc #0` stub) or the
/// kernel-owned SIGTRAMP page for restorer-less raw-syscall callers.
///
/// # Safety
/// `regs` is the current task's live PtRegs; `task` is the running task.
#[cfg(feature = "aarch64")]
fn setup_frame_aarch64(
    task: &mut crate::process::task::Task,
    sig: i32,
    action: &SigAction,
    regs: &mut crate::arch::pt_regs::PtRegs,
    queued_info: Option<SigInfo>,
) -> bool {
    use crate::arch::pt_regs::Cause;

    // Check if need to use signal stack
    let use_altstack = (action.sa_flags.bits() & crate::signal::SigFlags::SA_ONSTACK) != 0;

    // Get user stack pointer
    let user_sp = regs.sp;
    const SIGNAL_FRAME_SIZE: u64 = SignalFrame::size() as u64;

    // Decide which stack to use based on flags (twin contract)
    let frame_addr = if use_altstack {
        let sigstack = &task.sigstack;

        if sigstack.is_disabled() || sigstack.ss_sp == 0 {
            user_sp - SIGNAL_FRAME_SIZE
        } else {
            sigstack.ss_sp + sigstack.ss_size - SIGNAL_FRAME_SIZE
        }
    } else {
        user_sp - SIGNAL_FRAME_SIZE
    };

    // Reference arm64 get_sigframe: 16-byte AAPCS64 alignment, then the
    // 128-byte bias below sp. The bias keeps the frame clear of any
    // data the interrupted EL0 code keeps just under its stack pointer
    // (the ABI leaves that window to the callee); without it a frame
    // could land on data a leaf routine still holds below sp.
    let frame_addr = (frame_addr & !0xF) - 128;

    // SA_SIGINFO handlers decode the payload fields, so prefer the
    // siginfo queued by the sender; fall back to a generic SI_KERNEL
    // placeholder (twin contract).
    let mut frame = SignalFrame {
        info: queued_info
            .unwrap_or_else(|| SigInfo::new(sig, crate::signal::si_code::SI_KERNEL, task.pid(), 0)),
        uc: UContext::new(),
    };

    // Save current PtRegs into the sigcontext (arm64 uapi shape)
    let mc = &mut frame.uc.uc_mcontext;
    mc.fault_address = 0;
    mc.regs.copy_from_slice(&regs.regs);
    mc.sp = regs.sp;
    mc.pc = regs.pc;
    mc.pstate = regs.pstate;

    // Syscall restart handling (frame-based, the handler path). The
    // interrupted syscall's sentinel lives in x0 ONLY on SVC frames —
    // an interrupt/fault frame may hold user data that coincidentally
    // equals -512, so gate on the frame's exception class first (the
    // no-handler twin's discipline). ELR_EL1 points AT the svc after
    // the trap path advanced pc by 4, so rewind by exactly one insn.
    //   SA_RESTART + ERESTARTSYS: frame pc = pc - 4 (rewind to the svc),
    //     frame x0 = orig_x0 (the ORIGINAL first argument — restoring
    //     the -512 sentinel restarted read(-512,...) with EBADF/EFAULT).
    //   otherwise: frame x0 = -EINTR for userspace.
    const ERESTARTSYS: i64 = -512;
    const ERESTARTNOHAND: i64 = -514;
    if Cause::from_cause(regs.esr) == Cause::EcallUser {
        let x0_val = regs.regs[0] as i64;
        if x0_val == ERESTARTSYS || x0_val == ERESTARTNOHAND {
            if action.sa_flags.bits() & SigFlags::SA_RESTART != 0 && x0_val == ERESTARTSYS {
                mc.pc = regs.pc - 4;
                mc.regs[0] = regs.orig_x0;
            } else {
                mc.regs[0] = (-(crate::errno::constants::EINTR as i64)) as u64;
            }
        }
    }

    // FPSIMD record: the task's USER image — captured at EL0->EL1 trap
    // entry by el0_entry_fpsimd_save (trap.S), the only faithful copy
    // (kernel FP usage between trap entry and this delivery point makes
    // the LIVE registers untrustworthy: a NEON memcpy in core/alloc
    // clobbers them mid-syscall — observed v0=0x0 recorded after the
    // user set v0=0x1111..., aa64-signal lane gdb trace). rt_sigreturn
    // writes its restore back into the same buffer; the eret tail
    // re-installs it into the live registers.
    let u = &task.thread.user_fpsimd;
    let mut fpsimd = FpsimdContext::zeroed();
    fpsimd.head.magic = aarch64_ctx_magic::FPSIMD;
    fpsimd.head.size = FpsimdContext::SIZE;
    fpsimd.vregs.copy_from_slice(&u.vregs);
    fpsimd.fpsr = u.fpsr;
    fpsimd.fpcr = u.fpcr;
    mc.set_fpsimd(&fpsimd);

    // Signal mask during handler execution (POSIX): old mask | sa_mask |
    // the signal itself (unless SA_NODEFER); SIGKILL/SIGSTOP stay
    // unblockable (twin contract). The FRAME's uc_sigmask must hold the
    // PRE-handler mask — it is what rt_sigreturn reinstates (SMP
    // lost-wait root fix, see the riscv64 twin).
    let mut new_sigmask = task.sigmask | action.sa_mask;
    if (action.sa_flags.bits() & SigFlags::SA_NODEFER) == 0 {
        new_sigmask |= 1u64 << ((sig as u32) - 1);
    }
    new_sigmask &= !((1u64 << 8) | (1u64 << 18));
    frame.uc.uc_sigmask = task.sigmask;
    task.sigmask = new_sigmask;

    // Save signal stack info
    frame.uc.uc_stack = task.sigstack;

    // Save signal frame to task structure (kernel backup copy)
    task.sigframe_addr = frame_addr;
    task.sigframe = Some(frame);

    // Copy signal frame to user stack so the handler can access
    // siginfo/ucontext
    let frame_size = core::mem::size_of::<SignalFrame>();
    let uncopied = crate::arch::uaccess_safe::copy_out(frame_addr as usize, cbytes::bytes_of(&frame));
    if uncopied != 0 {
        // copy_to_user failed (e.g., stack overflow) — force SIGSEGV
        task.sigframe = None;
        task.sigframe_addr = 0;
        handle_default_signal(11);
        return false;
    }

    // Handler arguments (AAPCS64: x0-x7). SA_SIGINFO:
    //   void handler(int sig, siginfo_t *info, void *uc)
    // otherwise: void handler(int sig) — x1/x2 zeroed so a sloppy
    // libc wrapper never dereferences a stale pointer (twin contract).
    if action.sa_flags.bits() & SigFlags::SA_SIGINFO != 0 {
        regs.regs[0] = sig as u64;
        regs.regs[1] = frame_addr + core::mem::offset_of!(SignalFrame, info) as u64;
        regs.regs[2] = frame_addr + core::mem::offset_of!(SignalFrame, uc) as u64;
    } else {
        regs.regs[0] = sig as u64;
        regs.regs[1] = 0;
        regs.regs[2] = 0;
    }

    // Enter the handler: pc = handler, sp = frame. lr = the return path.
    // The arm64 contract (reference kernel setup_return): sa_restorer is
    // honored ONLY when the action carries SA_RESTORER — glibc's aarch64
    // libc_sigaction.c copies sa_restorer into the kernel struct just
    // under that flag and otherwise leaves the slot UNINITIALIZED stack
    // garbage (verified: LTP tst_test's SAFE_SIGNAL(SIGUSR1) delivered
    // restorer=mid-_IO_setb garbage; the handler's ret landed there and
    // executed stdio code with the sigframe's siginfo as operands — the
    // whole 34-test SIGSEGV class, fp=child-pid-shaped 0x132 values).
    // Restorer-less callers (every glibc/musl sigaction user on arm64)
    // return through the kernel SIGTRAMP page, the reference kernel's
    // vDSO-sigtramp role.
    regs.pc = action.sa_handler as u64;
    regs.sp = frame_addr;
    regs.regs[30] = if action.sa_flags.bits() & SigFlags::SA_RESTORER != 0
        && action.sa_restorer != 0
    {
        action.sa_restorer as u64
    } else {
        SIGTRAMP_BASE
    };
    // Terminate the frame-pointer chain: unwinders stop at a handler
    // frame boundary (arm64 ABI; the reference kernel zeroes x29 here).
    regs.regs[29] = 0;

    if crate::trace::EVENT_SIGTRACE.armed() {
        crate::pr_info!(
            "SIGTRACE setup pid={} sig={} sp={:#x} frame={:#x} handler={:#x} restorer={:#x} ->pc={:#x}",
            task.pid(),
            sig,
            user_sp,
            frame_addr,
            action.sa_handler,
            regs.regs[30],
            regs.pc
        );
        // dfx-migrate: the frame row also records into the unified
        // framework (rux:sigtrace kind=FRAME_SETUP — the event is also
        // the family's arm switch).
        crate::trace::trace_sigtrace(
            0,
            task.pid() as u32,
            sig,
            user_sp as u64,
            frame_addr as u64,
            action.sa_handler as u64,
        );
    }

    true  // Success
}

// ============================================================================
// riscv64 frame construction
// ============================================================================

#[cfg(feature = "riscv64")]
fn setup_frame_riscv64(
    task: &mut crate::process::task::Task,
    sig: i32,
    action: &SigAction,
    regs: &mut crate::arch::pt_regs::PtRegs,
    queued_info: Option<SigInfo>,
) -> bool {


    // Check if need to use signal stack
    let use_altstack = (action.sa_flags.bits() & crate::signal::SigFlags::SA_ONSTACK) != 0;

    // Get user stack pointer
    let user_sp = regs.sp;
    const SIGNAL_FRAME_SIZE: u64 = SignalFrame::size() as u64;

    // Decide which stack to use based on flags
    let frame_addr = if use_altstack {
        // Use signal stack
        let sigstack = &task.sigstack;

        // Check if signal stack is valid
        if sigstack.is_disabled() || sigstack.ss_sp == 0 {
            // Signal stack unavailable, use normal stack
            user_sp - SIGNAL_FRAME_SIZE
        } else {
            // Calculate signal frame position (at top of signal stack)
            sigstack.ss_sp + sigstack.ss_size - SIGNAL_FRAME_SIZE
        }
    } else {
        // Use normal user stack
        user_sp - SIGNAL_FRAME_SIZE
    };

    // Ensure 16-byte alignment (RISC-V ABI requirement)
    let frame_addr = frame_addr & !0xF;

    // Create signal frame. SA_SIGINFO handlers decode the payload fields
    // (si_code/si_status for SIGCHLD), so prefer the siginfo queued by the
    // sender and only fall back to the generic SI_KERNEL placeholder.
    let mut frame = SignalFrame {
        reserved: [0; 4],
        info: queued_info
            .unwrap_or_else(|| SigInfo::new(sig, crate::signal::si_code::SI_KERNEL, task.pid(), 0)),
        uc: UContext::new(),
        trampoline: [
            0x93, 0x08, 0x8b, 0x00,  // li a7, 139 (rt_sigreturn)
            0x73, 0x00, 0x00, 0x00,  // ecall
        ],
    };

    // Save current PtRegs to signal frame (for sigreturn restore)
    // sc_regs layout matches Linux user_regs_struct:
    //   [0]=pc, [1]=ra(x1), [2]=sp(x2), ..., [31]=t6(x31)

    // Save PC
    frame.uc.uc_mcontext.sc_regs[0] = regs.epc;

    // Save registers from PtRegs to sigcontext (x1-x31 → sc_regs[1..32])
    frame.uc.uc_mcontext.sc_regs[1] = regs.ra;   // x1 (ra)
    frame.uc.uc_mcontext.sc_regs[2] = regs.sp;   // x2 (sp)
    frame.uc.uc_mcontext.sc_regs[3] = regs.gp;   // x3 (gp)
    frame.uc.uc_mcontext.sc_regs[4] = regs.tp;   // x4 (tp)
    frame.uc.uc_mcontext.sc_regs[5] = regs.t0;   // x5 (t0)
    frame.uc.uc_mcontext.sc_regs[6] = regs.t1;   // x6 (t1)
    frame.uc.uc_mcontext.sc_regs[7] = regs.t2;   // x7 (t2)
    frame.uc.uc_mcontext.sc_regs[8] = regs.s0;   // x8 (s0/fp)
    frame.uc.uc_mcontext.sc_regs[9] = regs.s1;   // x9 (s1)
    frame.uc.uc_mcontext.sc_regs[10] = regs.a0;  // x10 (a0)
    frame.uc.uc_mcontext.sc_regs[11] = regs.a1;  // x11 (a1)
    frame.uc.uc_mcontext.sc_regs[12] = regs.a2;  // x12 (a2)
    frame.uc.uc_mcontext.sc_regs[13] = regs.a3;  // x13 (a3)
    frame.uc.uc_mcontext.sc_regs[14] = regs.a4;  // x14 (a4)
    frame.uc.uc_mcontext.sc_regs[15] = regs.a5;  // x15 (a5)
    frame.uc.uc_mcontext.sc_regs[16] = regs.a6;  // x16 (a6)
    frame.uc.uc_mcontext.sc_regs[17] = regs.a7;  // x17 (a7)
    frame.uc.uc_mcontext.sc_regs[18] = regs.s2;  // x18 (s2)
    frame.uc.uc_mcontext.sc_regs[19] = regs.s3;  // x19 (s3)
    frame.uc.uc_mcontext.sc_regs[20] = regs.s4;  // x20 (s4)
    frame.uc.uc_mcontext.sc_regs[21] = regs.s5;  // x21 (s5)
    frame.uc.uc_mcontext.sc_regs[22] = regs.s6;  // x22 (s6)
    frame.uc.uc_mcontext.sc_regs[23] = regs.s7;  // x23 (s7)
    frame.uc.uc_mcontext.sc_regs[24] = regs.s8;  // x24 (s8)
    frame.uc.uc_mcontext.sc_regs[25] = regs.s9;  // x25 (s9)
    frame.uc.uc_mcontext.sc_regs[26] = regs.s10; // x26 (s10)
    frame.uc.uc_mcontext.sc_regs[27] = regs.s11; // x27 (s11)
    frame.uc.uc_mcontext.sc_regs[28] = regs.t3;  // x28 (t3)
    frame.uc.uc_mcontext.sc_regs[29] = regs.t4;  // x29 (t4)
    frame.uc.uc_mcontext.sc_regs[30] = regs.t5;  // x30 (t5)
    frame.uc.uc_mcontext.sc_regs[31] = regs.t6;  // x31 (t6)

    // Syscall restart handling (Linux approach):
    // Only intervene when the interrupted syscall returned a restart code
    // (ERESTARTSYS, ERESTARTNOHAND, etc.). The dispatch layer sets a0 to
    // these sentinel values; we check for them here.
    // - If SA_RESTART is set: rewind PC by 4 to re-execute the ecall.
    // - If SA_RESTART is not set: replace a0 with -EINTR.
    // If no restart code is present, leave the registers untouched.
    const ERESTARTSYS: i64 = -512;
    const ERESTARTNOHAND: i64 = -514;
    let a0_val = regs.a0 as i64;
    if a0_val == ERESTARTSYS || a0_val == ERESTARTNOHAND {
        if action.sa_flags.bits() & SigFlags::SA_RESTART != 0 && a0_val == ERESTARTSYS {
            // Rewind PC to re-execute the ecall instruction. The saved a0
            // must be the ORIGINAL first argument, not the -512 sentinel:
            // after the handler returns, rt_sigreturn restores this frame
            // and the ecall re-executes with a0 as syscall arg 0 (Linux's
            // do_signal sets regs->a0 = regs->orig_a0 before building the
            // frame — leaving the sentinel here restarted read(-512, ...)
            // → EBADF / EFAULT).
            frame.uc.uc_mcontext.sc_regs[0] = regs.epc - 4;
            frame.uc.uc_mcontext.sc_regs[10] = regs.orig_a0;
        } else {
            // Convert restart code to -EINTR for userspace.
            frame.uc.uc_mcontext.sc_regs[10] = (-(crate::errno::constants::EINTR as i64)) as u64;
        }
    }

    // Save sstatus (kernel-private stash — not part of the user ABI struct)
    frame.reserved[3] = regs.status;

    // Signal mask during handler execution (POSIX): old mask | sa_mask |
    // the signal itself (unless SA_NODEFER). sa_mask was never merged
    // before, so handlers ran with their configured block mask ignored
    // (review M-01). SIGKILL/SIGSTOP stay unblockable.
    let mut new_sigmask = task.sigmask | action.sa_mask;
    if (action.sa_flags.bits() & SigFlags::SA_NODEFER) == 0 {
        new_sigmask |= 1u64 << ((sig as u32) - 1);
    }
    new_sigmask &= !((1u64 << 8) | (1u64 << 18));
    // SMP lost-wait root fix: the frame's uc_sigmask is what rt_sigreturn
    // reinstates — it must hold the PRE-handler mask (the interrupted
    // context), not the during-handler mask. The old code saved
    // `new_sigmask` there, so every completed handler leaked its
    // during-handler block set permanently: after one SIGCHLD handler run
    // the shell kept SIGCHLD (plus sa_mask bits) blocked forever, `wait`
    // then parked in an unsatisfiable sigsuspend with the children
    // unreapable — the -smp pipeline wedge.
    frame.uc.uc_sigmask = task.sigmask;
    task.sigmask = new_sigmask;

    // Save signal stack info
    frame.uc.uc_stack = task.sigstack;

    // Save signal frame to task structure
    task.sigframe_addr = frame_addr;
    task.sigframe = Some(frame);

    // Copy signal frame to user stack so the handler can access siginfo/ucontext
    let frame_size = core::mem::size_of::<SignalFrame>();
    let uncopied = crate::arch::uaccess_safe::copy_out(frame_addr as usize, cbytes::bytes_of(&frame));
    if uncopied != 0 {
        // copy_to_user failed (e.g., stack overflow) — force SIGSEGV
        task.sigframe = None;
        task.sigframe_addr = 0;
        handle_default_signal(11);
        return false;
    }

    // Set signal handler arguments (RISC-V calling convention: a0-a7)
    // SA_SIGINFO: void handler(int sig, siginfo_t *info, void *uc)
    // otherwise:  void handler(int sig) — only a0 is defined; a1/a2 are
    // zeroed so a sloppy libc wrapper never dereferences a stale pointer.
    if action.sa_flags.bits() & SigFlags::SA_SIGINFO != 0 {
        regs.a0 = sig as u64;                      // a0 = sig
        regs.a1 = frame_addr + core::mem::offset_of!(SignalFrame, info) as u64;  // a1 = &info
        regs.a2 = frame_addr + core::mem::offset_of!(SignalFrame, uc) as u64;    // a2 = &uc
    } else {
        regs.a0 = sig as u64;                      // a0 = sig
        regs.a1 = 0;
        regs.a2 = 0;
    }

    // Set return address to signal handler
    regs.epc = action.sa_handler as u64;

    // Set user stack pointer to signal frame position
    regs.sp = frame_addr;

    // Return address for rt_sigreturn: RISC-V userspace passes NO
    // sa_restorer (the ABI has no SA_RESTORER — glibc's sigaction wrapper
    // doesn't even write that field, verified against jammy's
    // libc.so.6 __libc_sigaction disassembly). The kernel-owned fixed
    // trampoline page (li a7,139; ecall) is the ONLY return path, exactly
    // like Linux returning into the vDSO stub. Returning into the W^X
    // user stack is not executable, so an in-frame trampoline would
    // SIGSEGV every handler return.
    regs.ra = SIGTRAMP_BASE;

    true  // Success
}

/// Restore signal context from user stack (RISC-V version)
///
/// # Arguments
///
/// * `task` - Current task
/// * `frame_addr` - Signal frame address in user space
/// * `regs` - PtRegs pointer, used to restore trap frame
///
/// # Returns
///
/// * `true` - Restore successful
/// * `false` - Restore failed
pub fn restore_sigcontext(
    task: &mut crate::process::task::Task,
    frame_addr: u64,
    regs: &mut crate::arch::pt_regs::PtRegs,
) -> bool {
    #[cfg(feature = "riscv64")]
    {
        restore_sigcontext_riscv64(task, frame_addr, regs)
    }
    #[cfg(feature = "x86_64")]
    {
        restore_sigcontext_x86_64(task, frame_addr, regs)
    }
    #[cfg(feature = "aarch64")]
    {
        // STAGE 2: decode the arm64 sigcontext (regs[31]+sp/pc/pstate)
        // back into PtRegs — frame located at the user sp (the restorer
        // never moves sp).
        restore_sigcontext_aarch64(task, frame_addr, regs)
    }
}

// ============================================================================
// aarch64 frame restore (rt_sigreturn, NR 139)
// ============================================================================

/// Restore signal context from the arm64 rt_sigframe at `frame_addr`.
///
/// # Safety
/// `task` is the running task; `regs` is its live PtRegs.
#[cfg(feature = "aarch64")]
fn restore_sigcontext_aarch64(
    task: &mut crate::process::task::Task,
    frame_addr: u64,
    regs: &mut crate::arch::pt_regs::PtRegs,
) -> bool {
    // Validate signal frame address
    if frame_addr == 0 {
        return false;
    }

    // Read the frame back from USER memory first (M-04 discipline: a
    // handler that edited the ucontext — swapcontext, siglongjmp
    // trampolines — must have its edits win). Fall back to the kernel
    // backup only when the user copy is unreadable.
    // INV-SIG-FRAME-POD-1: SignalFrame is a POD byte-image; the zeroed
    // template edge lives in the root audited file.
    let mut user_frame: SignalFrame = crate::boot_edges::zeroed_signal_frame();
    let copied = crate::arch::uaccess_safe::copy_in(
        cbytes::bytes_of_mut(&mut user_frame),
        frame_addr as usize,
    );
    let frame = if copied == 0 {
        user_frame
    } else {
        match task.sigframe {
            Some(f) => f,
            None => return false,
        }
    };

    // Restore x0..x30, sp, pc
    let mc = &frame.uc.uc_mcontext;
    regs.regs.copy_from_slice(&mc.regs);
    regs.sp = mc.sp;
    regs.pc = mc.pc;

    // PSTATE: only user-writable classes survive. The value came from
    // USER memory (M-04), so rebuild the privilege-relevant bits from
    // kernel policy (riscv64 twin's SSTATUS discipline, arm64 shape):
    // keep NZCV/DAIF trace/btype, force mode EL0t, drop IL (an illegal
    // PSTATE.IL on eret is an immediate exception-return fault loop)
    // and every RES0 bit, and force the IRQ/FIQ masks OPEN — a forged
    // frame that returned to EL0 with PSTATE.I set would run a whole
    // timeslice with IRQs blacked out for that task (user-triggerable
    // wedge; the riscv64 SSTATUS_SPIE fix's twin).
    const SPSR_NZCV: u64 = 0xF << 28; // N Z C V
    const SPSR_SS: u64 = 1 << 21; // software step
    const SPSR_IL: u64 = 1 << 20; // illegal execution state
    const SPSR_BTYPE: u64 = 0x3 << 32; // branch type
    const SPSR_I: u64 = 1 << 7; // IRQ mask
    const SPSR_F: u64 = 1 << 6; // FIQ mask
    regs.pstate = (mc.pstate & (SPSR_NZCV | crate::arch::pt_regs::SPSR_DAIF | SPSR_SS | SPSR_BTYPE))
        & !(SPSR_IL | SPSR_I | SPSR_F)
        | crate::arch::pt_regs::SPSR_M_EL0T;

    // FPSIMD: restore the record the setup path saved (or one the
    // handler rewrote through its own ucontext edits) into the task's
    // USER image — the eret tail (el0_exit_fpsimd_restore) re-installs
    // that buffer into the live v0-v31 + fpsr/fpcr, so writing the live
    // registers here would be overwritten a few instructions later.
    // The kernel-side thread.fpu image is left alone: the eager
    // __switch_to rewrites it at the next context switch anyway.
    if let Some(fpsimd) = mc.get_fpsimd() {
        let u = &mut task.thread.user_fpsimd;
        u.vregs.copy_from_slice(&fpsimd.vregs);
        u.fpsr = fpsimd.fpsr;
        u.fpcr = fpsimd.fpcr;
    }
    // No FPSIMD record (forged frame or a hand-rolled restorer): keep
    // the current user image — FP registers are user data, never a
    // privilege vector, and the reference kernel's strict bad-frame
    // kill buys nothing here (the GPR/pstate restore already validated).

    // Restore signal mask — SIGKILL/SIGSTOP can never be blocked
    task.sigmask = frame.uc.uc_sigmask & !((1u64 << 8) | (1u64 << 18));

    if crate::trace::EVENT_SIGTRACE.armed() {
        crate::pr_info!(
            "SIGTRACE restore pid={} frame={:#x} copied={} ->pc={:#x} sp={:#x} x29={:#x} x0={:#x}",
            task.pid(),
            frame_addr,
            copied,
            regs.pc,
            regs.sp,
            regs.regs[29],
            regs.regs[0]
        );
        // dfx-migrate: rux:sigtrace kind=FRAME_RESTORE.
        crate::trace::trace_sigtrace(
            1,
            task.pid() as u32,
            0,
            regs.sp as u64,
            frame_addr as u64,
            regs.pc as u64,
        );
    }

    // Clear signal frame record
    task.sigframe = None;
    task.sigframe_addr = 0;

    true
}

// ============================================================================
// riscv64 frame restore
// ============================================================================

#[cfg(feature = "riscv64")]
fn restore_sigcontext_riscv64(
    task: &mut crate::process::task::Task,
    frame_addr: u64,
    regs: &mut crate::arch::pt_regs::PtRegs,
) -> bool {
    // Validate signal frame address
    if frame_addr == 0 {
        return false;
    }

    // Read the frame back from USER memory first: the handler (or
    // swapcontext/longjmp-style code) may have modified the ucontext on
    // the stack, and those edits must win (review M-04 — the kernel
    // backup copy used to be authoritative). Fall back to the kernel
    // backup only when the user copy is unreadable.
    // INV-SIG-FRAME-POD-1: SignalFrame is a POD byte-image; the zeroed
    // template edge lives in the root audited file.
    let mut user_frame: SignalFrame = crate::boot_edges::zeroed_signal_frame();
    let copied = crate::arch::uaccess_safe::copy_in(
        cbytes::bytes_of_mut(&mut user_frame),
        frame_addr as usize,
    );
    let frame = if copied == 0 {
        user_frame
    } else {
        match task.sigframe {
            Some(f) => f,
            None => return false,
        }
    };

    // Restore registers from signal frame's uc_mcontext (RISC-V)
    // sc_regs layout: [0]=pc, [1]=ra(x1), [2]=sp(x2), ..., [31]=t6(x31)

    // Restore PC (program counter)
    regs.epc = frame.uc.uc_mcontext.sc_regs[0];

    // Restore all general-purpose registers (x1-x31 → sc_regs[1..32])
    regs.ra = frame.uc.uc_mcontext.sc_regs[1];   // x1 (ra)
    regs.sp = frame.uc.uc_mcontext.sc_regs[2];   // x2 (sp)
    regs.gp = frame.uc.uc_mcontext.sc_regs[3];   // x3 (gp)
    regs.tp = frame.uc.uc_mcontext.sc_regs[4];   // x4 (tp)
    regs.t0 = frame.uc.uc_mcontext.sc_regs[5];   // x5 (t0)
    regs.t1 = frame.uc.uc_mcontext.sc_regs[6];   // x6 (t1)
    regs.t2 = frame.uc.uc_mcontext.sc_regs[7];   // x7 (t2)
    regs.s0 = frame.uc.uc_mcontext.sc_regs[8];   // x8 (s0/fp)
    regs.s1 = frame.uc.uc_mcontext.sc_regs[9];   // x9 (s1)
    regs.a0 = frame.uc.uc_mcontext.sc_regs[10];  // x10 (a0)
    regs.a1 = frame.uc.uc_mcontext.sc_regs[11];  // x11 (a1)
    regs.a2 = frame.uc.uc_mcontext.sc_regs[12];  // x12 (a2)
    regs.a3 = frame.uc.uc_mcontext.sc_regs[13];  // x13 (a3)
    regs.a4 = frame.uc.uc_mcontext.sc_regs[14];  // x14 (a4)
    regs.a5 = frame.uc.uc_mcontext.sc_regs[15];  // x15 (a5)
    regs.a6 = frame.uc.uc_mcontext.sc_regs[16];  // x16 (a6)
    regs.a7 = frame.uc.uc_mcontext.sc_regs[17];  // x17 (a7)
    regs.s2 = frame.uc.uc_mcontext.sc_regs[18];  // x18 (s2)
    regs.s3 = frame.uc.uc_mcontext.sc_regs[19];  // x19 (s3)
    regs.s4 = frame.uc.uc_mcontext.sc_regs[20];  // x20 (s4)
    regs.s5 = frame.uc.uc_mcontext.sc_regs[21];  // x21 (s5)
    regs.s6 = frame.uc.uc_mcontext.sc_regs[22];  // x22 (s6)
    regs.s7 = frame.uc.uc_mcontext.sc_regs[23];  // x23 (s7)
    regs.s8 = frame.uc.uc_mcontext.sc_regs[24];  // x24 (s8)
    regs.s9 = frame.uc.uc_mcontext.sc_regs[25];  // x25 (s9)
    regs.s10 = frame.uc.uc_mcontext.sc_regs[26]; // x26 (s10)
    regs.s11 = frame.uc.uc_mcontext.sc_regs[27]; // x27 (s11)
    regs.t3 = frame.uc.uc_mcontext.sc_regs[28];  // x28 (t3)
    regs.t4 = frame.uc.uc_mcontext.sc_regs[29];  // x29 (t4)
    regs.t5 = frame.uc.uc_mcontext.sc_regs[30];  // x30 (t5)
    regs.t6 = frame.uc.uc_mcontext.sc_regs[31];  // x31 (t6)

    // Restore sstatus (kernel-private stash in reserved[3]) — but strip
    // all privilege-relevant bits: the value came from USER memory (M-04
    // reads back the user frame), and SPP/SPIE/SIE control whether sret
    // returns to S or U mode. Rebuilding them from kernel policy (regression
    // round 5, HIGH: privilege escalation vector).
    let saved_status = frame.reserved[3];
    const SSTATUS_SPP: u64 = 1 << 8;
    const SSTATUS_SPIE: u64 = 1 << 5;
    const SSTATUS_SIE: u64 = 1 << 2;
    const SSTATUS_UBE: u64 = 1 << 6;
    const SSTATUS_MXR: u64 = 1 << 19;
#[cfg(any(feature = "aarch64", feature = "x86_64"))]
    const SSTATUS_SUM: u64 = 1 << 18;
    regs.status = saved_status
        & !(SSTATUS_SPP | SSTATUS_SPIE | SSTATUS_SIE | SSTATUS_UBE | SSTATUS_MXR)
        // SUM is legitimately user-controllable (for crossing), keep it.
        // SPIE must be FORCED, not merely stripped: M-04 reads the frame
        // back from USER memory, so a handler that zeroed the ucontext
        // would leave SPIE=0 — trap exit restores that sstatus and sret
        // clears SIE, returning to user with interrupts disabled: no
        // timer ticks, no preemption, one wedged CPU (user-triggerable).
        // Kernel policy: return to user always runs with SIE=1.
        | SSTATUS_SPIE;

    // Restore signal mask — SIGKILL/SIGSTOP can never be blocked
    task.sigmask = frame.uc.uc_sigmask & !((1u64 << 8) | (1u64 << 18));

    // Clear signal frame
    task.sigframe = None;
    task.sigframe_addr = 0;

    true
}

// ============================================================================
// x86_64 frame construction (Linux rt_sigframe ABI)
// ============================================================================

#[cfg(feature = "x86_64")]
fn setup_frame_x86_64(
    task: &mut crate::process::task::Task,
    sig: i32,
    action: &SigAction,
    regs: &mut crate::arch::pt_regs::PtRegs,
    queued_info: Option<SigInfo>,
) -> bool {


    // Check if need to use signal stack
    let use_altstack = (action.sa_flags.bits() & SigFlags::SA_ONSTACK) != 0;

    // Get user stack pointer
    let user_sp = regs.user_stack_pointer();
    const SIGNAL_FRAME_SIZE: u64 = SignalFrame::size() as u64;

    // Full-frame stack placement — reference get_sigframe order
    // (arch/x86/kernel/signal.c), Edge-B root-cause fix (huks-wedge
    // 114th): the frame reserve must count the fpstate area Linux
    // always places below the ucontext. Our old placement reserved
    // only the 600-byte rt_sigframe itself, so a handler entered
    // ~3.3KB closer to the altstack top than under Linux; OH's DFX
    // signal handler then did a 936-byte read at rsp+0x478 that
    // crossed ss_top and SEGV'd — deterministically, 4/4 boots —
    // while under Linux the same over-read lands inside the reserved
    // (mapped, RW) fpstate bytes and never faults. Mirror the
    // reference arithmetic exactly:
    //   1. redzone: 64-bit ABI keeps 128 bytes below the interrupted
    //      rsp for the interrupted leaf function.
    //   2. altstack select (SA_ONSTACK): replaces sp with ss_top —
    //      unless sp is already inside the altstack (nested delivery
    //      continues BELOW the running handler's sp; rebasing to
    //      ss_top would overwrite the outer frame at the same
    //      address, the pre-fix behavior).
    //   3. fpstate area: round_down(sp - xstate_sigframe_size, 64)
    //      (fpu__alloc_mathframe). The bytes stay unwritten (Rux
    //      does not save FP state through signal frames yet; see the
    //      SigContext fpstate_ptr bring-up note) — but they are
    //      RESERVED, which is the ABI contract handlers rely on.
    //   4. subtract the rt_sigframe itself.
    //   5. alignment (as-if-called rule, below).
    let fpstate_area = crate::arch::x86_64::thread::xstate_sigframe_size();
    let mut frame_addr = user_sp - 128; // (1) redzone (64-bit only)
    if use_altstack {
        let sigstack = &task.sigstack;
        let ss_top = sigstack.ss_sp.saturating_add(sigstack.ss_size);
        let on_altstack = !sigstack.is_disabled()
            && sigstack.ss_sp != 0
            && user_sp >= sigstack.ss_sp
            && user_sp < ss_top;
        if on_altstack {
            // (2a) nested on the altstack: keep the interrupted sp.
        } else if sigstack.is_disabled() || sigstack.ss_sp == 0 {
            // (2b) altstack selected but not installed: normal stack.
        } else {
            // (2c) altstack selected and installed: the FULL frame
            // (fpstate area + rt_sigframe + alignment) must fit
            // inside the altstack — the reference counts every byte
            // of it when sizing the frame against sas_ss_size
            // (frame-size checks, and since 6.9 sigaltstack_check_size
            // force-SIGSEGVs). Placing a frame that crosses ss_top is
            // exactly the Edge-B bug; placing below ss_sp writes
            // outside the stack entirely. The bound counts the exact
            // placement arithmetic below: 63 = fpstate round-down
            // slack, 8+15 = the alignment step.
            let full_frame = fpstate_area + 63 + SIGNAL_FRAME_SIZE + 8 + 15;
            if sigstack.ss_size < full_frame {
                crate::pr_err!(
                    "sigframe: altstack sp={:#x} sz={:#x} < full frame {:#x} (sig={} pid={}) -> force SIGSEGV",
                    sigstack.ss_sp,
                    sigstack.ss_size,
                    full_frame,
                    sig,
                    task.pid()
                );
                handle_default_signal(11);
                return false;
            }
            frame_addr = ss_top;
        }
    }
    // (3) fpstate area, 64-byte aligned like fpu__alloc_mathframe.
    frame_addr = frame_addr.wrapping_sub(fpstate_area) & !63;
    // (4) the rt_sigframe.
    frame_addr -= SIGNAL_FRAME_SIZE;
    let frame_addr = frame_addr;
    // (5) SysV ABI as-if-called rule: at handler entry rsp must be ≡ 8
    // (mod 16) — exactly as if the handler had been CALLed (the return
    // address slot at rsp+0 makes up the other 8 bytes). Linux x86_64
    // does this in align_sigframe (`sp -= 8; sp &= -16`). Entering with
    // rsp ≡ 0 (mod 16) leaves every compiler-assumed 16-byte stack slot
    // off by 8, and the handler's first aligned SSE access (`movaps
    // %xmm0,0x30(%rsp)` after a 6-push + 0x158 prologue) raises #GP →
    // SIGSEGV with si_code 0 — the x86 LTP X3 crash storm (91 riscv-PASS
    // tests dying in alarm_handler/heartbeat_handler/test handlers).
    // Round DOWN first, then subtract 8: the result is always ≡ 8
    // (mod 16) and always ≤ (sp - full_reserve) - 8, so the frame's
    // tail can never cover the qword AT the interrupted user_sp.
    // (Plain +8 after
    // the mask — the obvious reading of "as-if-called" — lets frame_end
    // reach user_sp+8 when (sp-600) ≡ 0 (mod 16); retcode[8..16] then
    // clobbers the interrupted function's return-address slot with 5
    // (the trampoline's `05` syscall byte), and its eventual `ret` jumps
    // to rip=0x5 — the second half of the X3 storm: 31/35 residual
    // crashes in the crash-262 rescan were exactly this signature.)
    let frame_addr = (frame_addr & !0xF) - 8;

    // SA_SIGINFO handlers decode the payload fields, so prefer the siginfo
    // queued by the sender; fall back to a generic SI_KERNEL placeholder.
    let mut frame = SignalFrame {
        pretcode: 0,
        _pad: 0,
        uc: UContext::zeroed(),
        info: queued_info
            .unwrap_or_else(|| SigInfo::new(sig, crate::signal::si_code::SI_KERNEL, task.pid(), 0)),
        retcode: [0u8; 16],
    };
    frame.retcode[..SignalFrame::TRAMPOLINE.len()]
        .copy_from_slice(&SignalFrame::TRAMPOLINE);

    // Save the trap frame into uc_mcontext
    {
        let mc = &mut frame.uc.uc_mcontext;
        let r: &crate::arch::pt_regs::PtRegs = regs;
        mc.r8 = r.r8; mc.r9 = r.r9; mc.r10 = r.r10; mc.r11 = r.r11;
        mc.r12 = r.r12; mc.r13 = r.r13; mc.r14 = r.r14; mc.r15 = r.r15;
        mc.rdi = r.rdi; mc.rsi = r.rsi; mc.rbp = r.rbp; mc.rbx = r.rbx;
        mc.rdx = r.rdx; mc.rax = r.rax; mc.rcx = r.rcx; mc.rsp = r.rsp;
        mc.rip = r.rip;
        mc.eflags = r.rflags;
        mc.cs = r.cs;
        mc.gs = 0;
        mc.fs = 0;
        // fpstate_ptr stays 0 (bring-up placeholder; see SigContext doc)
    }

    // Syscall restart handling — same contract as the riscv64 path, with
    // the x86_64 encodings: `syscall` is 2 bytes, the return register is
    // rax, and the pre-syscall value lives in orig_rax.
    const ERESTARTSYS: i64 = -512;
    const ERESTARTNOHAND: i64 = -514;
    let rax_val = regs.rax as i64;
    if rax_val == ERESTARTSYS || rax_val == ERESTARTNOHAND {
        if action.sa_flags.bits() & SigFlags::SA_RESTART != 0 && rax_val == ERESTARTSYS {
            frame.uc.uc_mcontext.rip = regs.rip - 2;
            frame.uc.uc_mcontext.rax = regs.orig_rax;
        } else {
            frame.uc.uc_mcontext.rax = (-(crate::errno::constants::EINTR as i64)) as u64;
        }
    }

    // Signal mask during handler execution (POSIX): old mask | sa_mask |
    // the signal itself (unless SA_NODEFER); SIGKILL/SIGSTOP unblockable.
    let mut new_sigmask = task.sigmask | action.sa_mask;
    if (action.sa_flags.bits() & SigFlags::SA_NODEFER) == 0 {
        new_sigmask |= 1u64 << ((sig as u32) - 1);
    }
    new_sigmask &= !((1u64 << 8) | (1u64 << 18));
    // The frame's uc_sigmask is what rt_sigreturn reinstates — it must
    // hold the PRE-handler mask (see the riscv64 twin's M-01/M-04 notes).
    frame.uc.uc_sigmask[0] = task.sigmask;
    task.sigmask = new_sigmask;

    // Save signal stack info
    frame.uc.uc_stack = X86StackT {
        ss_sp: task.sigstack.ss_sp,
        ss_flags: task.sigstack.ss_flags,
        _pad: 0,
        ss_size: task.sigstack.ss_size,
    };

    // Handler return path — reference x86_64 semantics (arch/x86
    // __setup_rt_frame): SA_RESTORER is MANDATORY on this ABI. The kernel
    // uses the provided sa_restorer VERBATIM (even 0 — the handler then
    // returns to NULL and dies, si_addr=0) and, when SA_RESTORER is clear
    // at all, fails the frame setup ("could use a vstub here" -> -EFAULT)
    // which force-sigsegv's the task. There is NO kernel-side trampoline
    // on this ABI, unlike riscv64/aarch64 whose reference kernels return
    // through a vDSO stub (Rux stand-in: the fixed trampoline page).
    //
    // The old in-frame stack trampoline here was a non-reference crutch:
    // it kept musl-built LTP's restorer-less installs alive (musl never
    // fills oldact's sa_restorer, so LTP's sig_initial() harvests 0 and
    // installs SA_RESTORER|0 — rt_sigprocmask01/rt_sigsuspend01) while
    // the user stack was executable; the stack-NX W^X change (sec-r1)
    // then made the jump into the frame fault exactly like the same
    // binaries die on the reference host kernel (verified 3/3 on the
    // host: rt_sigprocmask01 rc=139, rt_sigsuspend01 TBROK SIGSEGV —
    // the r21 PASSes were riding the crutch, a musl artifact classed
    // with rt_sigaction01, not a kernel bug).
    if (action.sa_flags.bits() & SigFlags::SA_RESTORER) != 0 {
        frame.pretcode = action.sa_restorer as u64;
    } else {
        // Reference: -EFAULT from frame setup -> force_sigsegv(sig).
        crate::pr_err!(
            "sigframe: no SA_RESTORER (sig={} pid={}) -> force SIGSEGV",
            sig,
            task.pid()
        );
        task.sigframe = None;
        task.sigframe_addr = 0;
        handle_default_signal(11);
        return false;
    }

    // Save signal frame to task structure
    task.sigframe_addr = frame_addr;
    task.sigframe = Some(frame);

    // Copy signal frame to user stack
    let frame_size = core::mem::size_of::<SignalFrame>();
    let uncopied = crate::arch::uaccess_safe::copy_out(frame_addr as usize, cbytes::bytes_of(&frame));
    if uncopied != 0 {
        // X3 hunt: the silent SIGSEGV path — name the frame target so a
        // copy failure here (altstack not mapped / bad ss_sp) is
        // attributable from the console.
        crate::pr_err!(
            "sigframe: copy_to_user failed frame={:#x} sig={} pid={} altstack={}",
            frame_addr,
            sig,
            task.pid(),
            use_altstack
        );
        task.sigframe = None;
        task.sigframe_addr = 0;
        handle_default_signal(11);
        return false;
    }

    // SysV handler arguments: rdi, rsi, rdx.
    // SA_SIGINFO: handler(int sig, siginfo_t *info, void *uc)
    // otherwise:   handler(int sig) — rsi/rdx zeroed.
    if action.sa_flags.bits() & SigFlags::SA_SIGINFO != 0 {
        regs.rdi = sig as u64;
        regs.rsi = frame_addr + core::mem::offset_of!(SignalFrame, info) as u64;
        regs.rdx = frame_addr + core::mem::offset_of!(SignalFrame, uc) as u64;
    } else {
        regs.rdi = sig as u64;
        regs.rsi = 0;
        regs.rdx = 0;
    }

    // Enter the handler on the frame
    regs.rip = action.sa_handler as u64;
    regs.rsp = frame_addr;

    true
}

// ============================================================================
// x86_64 frame restore (rt_sigreturn, NR 15)
// ============================================================================

#[cfg(feature = "x86_64")]
fn restore_sigcontext_x86_64(
    task: &mut crate::process::task::Task,
    frame_addr: u64,
    regs: &mut crate::arch::pt_regs::PtRegs,
) -> bool {
    if frame_addr == 0 {
        return false;
    }

    // The user copy wins over the kernel backup (handler/swapcontext
    // edits must be honored — M-04).
    // INV-SIG-FRAME-POD-1: SignalFrame is a POD byte-image; the zeroed
    // template edge lives in the root audited file.
    let mut user_frame: SignalFrame = crate::boot_edges::zeroed_signal_frame();
    let copied = crate::arch::uaccess_safe::copy_in(
        cbytes::bytes_of_mut(&mut user_frame),
        frame_addr as usize,
    );
    let frame = if copied == 0 {
        user_frame
    } else {
        match task.sigframe {
            Some(f) => f,
            None => return false,
        }
    };

    let mc = &frame.uc.uc_mcontext;

    regs.r15 = mc.r15; regs.r14 = mc.r14; regs.r13 = mc.r13; regs.r12 = mc.r12;
    regs.rbp = mc.rbp; regs.rbx = mc.rbx;
    regs.r11 = mc.r11; regs.r10 = mc.r10; regs.r9 = mc.r9; regs.r8 = mc.r8;
    regs.rax = mc.rax; regs.rcx = mc.rcx; regs.rdx = mc.rdx;
    regs.rsi = mc.rsi; regs.rdi = mc.rdi;
    regs.rip = mc.rip;
    regs.rsp = mc.rsp;

    // rflags came from USER memory: keep only user-mode-writable arith
    // flags and FORCE IF (kernel policy: return to user with interrupts
    // enabled — the x86 twin of the riscv64 SPIE rule).
    const RFLAGS_USER_MASK: u64 = 0xCD5; // CF PF AF ZF SF TF DF OF
    regs.rflags = (mc.eflags & RFLAGS_USER_MASK) | (1 << 9); // | IF

    // Privilege is kernel policy, never the frame's: user segments.
    regs.mark_user_frame();

    // Restore signal mask — SIGKILL/SIGSTOP can never be blocked
    task.sigmask = frame.uc.uc_sigmask[0] & !((1u64 << 8) | (1u64 << 18));

    // Clear signal frame
    task.sigframe = None;
    task.sigframe_addr = 0;

    true
}

/// Get signal frame offsets
///
/// Returns offsets of fields in signal frame, used to locate data on user stack
#[cfg(feature = "riscv64")]
pub mod frame_offsets {
    /// SigInfo offset in SignalFrame
    pub const SIGINFO_OFFSET: usize = 32;  // reserved [4 * u64]

    /// UContext offset in SignalFrame
    pub const UCONTEXT_OFFSET: usize = 32 + core::mem::size_of::<super::SigInfo>();

    /// uc_mcontext offset in UContext
    /// uc_flags(8) + uc_link(8) + uc_stack(24) + uc_sigmask(8) + __unused(120)
    pub const MCONTEXT_OFFSET: usize = 8 + 8 + core::mem::size_of::<super::SignalStack>() + 8 + 120;
}

/// Handle default signal action
///
fn handle_default_signal(sig: i32) {

    use crate::sched;

    match sig {
        // Ignore by default: SIGCHLD(17), SIGURG(23), SIGWINCH(28)
        17 | 23 | 28 => {
            // Default ignore
        }
        // SIGCONT(18): resume a job-control stop AND record the
        // continuation event (reference prepare_signal/do_notify_parent_
        // cldstop(CLDCONTINUED)): a parent's waitid/waitpid with
        // WCONTINUED must see CLD_CONTINUED exactly once per resume. The
        // event rides the existing stop-report fields — stop_signal
        // sentinel = -SIGCONT (negative = "continued pending"; the stop
        // arms only read it while the task is STOPPED, so the sentinel
        // is invisible to them), stop_reported re-armed = unreported.
        18 => {
            // SAFETY: current is a valid task pointer from sched::current().
            {
                if let Some(current) = sched::current() {
                    // "Resuming from a job-control stop" = stopped right
                    // now, OR woken from the stop by this signal's own
                    // send path — signal_wake_up's Task::wake_up already
                    // flipped STOPPED->RUNNING before delivery re-selects
                    // SIGCONT, but stop_signal still names the stop
                    // signal. Both shapes must record the CLD_CONTINUED
                    // event; the sentinel replacement below makes a
                    // second SIGCONT (running task, sentinel value) a
                    // no-op, like the reference's cleared
                    // SIGNAL_STOP_STOPPED.
                    let from_stop = (*current).state().contains(TaskState::STOPPED)
                        || matches!((*current).stop_signal(), 19..=22);
                    if from_stop {
                        (*current).set_stop_signal(-(Signal::SIGCONT as i32));
                        (*current).stop_reported.store(false, core::sync::atomic::Ordering::Release);
                        (*current).set_state(TaskState::new(TaskState::RUNNING));
                        signal_wake_up(current);
                        // CLD_CONTINUED SIGCHLD to the parent + wake any
                        // blocked wait(WCONTINUED) sleeper — same
                        // discipline as the stop arm below (parents
                        // without a SIGCHLD handler rely on the
                        // waitqueue wake).
                        if let Some(parent_ptr) = current.parent_ptr() {
                            // Contract (adopt edge): tree handle under the
                            // caller's syscall context — TaskBorrow's
                            // short-read contract (from_raw is a safe
                            // framework fn; the borrow discipline is the
                            // type's documented INV-PROC-BORROW-1).
                            let parent =
                                match crate::process::task_ref::TaskBorrow::from_raw(parent_ptr as *mut crate::process::task::Task) {
                                    Some(p) => p,
                                    None => return,
                                };
                            let mut info = SigInfo::new(
                                Signal::SIGCHLD as i32,
                                si_code::CLD_CONTINUED,
                                current.pid(),
                                current.cred().uid,
                            );
                            info._rest[..4]
                                .copy_from_slice(&(Signal::SIGCONT as i32).to_le_bytes());
                            let _ = crate::signal::send_signal_with_info(parent.pid(), info);
                            // Contract (exit-path edge): the parent
                            // handle is TaskBorrow-adopted above;
                            // wake_group_chldexit is a safe framework fn.
                            crate::process::exit::wake_group_chldexit(&*parent);
                            crate::signal::signal_wake_up(parent.as_ptr());
                        }
                    }
                }
            }
        }
        // Stop process: SIGSTOP(19), SIGTSTP(20), SIGTTIN(21), SIGTTOU(22)
        19 | 20 | 21 | 22 => {
            // SIGSTOP, SIGTSTP - stop process
            // SAFETY: current is a valid task pointer from sched::current().
            {
                if let Some(current) = sched::current() {
                    (*current).set_stop_signal(sig);
                    (*current).stop_reported.store(false, core::sync::atomic::Ordering::Release);
                    (*current).set_state(TaskState::new(TaskState::STOPPED));
                    // Notify parent. SIGCHLD is discarded for parents without
                    // a handler (default disposition is SIG_IGN here), so the
                    // waitqueue wake is what actually unblocks a wait4/WUNTRACED
                    // sleeper — same discipline as the exit path. The payload
                    // carries si_code CLD_STOPPED / si_status = stop signal
                    // (reference do_notify_parent_cldstop) for SA_SIGINFO
                    // parents that decode it.
                    if let Some(parent_ptr) = current.parent_ptr() {
                        // Contract (adopt edge): tree handle under the
                        // caller's syscall context — TaskBorrow's contract
                        // (from_raw is a safe framework fn; the borrow
                        // discipline is the type's INV-PROC-BORROW-1).
                        let parent =
                            match crate::process::task_ref::TaskBorrow::from_raw(parent_ptr as *mut crate::process::task::Task) {
                                Some(p) => p,
                                None => return,
                            };
                        let mut info = SigInfo::new(
                            Signal::SIGCHLD as i32,
                            si_code::CLD_STOPPED,
                            current.pid(),
                            current.cred().uid,
                        );
                        info._rest[..4].copy_from_slice(&sig.to_le_bytes());
                        let _ = crate::signal::send_signal_with_info(parent.pid(), info);
                        // Contract (exit-path edge): as above — safe fn.
                        crate::process::exit::wake_group_chldexit(&*parent);
                        crate::signal::signal_wake_up(parent.as_ptr());
                    }
                    // The actual park happens in do_signal's group-stop
                    // branch (park_stopped_task).
                    sched::set_need_resched();
                }
            }
        }
        // Terminate process (core dump or direct termination)
        1 | 2 | 3 | 4 | 5 | 6   // SIGHUP | SIGINT | SIGQUIT | SIGILL | SIGTRAP | SIGABRT
        | 7 | 8 | 9 | 11 | 13 | 14 | 15  // SIGBUS | SIGFPE | SIGKILL | SIGSEGV | SIGPIPE | SIGALRM | SIGTERM
        | 16 | 10 | 12           // SIGSTKFLT | SIGUSR1 | SIGUSR2
        | 24 | 25 | 26 | 27      // SIGXCPU | SIGXFSZ | SIGVTALRM | SIGPROF
        | 29 | 30 | 31 => {      // SIGIO | SIGPWR | SIGSYS
            // Call do_group_exit to properly terminate the WHOLE thread
            // group (Linux: a fatal signal in any thread runs
            // do_group_exit — the surviving-leader model would leave a
            // process running after e.g. a SIGSEGV in one thread).
            // This releases mm, fdtable, kernel stack, removes from run
            // queue, etc. Store negative signal number (do_wait encodes
            // as waitpid status).
            //
            // EXCEPT when the group is already exiting cleanly: the
            // SIGKILL came from exit_group's sibling stop — the member
            // must report the group's exit STATUS, not its own signal
            // death (Linux do_group_exit reads signal_group_exit).
            let group_code = crate::sched::current()
                .and_then(|c| (*c).signal_arc())
                .and_then(|ss| {
                if ss.group_exiting.load(core::sync::atomic::Ordering::Acquire) {
                    Some(ss.group_exit_code.load(core::sync::atomic::Ordering::Acquire))
                } else {
                    None
                }
            });
            match group_code {
                Some(code) => crate::process::exit::do_exit_group(code),
                None => crate::process::exit::do_exit_group(-(sig as i32)),
            }
        }
        _ => {
            // Unknown signal, default ignore
        }
    }
}

/// Send signal to process
///
///
/// # Arguments
///
/// * `pid` - Target process PID
/// * `sig` - Signal number
/// * `info` - Signal info
///
/// # Returns
///
/// * `true` - Signal sent successfully
/// * `false` - Signal send failed
/// User-originated signal (kill/tgkill/tkill): identical to send_signal
/// but the queued siginfo carries the SENDER's pid/uid (SI_USER), so
/// sigwaitinfo/sigtimedwait readers and SA_SIGINFO handlers see si_pid.
/// Kernel-internal senders (timers, OOM, tty) keep using send_signal —
/// their siginfo is SI_KERNEL with no sender.
pub fn send_signal_from_user(pid: u32, sig: i32) -> Result<(), i32> {
    if sig < 1 || sig > 64 {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let (sender_pid, sender_uid) = match crate::sched::current() {
        Some(t) => (t.pid(), t.cred().uid),
        None => (0, 0),
    };
    // sc150 (Session Q, launcher lane): early-boot service threads are
    // SIGKILLed mid-pthread_create (hiview/sdc OS_IPC threads, code=-9,
    // identical tails every boot) and the resulting IPC-session deaths
    // leave SA 501 (AppMgrService) unregistered — the direct cause of
    // the app children parking. NAME THE SENDER of every user SIGKILL.
    if sig == 9 {
        static K9_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if K9_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 80 {
            let scomm = crate::sched::current()
                .map(|t| t.comm())
                .map(|c| core::str::from_utf8(c).unwrap_or(""))
                .unwrap_or("")
                .trim_end_matches('\0');
            crate::pr_debug!(
                "SIGKILL-SEND from pid={} comm='{}' -> target pid={}",
                sender_pid,
                scomm,
                pid
            );
        }
    }
    send_signal_with_info(pid, SigInfo::new(sig, si_code::SI_USER, sender_pid, sender_uid))
}

/// oh-svc abort-reason dump: name the aborting binary/library and the
/// return chain at the moment of a self-raised SIGABRT. See the tap in
/// send_signal_from_user_tkill — runs on the raising task, in its
/// syscall context, so user registers and user memory are live.
///
/// Not inlined into the tkill path: it is an event-gated diagnostic,
/// and inlining it put its working set in the frame of every
/// tkill/tgkill call.
#[inline(never)]
fn abort_reason_dump(leader_tid: u32) {


    let task = match crate::sched::current() {
        Some(t) => t,
        None => return,
    };
    let (comm, tgid) = (task.comm(), task.tgid());
    let comm = core::str::from_utf8(comm).unwrap_or("").trim_end_matches('\0');

    let (rip, rsp) = {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::trap::current_task_pt_regs()
                .map(|r| (r.rip, r.rsp))
                .unwrap_or((0, 0))
        }
        #[cfg(not(feature = "x86_64"))]
        {
            (0u64, 0u64)
        }
    };
    crate::pr_warn!(
        "ABORT-DUMP tgid={} tid={} comm='{}' rip={:#x} rsp={:#x}",
        tgid,
        leader_tid,
        comm,
        rip,
        rsp
    );

    // address_space_arc is a safe framework fn (refcounted clone).
    let Some(aspace) = (task.address_space_arc()) else {
        crate::pr_warn!("ABORT-DUMP: no address space");
        return;
    };

    // Pass 1 (vma_read held, no name resolution): capture every
    // executable VMA's range. render_service maps hundreds of libraries;
    // the pass must cover ALL of them or the abort chain's return
    // addresses fall outside the snapshot.
    // On the heap: as a stack array this was 24,576 bytes, larger than
    // the whole 16 KiB kernel stack.
    let mut ranges: alloc::vec::Vec<(u64, u64, usize)> =
        alloc::vec![(0, 0, 0); 1024];
    let mut n = 0usize;
    {
        let vma_mgr = aspace.vma_read();
        for vma in vma_mgr.iter() {
            if n >= 1024 {
                break;
            }
            if !vma.flags().is_executable() {
                continue;
            }
            ranges[n] = (vma.start().as_usize() as u64, vma.end().as_usize() as u64, vma.offset());
            n += 1;
        }
    }

    // Pass 2: classify the user rip and the stack words; resolve the
    // owning library's name lazily (only for values that hit a range).
    let label = |addr: u64| -> alloc::string::String {
        for i in 0..n {
            let (s, e, _off) = ranges[i];
            if addr >= s && addr < e {
                let name = aspace.get_vma_file(s as usize).and_then(|file| {
                    // INV-SIG-FILEDENTRY-1: read-only dentry slot access
                    // on the pinned file — the raw edge lives in the
                    // root audited file.
                    let dentry = crate::boot_edges::file_dentry_slot(&file);
                    dentry.as_ref().map(|d| d.name.lock().clone())
                });
                return match name {
                    Some(name) => alloc::format!("{}+{:#x}", name, addr - s),
                    None => alloc::format!("exec+{:#x}", addr - s),
                };
            }
        }
        alloc::format!("{:#x}", addr)
    };
    crate::pr_warn!("ABORT-DUMP rip-in {}", label(rip));
    crate::pr_warn!("ABORT-MAPS n={} exec-vmas", n);

    // Return-chain scan: 64 qwords from user rsp upward; values landing
    // in an exec VMA print as lib+offset, everything else raw (the
    // abort chain can sit a few hundred bytes above rsp when CFI shims
    // pad the frames).
    let mut line = alloc::string::String::new();
    for i in 0..64u64 {
        let mut w = [0u8; 8];
        if crate::arch::uaccess_safe::copy_in(&mut w, (rsp + i * 8) as usize) != 0 {
            continue;
        }
        let v = u64::from_le_bytes(w);
        if v == 0 {
            continue;
        }
        let inside = ranges[..n].iter().any(|(s, e, _)| v >= *s && v < *e);
        if inside {
            line.push_str(&alloc::format!(" [{}]{}", i, label(v)));
        } else {
            line.push_str(&alloc::format!(" [{}]{:#x}", i, v));
        }
    }
    crate::pr_warn!("ABORT-STK{}", line);
}

/// Thread-directed user signal (tkill/tgkill — glibc raise() is tgkill):
/// identical to send_signal_from_user but the queued siginfo carries
/// si_code = SI_TKILL, exactly like Linux's do_send_specific(). Without
/// it a raise()d fatal signal (e.g. a SIGTERM suicide) died with no
/// sender information at all: the standard-signal bitmap-only path left
/// nothing for the delivery-time siginfo reconstruction, so the SIGDEATH
/// forensics printed si_pid=0/si_code=0 and the real sender stayed
/// invisible (gnome-session-binary SIGTERM hunt, fire-gate-merged-r1).
pub fn send_signal_from_user_tkill(tid: u32, sig: i32) -> Result<(), i32> {
    // gdm bring-up r9-r13: the mass SIGKILL storm bypassed every other
    // instrumented path; tkill/tgkill delivery was the silent one (the
    // legacy sys_tkill has NO tgid restriction — any process can
    // tkill(ANY_PID, SIGKILL)). Name caller + target for fatal signals.
    // gdmr29 (TEMPORARY widening to every signal): catch the SIGTRAP
    // sender that kills gdm-session-worker. Revert to 9/15 before merge.
    //
    // Reverted (print-audit lane, 2026-11, same revert as the KSIG twin
    // in send_signal_g): the widened `if true` put a ~40-char pr_err on
    // EVERY tkill/tgkill — pthread_kill, raise(), LTP thread tests —
    // 4000 budgeted lines ≈ 2.4 s of polled-16550 serial per boot (the
    // EXITGRP class, e2717687). The SIGTRAP hunt is closed; the 9/15
    // filter is restored. The next every-signal hunt should use a
    // dfx-switched tracepoint instead.
    if sig == Signal::SIGKILL as i32 || sig == Signal::SIGTERM as i32 {
        static TK_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        // OH boot lane 2026-11-12: dfx-gated (sigtrace). The OH churn
        // delivers kill/term per service restart and FFRT group
        // teardown — every one paid the emit lock + serial line for
        // this CLOSED hunt (100th's fresh record: 3.7k samples through
        // acquire_emit_lock on the signal/kill paths).
        if crate::trace::EVENT_SIGTRACE.armed()
            && TK_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4000
        {
            let (cp, cc) = crate::sched::current()
                .map(|t| (t.pid(), alloc::string::String::from(t.comm_str())))
                .unwrap_or((0, alloc::string::String::from("kernel")));
            crate::pr_err!(
                "TKSIG{}: caller pid={} comm='{}' -> tid={}",
                sig,
                cp,
                cc,
                tid
            );
        }
    }
    // oh-svc abort-reason tap (2026-10-31): a self-raised SIGABRT (musl
    // abort()) prints NOTHING — the OH image's stderr is /dev/null and
    // hilogd may never see the dying process — so render_service's abort
    // (first composition frame, tgid 896) died with no reason anywhere.
    // On the FIRST sig-6 of each process, dump the raiser's user rip/rsp
    // plus its exec-VMA map so the serial names the aborting library and
    // the return chain into it (musl raise keeps the caller frames live
    // on the stack; scanning rsp upward for code-region values gives the
    // poor-man's backtrace). Budgeted: one dump per tgid, 8 per boot.
    if sig == 6 {
        static ABORT_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        static LAST_TGID: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        // oh-svc T1 abort-reason tap (known-gap 4): the dump walks the
        // exec-VMA map and scans the user stack — gated behind
        // rux:ohhunt (retired dfx=ohhunt) so ordinary userspace aborts (glibc assertions in
        // LTP runs included) cost nothing.
        if crate::trace::EVENT_OHHUNT.armed()
            && ABORT_N.load(core::sync::atomic::Ordering::Relaxed) < 8
            && LAST_TGID.load(core::sync::atomic::Ordering::Relaxed) != tid
            && ABORT_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8
        {
            LAST_TGID.store(tid, core::sync::atomic::Ordering::Relaxed);
            // dfx-migrate: the abort also records into the unified
            // framework (rux:ohhunt kind=SIGABRT — the event is also
            // the family's arm switch). a=the dying tid, b=the raiser.
            let raiser = crate::sched::current().map(|t| t.pid() as u64).unwrap_or(0);
            crate::trace::trace_ohhunt(3, tid, raiser, 0);
            abort_reason_dump(tid);
        }
    }
    if sig < 1 || sig > 64 {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let (sender_pid, sender_uid) = match crate::sched::current() {
        Some(t) => (t.pid(), t.cred().uid),
        None => (0, 0),
    };
    // sc151: tgkill/raise suicide path of the SIGKILL-SEND tracer (see
    // send_signal_from_user).
    if sig == 9 {
        static K9T_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if K9T_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 80 {
            let scomm = crate::sched::current()
                .map(|t| t.comm())
                .map(|c| core::str::from_utf8(c).unwrap_or(""))
                .unwrap_or("")
                .trim_end_matches('\0');
            crate::pr_debug!(
                "SIGKILL-TKILL from pid={} comm='{}' -> target tid={}",
                sender_pid,
                scomm,
                tid
            );
        }
    }
    send_signal_with_info_directed(tid, SigInfo::new(sig, si_code::SI_TKILL, sender_pid, sender_uid))
}

/// Force-unblock a SYNCHRONOUS signal in the current task (Linux
/// force_sig parity for hardware faults).
///
/// A user-mode SIGSEGV/SIGBUS delivered to a thread that blocks the
/// signal stays pending forever: do_signal's `first_unmasked` filter
/// skips it, execution returns to the faulting pc, and the fault repeats
/// — an unkillable kernel-visible livelock (observed: Xorg's
/// InputThread, which blocks every signal via pthread_sigmask,
/// refaulting 88k+ times at one address). POSIX leaves blocked
/// synchronous signals undefined; Linux's observable behavior is that
/// hardware-generated signals are delivered regardless of the mask, so
/// the kernel clears the bit for the faulting thread before returning.
pub fn force_unblock_current(sig: i32) {
    if !(1..=64).contains(&sig) {
        return;
    }
    if let Some(t) = crate::sched::current() {
        t.sigmask &= !(1u64 << (sig - 1));
    }
}

/// A synchronous fault signal raised by the trap path for a TRACED task.
///
/// The reference's force_sig_fault() only queues the signal. On the return to
/// userspace get_signal() calls ptrace_signal() before any disposition, so
/// the tracer gets its signal-delivery stop first and the handler or the
/// default action runs only after the tracer passes the signal on. The
/// caller has queued `sig` on the current task; this unblocks it (so
/// do_signal selects it even under a mask the fault happened under) and
/// tells the caller to return to userspace instead of running the default
/// action itself.
pub fn fault_signal_reports_to_tracer_first(sig: i32) -> bool {
    match crate::sched::current() {
        Some(t) if t.tracer_pid() != 0 => {
            force_unblock_current(sig);
            true
        }
        _ => false,
    }
}

pub fn send_signal(pid: u32, sig: i32) -> Result<(), i32> {    // Check if signal number is valid
    send_signal_g(pid, sig, 1)
}

/// The DIRECTED twin of send_signal (the reference's PIDTYPE_PID):
/// synchronous fault forces (the trap paths' SIGSEGV/SIGILL/SIGFPE/
/// SIGBUS to the faulting task itself) — the signal_generate `grp`
/// word is 0.
pub fn send_signal_directed(pid: u32, sig: i32) -> Result<(), i32> {
    send_signal_g(pid, sig, 0)
}

fn send_signal_g(pid: u32, sig: i32, group: i32) -> Result<(), i32> {
    if sig < 1 || sig > 64 {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }

    // gdm bring-up r9-r12: the mass-SIGKILL storm's sender is still
    // unnamed after excluding sys_kill (prints), OOM (prints), sysrq
    // (prints), PID-ns teardown (instrumented, silent) and
    // kill_other_threads (instrumented, legitimate). This is the CORE
    // kernel-origin entry — name caller + target for every kernel
    // SIGKILL/SIGTERM until the storm is attributed.
    // gdmr29 (TEMPORARY widening to every signal): gdm-session-worker
    // dies of a pending SIGTRAP(5) right after jump_to_vt; the sender is
    // invisible under the 9/15 filter. Revert to 9/15 before merge.
    //
    // Reverted (perf-fork lane, 2026-11): the widening put a ~50-char
    // pr_err on EVERY kernel-origin signal send (a 4000 budget — the
    // first seconds of any fork storm burned ~650 us of polled-16550
    // time per SIGCHLD, ~2.6 s of pure serial per boot). The SIGTRAP
    // hunt is closed; the original 9/15 filter is restored. The next
    // every-signal hunt should use the (already gated) tracepoints.
    if sig == Signal::SIGKILL as i32 || sig == Signal::SIGTERM as i32 {
        static KS_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        // OH boot lane 2026-11-12: dfx-gated (sigtrace), same as the
        // TKSIG twin — the OH install churn's kill/term volume put this
        // print on the hot path of every service restart.
        if crate::trace::EVENT_SIGTRACE.armed()
            && KS_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 4000
        {
            let (cp, cc) = crate::sched::current()
                .map(|t| (t.pid(), alloc::string::String::from(t.comm_str())))
                .unwrap_or((0, alloc::string::String::from("kernel")));
            crate::pr_debug!(
                            "KSIG{}: caller pid={} comm='{}' -> target pid={} group={}",
                sig,
                cp,
                cc,
                pid,
                group
            );
        }
    }

    // PINNED lookup (R15-6): synchronize_rcu() is a no-op (RCU_GEN never
    // advances; only the Rcu softirq bumps it and is never raised), so an
    // unpinned lookup could hand back a Task that release_task() freed and
    // the buddy already reused. The wake below would then enqueue a dead
    // page into the runqueue (on_rq on the freed page reads false) — the
    // S-R illegal-instruction engine. TaskRef owns the pin for this whole
    // scope and releases it ONCE in its Drop; a manual task_put here as
    // well double-released the receiver's refcount (pin -1, Drop -1) and
    // free_task_slot fired on a task still linked in the pid hash and its
    // parent's child list — the slim4 fio-corruption regression (freed
    // task read as pid=0xdeadbeef in pid-1's wait4 walk).
    let task_ref = match crate::process::task_ref::TaskRef::from_pinned(
        crate::process::pid_hash::pid_hash_lookup_pinned(pid),
    ) {
        Some(t) => t,
        None => return Err(crate::errno::Errno::NoSuchProcess.as_neg_i32()),
    };

    send_signal_locked(&*task_ref, pid, sig, group)
}

/// Signal-sending core, operating on a PINNED task pointer.
///
/// SAFETY: `task_ptr` is pinned (task_refcnt held by the caller); it cannot
/// be freed for the duration of this call.
fn send_signal_locked(
    task: &crate::process::task::Task,
    _pid: u32,
    sig: i32,
    group: i32,
) -> Result<(), i32> {
    send_signal_locked_info(task, sig, None, group)
}

/// Signal-sending core with optional siginfo (rt_sigqueueinfo family and
/// kernel-generated signals like SIGCHLD that carry a payload).
/// `si: Option<SigInfo>` — queued (RT: appended, standard: coalesced) so
/// SA_SIGINFO handlers and sigtimedwait readers see the real fields.
///
/// `group` is the reference's `type != PIDTYPE_PID` word for the
/// signal:signal_generate tracepoint: 1 = directed at the thread group
/// (kill/SIGCHLD/sigqueue family), 0 = directed at this one thread
/// (tkill/tgsigqueueinfo/force_sig fault paths/SIGPIPE).
///
/// The mask check uses the TARGET TASK's per-thread sigmask (Linux
/// wants_signal): the shared SignalStruct's mask field is not per-thread,
/// and threads routinely run with different blocked sets.
///
/// `task` is borrowed from the caller's PINNED handle (task_refcnt held
/// by the caller) — liveness is the pin's, not this fn's problem.
fn send_signal_locked_info(
    task: &crate::process::task::Task,
    sig: i32,
    si: Option<SigInfo>,
    group: i32,
) -> Result<(), i32> {
    use crate::signal::Signal;

    // The signal:signal_generate tracepoint — the reference fires it
    // once per __send_signal at the outcome (its `ret:` label) with the
    // result code: 0 delivered, 1 ignored, 2 already pending (standard
    // signals coalesce in the bitmap), 4 overflow-fail. Emission is a
    // closure over the outcome so every return path records with the
    // same field set; armed() gates the whole thing to two relaxed
    // loads when off. `already_std` (the reference's legacy_queue) is
    // read BEFORE the first queue mutation and reused by every later
    // outcome.
    let si_errno = si.as_ref().map(|i| i.si_errno).unwrap_or(0);
    let si_code = si.as_ref().map(|i| i.si_code).unwrap_or(0);
    let emit = |result: i32| {
        if crate::trace::EVENT_SIGNAL_GENERATE.armed() {
            let words = crate::trace::comm_to_words(&*task.comm());
            crate::trace::record(
                &crate::trace::EVENT_SIGNAL_GENERATE,
                [
                    sig as u64,
                    si_errno as u64,
                    si_code as u64,
                    words[0],
                    words[1],
                    task.pid() as u64,
                    group as u64,
                    result as u64,
                    0,
                    0,
                ],
            );
        }
    };
    // legacy_queue(): a STANDARD signal already pending coalesces — the
    // second send does not queue a new instance (result 2 below). RT
    // signals always queue, so they stay "delivered".
    let already_std = sig >= 1
        && sig < SIGRTMIN
        && (task.pending.get_all() >> (sig - 1)) & 1 == 1;

    // Namespace view of the sender: the receiver must read si_pid as the
    // sender's pid INSIDE ITS OWN pid namespace (0 when the sender has no
    // pid there — a kill from an ancestor namespace, LTP pidns16/pidns30).
    // Kernel info-carrying sends stamp the GLOBAL pid; translate once
    // here so every queue below stores the receiver-local value
    // (reference __send_signal copies through task_pid_nr_ns).
    let si = si.map(|mut info| {
        // Only pid-bearing layouts translate: the kill/rt classes
        // (si_code <= 0: SI_USER/SI_TKILL/SI_QUEUE/SI_MESGQ...) and
        // SIGCHLD (CLD_* codes are positive but the layout still carries
        // the child pid at 16). POLL_IN/POLL_OUT SIGIO payloads reuse
        // that offset for si_band and must pass through untouched.
        let pid_layout =
            info.si_code <= 0 || info.si_signo == Signal::SIGCHLD as i32;
        if pid_layout && info.si_pid > 0 {
            info.si_pid = crate::process::ns::translate_sender_pid_ns(
                info.si_pid as u32,
                task.ns_pid.as_ref(),
            ) as i32;
        }
        info
    });

    // sc93 launcher gate: a cross-process SIGKILL to a wedged launcher
    // means the AMS lifecycle timeout fired AND the userspace DFX dumper
    // already failed on this process (every LIFECYCLE_TIMEOUT freeze
    // artifact reports "failed to fully dump due to timeout"). The
    // kernel dumps the wedged threads itself before they die — park
    // futex word + value, rip/rsp, file-backed frames. Runs before
    // anything is queued or the target is woken, so the park state is
    // still intact.
    if sig == Signal::SIGKILL as i32 {
        let t_comm = task.comm();
        let t_len = t_comm.iter().position(|&b| b == 0).unwrap_or(t_comm.len());
        if let Ok(t_str) = core::str::from_utf8(&t_comm[..t_len]) {
            if t_str.contains("launcher") {
                crate::sync::futex::kill_dump_tgid(task.tgid() as u32);
            }
        }
    }

    // KILLTRACE (sigterm hunt): name the sender of fatal signals.
    // Coverage: every SIGTERM (rare in practice), cross-group SIGKILLs, and
    // SIGSEGV/SIGKILL to watched comms (gnome-session*/ls — the session
    // chain forensics targets). Same-group SIGKILLs are skipped — that is
    // exit_group's kill_other_threads teardown noise, not an external kill.
    // The origin tag decodes as: 0=SI_USER(kill), -6=SI_TKILL(tgkill/raise),
    // 1/2=SEGV_*(hardware fault), 0x80=SI_KERNEL; no tag = info-less
    // kernel-internal sender (timer/mq/pdeathsig paths). Rate-limited so a
    // runaway killer cannot flood the console.
    //
    // RETIRED (probe-retire): the trace was unconditional (it fired on
    // every systemd SIGTERM/SIGHUP of a service unit). It now lives
    // behind the existing signal-family switch (rux:sigtrace (retired dfx=sigtrace)) — the same
    // gate the other signal forensics in this file use — so an ordinary
    // boot is silent and a signal hunt can still arm it.
    if crate::trace::EVENT_SIGTRACE.armed()
        && (sig == Signal::SIGKILL as i32
            || sig == Signal::SIGTERM as i32
            || sig == Signal::SIGSEGV as i32
            || sig == Signal::SIGHUP as i32)
    {
        static KILLTRACE_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if let Some(cur) = crate::sched::current() {
            {
                let same_group = cur.tgid() == task.tgid();
                let s_comm = (*cur).comm();
                let s_len = s_comm
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(s_comm.len());
                let t_comm = task.comm();
                let t_len = t_comm
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(t_comm.len());
                let t_str = core::str::from_utf8(&t_comm[..t_len]).unwrap_or("?");
                let watched = t_str.starts_with("gnome-session") || t_str.starts_with("ls");
                let group_teardown = same_group && sig == Signal::SIGKILL as i32;
                let interesting = sig == Signal::SIGTERM as i32
                    || sig == Signal::SIGHUP as i32
                    || (sig == Signal::SIGKILL as i32 && !same_group)
                    || watched;
                if interesting
                    && !group_teardown
                    && KILLTRACE_N.fetch_add(
                        1, core::sync::atomic::Ordering::Relaxed) < 300
                {
                    match si {
                        Some(i) => crate::pr_info!(
                            "KILLTRACE: pid={}({}) -> pid={}({}) tgid={} ppid={} sig={} origin={:#x}",
                            cur.pid(),
                            core::str::from_utf8(&s_comm[..s_len])
                                .unwrap_or("?"),
                            task.pid(),
                            t_str,
                            task.tgid(),
                            task.ppid(),
                            sig,
                            i.si_code,
                        ),
                        None => crate::pr_info!(
                            "KILLTRACE: pid={}({}) -> pid={}({}) tgid={} ppid={} sig={} origin=none",
                            cur.pid(),
                            core::str::from_utf8(&s_comm[..s_len])
                                .unwrap_or("?"),
                            task.pid(),
                            t_str,
                            task.tgid(),
                            task.ppid(),
                            sig,
                        ),
                    }
                }
            }
        }
    }

    // Linux semantics for the global init ("only signals it has a handler
    // for are DELIVERED", signal(7)) are enforced at DELIVERY time in
    // do_signal — never here at send time. The old send-time discard
    // dropped BLOCKED signals before they could pend, which broke the
    // pid-1 reaper pattern: OH init (and systemd) block SIGCHLD and read
    // it through a signalfd, so no handler is ever installed. With the
    // send-time filter every SIGCHLD to init vanished at the exit-notify
    // path — init never reaped, dead services stayed zombies, and the
    // critical-service restart (foundation hosts ams/bms/wms) never ran
    // (OH boots died at bootanimation.finished with foundation SIGKILLed
    // and unreaped). Linux's sig_ignored() explicitly exempts blocked
    // signals ("Blocked signals are never ignored"); the SIGNAL_UNKILLABLE
    // check lives in get_signal() — after dequeue, on the delivery path.
    // do_signal reproduces that: for pid 1, a dequeued signal without an
    // installed handler is discarded instead of executed (SIGKILL/SIGSTOP
    // included — you cannot install handlers for those), so the LTP
    // kill10 broadcast-kill protection is preserved, while pending
    // blocked signals stay observable via signalfd/sigwaitinfo as on
    // Linux. Kernel-forced kills of a crashing init bypass do_signal (the
    // trap path calls do_exit directly), so a genuinely broken init still
    // dies.

    // SIGKILL and SIGSTOP cannot be ignored
    if sig == Signal::SIGKILL as i32 || sig == Signal::SIGSTOP as i32 {
        // (KILLTRACE logging happens at the top of this function — it
        // covers SIGKILL/SIGTERM/SIGSEGV with sender attribution.)
        if let Some(info) = si {
            task.pending.add_info(info);
        } else {
            task.pending.add(sig);
        }
        signal_wake_up(task as *const crate::process::task::Task as *mut crate::process::task::Task);
        // P1 signalfd hook: wake signalfd readers of this task.
        crate::fs::event_notify::signalfd_notify_task(task as *const crate::process::task::Task as *mut crate::process::task::Task);
        emit(if already_std { 2 } else { 0 });
        return Ok(());
    }

    // Idle task has no signal handling
    let signal_ref: &SignalStruct = match task.signal.as_ref() {
        Some(s) => s,
        None => {
            task.pending.add(sig);
            signal_wake_up(task as *const crate::process::task::Task as *mut crate::process::task::Task);
            // P1 signalfd hook: wake signalfd readers of this task.
            crate::fs::event_notify::signalfd_notify_task(task as *const crate::process::task::Task as *mut crate::process::task::Task);
            emit(if already_std { 2 } else { 0 });
            return Ok(());
        }
    };

    // SFDDBG (launcher bring-up): trace every signal TO pid 1 through the
    // send path — disposition, block state, pending-after. OH init blocks
    // SIGCHLD and reads it via signalfd; any silent drop here wedges the
    // whole service-restart machinery. Rate-limited. Serial-cleanliness:
    // opt-in via rux:sfddbg (retired dfx=sfddbg) (every child exit reaches here on ordinary
    // boots too).
    if task.pid() == 1
        && crate::trace::EVENT_SFDDBG.armed()
    {
        static SFDDBG_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if SFDDBG_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 200 {
            let disp = signal_ref
                .get_action(sig)
                .map(|a| match a.action() {
                    SigActionKind::Default => "DFL",
                    SigActionKind::Ignore => "IGN",
                    SigActionKind::Handler => "HND",
                })
                .unwrap_or("none");
            let blocked = task.sigmask & (1u64 << (sig - 1)) != 0;
            crate::pr_info!(
                "SFDDBG: send->pid1 sig={} disp={} blocked={} pending={:#x}",
                sig,
                disp,
                blocked,
                task.pending.get_all()
            );
        }
    }

    // Linux sig_ignored() ordering: BLOCKED signals are NEVER ignored —
    // check the block mask BEFORE the SIG_IGN discard. A task that blocks
    // a signal and consumes it via signalfd/sigwaitinfo (systemd's and OH
    // init's reaper: block SIGCHLD, read it from a signalfd, SIG_IGN
    // disposition untouched) must see it pend; the old order ran the
    // Ignore-drop first and the signal vanished before the fd could ever
    // observe it (OH boots: init never reaped a single child; every dead
    // service stayed zombie and the critical-service restart never ran).
    //
    // Linux prepare_signal(): a SIG_IGN disposition (and not blocked)
    // discards the signal BEFORE it is marked pending. The old
    // add-then-remove left a transient pending bit that
    // wait_event_interruptible polls could observe — the waiter then
    // returned -ERESTARTSYS for a signal that vanished before delivery,
    // leaking the raw -512 sentinel to userspace as a bogus errno.
    //
    // sig_task_ignored() exception: a TRACED task never ignores a signal
    // (Linux's ptrace check exempts only SIGKILL/SIGSTOP, which bypass
    // this path anyway) — the tracer must see every delivery as a
    // signal-delivery-stop, even one whose disposition is SIG_IGN (LTP
    // ptrace01/ptrace05: a TRACEME'd child SIG_IGN'ing a signal, or the
    // default-ignored SIGCHLD, still has to stop when the signal arrives).
    let sig_blocked = sig >= 1
        && sig <= 64
        && task.sigmask & (1u64 << (sig - 1)) != 0;
    if !sig_blocked {
        if let Some(action) = signal_ref.get_action(sig) {
            // (vfs-alias lane) sig_kernel_ignore() arm — Linux sig_ignored()
            // is SIG_IGN **OR SIG_DFL over the default-discard set**
            // (SIGCHLD/SIGURG/SIGWINCH; signal(7)'s "ignore" column).
            // execve resets every handler to SIG_DFL (POSIX), so every
            // post-exec task holds SIGCHLD at kind=Default: each child
            // exit previously pended SIGCHLD on the parent, and any
            // interruptible wait in the parent — a blocked read of a
            // $( ) substitution pipe, the toybox-sh command-substitution
            // shape — returned -EINTR. Toybox readall treats ANY read
            // error as fatal (no EINTR retry), so one SIGCHLD landing
            // while the shell sat in read() emptied the whole
            // substitution: the intermittent empty-read class on the
            // debug-acceptance read loops (66/200 on the $(printf hello)
            // floor probe, 10-17% per file on the 8-file acceptance
            // harness). The reference never wakes an interruptible
            // sleeper for these signals at all; discarding at send
            // mirrors that. Blocked signals are exempt (checked above —
            // signalfd/sigwaitinfo consumers keep them pending), traced
            // tasks are exempt (the tracer must see every signal as a
            // stop), and SIGCONT stays OUT of the default-discard set on
            // purpose: its continue side effect must fire even at SIG_DFL
            // (the reference prepare_signal runs it before the ignore
            // drop; ours lives on the delivery path), so dropping the
            // send would strand a stopped task.
            let dfl_ignore = sig == Signal::SIGCHLD as i32
                || sig == Signal::SIGURG as i32
                || sig == Signal::SIGWINCH as i32;
            let ignored = match action.action() {
                SigActionKind::Ignore => true,
                SigActionKind::Default => dfl_ignore,
                SigActionKind::Handler => false,
            };
            if ignored && task.tracer_pid() == 0 {
                emit(1);
                return Ok(());
            }
        }
    }

    // Add signal to pending set BEFORE checking mask.
    // Masked signals stay pending and will be delivered when unmasked.
    //
    // Linux __send_signal(): real-time signals with a user-class si_code
    // (SI_TKILL/SI_QUEUE/... — si_code < 0) allocate a sigqueue that is
    // charged against RLIMIT_SIGPENDING; when the limit is exhausted the
    // send fails EAGAIN (kill()-originated SI_USER is exempt — kill is
    // not allowed to fail EAGAIN). Standard signals coalesce in the
    // bitmap and never take this path.
    if let Some(info) = si {
        if info.si_signo >= SIGRTMIN && info.si_code < 0 {
            // irqsave: the rlimits spinlock is shared with IRQ context
            // (scheduler_tick reads RLIMIT_CPU of current via
            // Task::rlimit's lock_irqsave). A plain-lock holder
            // interrupted by its own CPU's tick self-deadlocks the tick
            // at IF=0 — the both-CPU-freeze DEADLOCK-spin class (the
            // spinner prints at Task::rlimit+0x89; verified byte-exact
            // on the OH A/B pollwake roll pw-5 and cg-1's storm).
            let limit = task.rlimits.lock_irqsave()[crate::process::task::rlimit_res::SIGPENDING].0;
            if limit != u64::MAX && task.pending.rt_queued_count() as u64 >= limit {
                emit(4);
                return Err(crate::errno::Errno::TryAgain.as_neg_i32());
            }
        }
        task.pending.add_info(info);
    } else {
        task.pending.add(sig);
    }

    // Check if the signal is blocked FOR THIS THREAD — still pending,
    // just not delivered now.
    if sig >= 1 && sig <= 64 {
        let bit = 1u64 << (sig - 1);
        if task.sigmask & bit != 0 {
            // A blocked signal that just became pending must still WAKE
            // interruptible sleepers (Linux wakes sigtimedwait/sigwait
            // pollers; si block state only delays handler delivery).
            // Without this, a task that entered rt_sigtimedwait and THEN
            // received the (blocked) signal it waits for slept forever —
            // the LTP sigwait family hang (sigtimedwait01/sigwait01/
            // sigwaitinfo01/rt_sigtimedwait01). Waking is always safe:
            // every sleeper re-checks its own condition and re-sleeps if
            // unmet.
            signal_wake_up(task as *const crate::process::task::Task as *mut crate::process::task::Task);
            // P1 signalfd hook: a BLOCKED signal is exactly the signalfd
            // use case (the app blocks the mask and reads via the fd) —
            // no handler path will run, so this wake is the only thing
            // that unblocks a read(sfd) on this signal.
            crate::fs::event_notify::signalfd_notify_task(task as *const crate::process::task::Task as *mut crate::process::task::Task);
            emit(if already_std { 2 } else { 0 });
            return Ok(());
        }
    }

    // Default or Handler disposition — wake the target so an
    // interruptible sleeper reaches the delivery point.
    signal_wake_up(task as *const crate::process::task::Task as *mut crate::process::task::Task);
    // P1 signalfd hook: wake signalfd readers of this task (in-mask
    // signals are typically blocked, so they stay pending and are only
    // observable through the fd — this wake is what unblocks read(sfd)).
    crate::fs::event_notify::signalfd_notify_task(task as *const crate::process::task::Task as *mut crate::process::task::Task);
    emit(if already_std { 2 } else { 0 });
    Ok(())
}

/// Send a signal with a user-supplied si_code (rt_sigqueueinfo family).
///
/// Queues a full SigInfo for real-time signals (sigwaitinfo consumers)
/// and falls back to the plain bitmap for standard signals.
pub fn send_signal_info(pid: u32, sig: i32, si_code: i32) -> Result<(), i32> {
    if sig < 1 || sig > 64 {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let my_pid = crate::process::current_pid();
    let my_uid = match crate::sched::current() {
        Some(c) => (*c).cred().uid,
        None => 0,
    };
    let info = SigInfo::new(sig, si_code, my_pid, my_uid);
    send_signal_with_info(pid, info)
}

impl SigInfo {
    /// Attach an rt-payload (si_value) to this SigInfo.
    ///
    /// The _rt/_mesgq sifields layout is si_pid@16, si_uid@20, then the
    /// 8-byte sigval union at offset 24 — the first 8 bytes of `_rest`.
    /// Consumed by SA_SIGINFO handlers (mq_notify SIGEV_* delivery).
    pub fn with_sigval(mut self, sival: u64) -> Self {
        self._rest[0..8].copy_from_slice(&sival.to_ne_bytes());
        self
    }

    /// Fill the _sigpoll layout (SIGIO from O_ASYNC/fasync delivery):
    /// si_band at offset 16 (8 bytes, overlapping si_pid/si_uid) and
    /// si_fd at offset 24. Consumers (sigtimedwait, SA_SIGINFO handlers)
    /// decode both to identify the ready descriptor.
    pub fn set_band_fd(&mut self, band: &[u8; 8], fd: i32) {
        self.si_pid = i32::from_ne_bytes(band[0..4].try_into().unwrap());
        self.si_uid = u32::from_ne_bytes(band[4..8].try_into().unwrap());
        self._rest[0..4].copy_from_slice(&fd.to_ne_bytes());
    }
}

/// Send a signal carrying a fully-formed kernel SigInfo.
///
/// Used by kernel-originated signals whose payload matters to userspace
/// (SIGCHLD si_code/si_status from child exit is the canonical case:
/// SA_SIGINFO handlers — toybox timeout, glib's child reaper, systemd —
/// decode the child's outcome from these fields).
///
/// Thread-group-directed (the reference's PIDTYPE_TGID): kill(2)/SIGCHLD/
/// sigqueue family — the signal_generate `grp` word is 1.
pub fn send_signal_with_info(pid: u32, info: SigInfo) -> Result<(), i32> {

    // gdm bring-up r17: EVERY info-carrying send funnels here — the
    // storm's SI_USER(9,sender) infos bypassed all the wrapper prints,
    // so name caller + target + info at the core itself.
    if info.si_signo == 9 || info.si_signo == 15 {
        static SWI_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if SWI_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 120 {
            let (cp, cc) = crate::sched::current()
                .map(|t| (t.pid(), alloc::string::String::from(t.comm_str())))
                .unwrap_or((0, alloc::string::String::from("kernel")));
            crate::pr_debug!(
                "SWI{}: caller pid={}({}) -> pid={} info signo={} code={:#x} sipid={} siuid={}",
                info.si_signo, cp, cc, pid,
                info.si_signo, info.si_code, info.si_pid, info.si_uid
            );
        }
    }
    send_signal_with_info_g(pid, info, 1)
}

/// The DIRECTED twin of send_signal_with_info (the reference's
/// PIDTYPE_PID): tkill/tgsigqueueinfo, synchronous fault forces
/// (SIGSEGV/SIGBUS on the faulting thread), SIGPIPE from a pipe write —
/// the signal_generate `grp` word is 0.
pub fn send_signal_with_info_directed(pid: u32, info: SigInfo) -> Result<(), i32> {
    send_signal_with_info_g(pid, info, 0)
}

fn send_signal_with_info_g(pid: u32, info: SigInfo, group: i32) -> Result<(), i32> {
    let sig = info.si_signo;
    if sig < 1 || sig > 64 {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    // PINNED lookup (R15-6, same contract as send_signal_g): TaskRef
    // owns the pin and releases it once in Drop — NO manual task_put
    // (the double release was the slim4 fio-corruption regression;
    // see send_signal_g).
    let task_ref = match crate::process::task_ref::TaskRef::from_pinned(
        crate::process::pid_hash::pid_hash_lookup_pinned(pid),
    ) {
        Some(t) => t,
        None => return Err(crate::errno::Errno::NoSuchProcess.as_neg_i32()),
    };
    // childhang lane (rux:chbracket-gated): the silent child hang dies
    // with its boot, so the only reliable observation point is the
    // fatal-signal delivery itself — the runner's 35 s budget kills the
    // hung bench with SIGTERM(+SIGKILL) and the boot powers down. At
    // that moment dump the victim's EXACT position: trap frame (user
    // rip/rsp/orig_rax — the spin or the blocked syscall, named) and a
    // low-fd snapshot with per-pipe readable counts (which benchmp
    // control byte is missing, per direction). Bench-shaped targets
    // only (comm prefix "lat_"), budget 8/boot. See the event doc.
    if (sig == 9 || sig == 15) && crate::trace::EVENT_CHBRACKET.armed() {
        static CHB_N: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if CHB_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
            let comm = alloc::string::ToString::to_string(&task_ref.comm_str());
            if comm.starts_with("lat_") {
                crate::trace::trace_chbracket(0, task_ref.pid(), sig as u64, 0);
                use crate::console::putchar_no_lock as chput;
                let mut s = alloc::string::String::new();
                use core::fmt::Write;
                // resume-hunt: execution-truth fields. arm = the per-task
                // resume-delivery word (magic "RS" in the top 16 bits +
                // jiffies at arm): non-zero means the switch chain
                // affirmed this task and its first instruction NEVER
                // ran. pk/claim name the pick state machine at kill.
                let armw = task_ref.resume_arm_word();
                let _ = write!(
                    s,
                    "CHBRACKET pid={} comm='{}' sig={} state={:?} on_cpu={} ti_cpu={} pk={} claim={} arm={:#x} arm_age={} ",
                    task_ref.pid(),
                    comm,
                    sig,
                    task_ref.state(),
                    task_ref.on_cpu() as u8,
                    task_ref.ti_cpu(),
                    task_ref.pick_state(),
                    task_ref.running_on_cpu.load(core::sync::atomic::Ordering::Relaxed),
                    armw,
                    if (armw >> 48) == crate::process::task::Task::RESUME_ARM_MAGIC {
                        crate::drivers::timer::get_jiffies()
                            .wrapping_sub(armw & 0xFFFF_FFFF_FFFF)
                    } else {
                        0
                    }
                );
                #[cfg(feature = "x86_64")]
                {
                    let ra = task_ref.thread.callee.ret_addr as u64;
                    let rsym = crate::debug::ksyms::lookup(ra)
                        .map(|(n, _, off)| alloc::format!("{}+{:#x}", n, off))
                        .unwrap_or_else(|| alloc::string::String::from("?"));
                    let _ = write!(s, "retaddr={:#x} ({}) ", ra, rsym);
                }
                #[cfg(feature = "x86_64")]
                match task_ref.pt_regs_ref() {
                    Some(r) => {
                        let mode = if r.cs & 3 == 3 { "user" } else { "kernel" };
                        let sym = crate::debug::ksyms::lookup(r.rip)
                            .map(|(n, _, off)| alloc::format!("{}+{:#x}", n, off))
                            .unwrap_or_else(|| alloc::string::String::from("?"));
                        let _ = write!(
                            s,
                            "frame={} rip={:#x} ({}) rsp={:#x} orig_rax={}\n",
                            mode, r.rip, sym, r.rsp, r.orig_rax as i64
                        );
                    }
                    None => {
                        let _ = writeln!(s, "frame=none");
                    }
                }
                #[cfg(not(feature = "x86_64"))]
                {
                    let _ = writeln!(s, "frame=<arch-gated>");
                }
                if let Some(ft) = task_ref.try_fdtable() {
                    for fd in 0usize..8 {
                        if let Some(f) = ft.get_file_borrow(fd) {
                            match crate::fs::pipe::oh67_pipe_ready(f) {
                                Some((readable, wclosed)) => {
                                    let _ = write!(
                                        s,
                                        "fd{}=pipe:readable={} wclosed={} fl={:#x}@{:#x} fid={}",
                                        fd, readable, wclosed,
                                        f.flags_bits(),
                                        f as *const _ as usize,
                                        f.file_id
                                    );
                                }
                                None => {
                                    let _ = write!(
                                        s,
                                        "fd{}=file fl={:#x}@{:#x} fid={}",
                                        fd,
                                        f.flags_bits(),
                                        f as *const _ as usize,
                                        f.file_id
                                    );
                                }
                            }
                            let _ = write!(s, " ");
                        }
                    }
                    let _ = writeln!(s);
                }
                for &c in s.as_bytes() {
                    chput(c);
                }
                // resume-hunt: per-CPU ownership truth at the freeze
                // instant. The frozen tasks' slots name their CPUs
                // (on_cpu=1); these lines say whether each CPU is (a)
                // genuinely still inside the named task's switch chain
                // (SWITCHING_OUT set + fresh), (b) parked mid-chain
                // (marker aged), or (c) running something else entirely
                // while the slot lies (the lost-release terminal state).
                #[cfg(feature = "x86_64")]
                {
                    use crate::console::putchar_no_lock as chput2;
                    // The victim's address-space root, for the CR3 match
                    // check against the remote-bt capture.
                    let victim_root = task_ref.address_space_arc().map(|m| m.root_ppn());
                    let pend = task_ref.pending.signal.load(core::sync::atomic::Ordering::Relaxed);
                    let mut s3 = alloc::string::String::new();
                    use core::fmt::Write;
                    let _ = write!(
                        s3,
                        "CHBRACKET-VICTIM pid={} mm_root={:?} pending={:#x} ticks_total={}\n",
                        task_ref.pid(),
                        victim_root,
                        pend,
                        crate::fs::procfs::interrupts::timer_count(task_ref.ti_cpu().max(0) as usize)
                    );
                    let _ = write!(s3, "CHBRACKET-CPU");
                    for c in 0..crate::config::MAX_CPUS.min(8) {
                        let sw =
                            crate::sched::sched::SWITCHING_OUT[c].load(core::sync::atomic::Ordering::Acquire);
                        let swj =
                            crate::sched::sched::switching_out_jif_of(c).unwrap_or(0);
                        let cur = crate::arch::x86_64::smp::current_task_ptr_of(c);
                        let curpid = if cur == 0 {
                            0u64
                        } else {
                            // pid offset: read via the borrow edges.
                            crate::sched::edges::task_shared(cur as *mut crate::process::task::Task).pid() as u64
                        };
                        let _ = write!(
                            s3,
                            " cpu{}: cur_pid={} sw=0x{:x} sw_age_jif={} ticks={}",
                            c,
                            curpid,
                            sw,
                            crate::drivers::timer::get_jiffies().wrapping_sub(swj),
                            crate::fs::procfs::interrupts::timer_count(c)
                        );
                    }
                    let _ = writeln!(s3);
                    for &c in s3.as_bytes() {
                        chput2(c);
                    }
                    // Remote stacks of the OTHER cpus: names what a
                    // slot-naming cpu is actually executing at the
                    // freeze instant (mid-loop in the victim's context
                    // vs idle vs a foreign task). The second sample 1 s
                    // later answers "is the rip MOVING" (a genuinely
                    // spinning task samples at different rips; a parked
                    // cpu repeats the same rip) — the discriminator the
                    // single sample could not provide.
                    // NMI backtrace (reference nmi_trigger_cpumask_backtrace):
                    // a maskable IPI cannot reach an IF=0 CPU; the NMI class
                    // can, and each target prints its own interrupted context.
                    let my = crate::arch::cpu_id() as usize;
                    let mut m = 0u64;
                    for c in 0..crate::config::MAX_CPUS.min(64) {
                        if c != my && crate::arch::smp::cpu_started(c) {
                            m |= 1u64 << c;
                        }
                    }
                    crate::debug::nmi_backtrace::trigger_cpumask_backtrace(m);
                }
                // resume-hunt: the bench PAIR freezes together but only
                // the signal target receives the fatal signal — dump
                // every OTHER lat_ task here too (compact one-liner),
                // or the child's frozen ownership state is never
                // observed (smoke1: the child sat linked+pickable on its
                // runqueue at kill with no record of it).
                crate::process::pid_hash::pid_hash_for_each_task(|t| {
                    if CHB_N.load(core::sync::atomic::Ordering::Relaxed) > 8 {
                        return;
                    }
                    let c2 = alloc::string::ToString::to_string(&t.comm_str());
                    if !c2.starts_with("lat_") || t.pid() == task_ref.pid() {
                        return;
                    }
                    let armw2 = t.resume_arm_word();
                    let mut s2 = alloc::string::String::new();
                    let _ = write!(
                        s2,
                        "CHBRACKET-PEER pid={} comm='{}' state={:?} on_cpu={} ti_cpu={} pk={} claim={} arm={:#x} exec={:#x} ",
                        t.pid(),
                        c2,
                        t.state(),
                        t.on_cpu() as u8,
                        t.ti_cpu(),
                        t.pick_state(),
                        t.running_on_cpu.load(core::sync::atomic::Ordering::Relaxed),
                        armw2,
                        t.sched_entity()
                            .sum_exec_runtime
                            .load(core::sync::atomic::Ordering::Relaxed)
                    );
                    #[cfg(feature = "x86_64")]
                    {
                        let ra2 = t.thread.callee.ret_addr as u64;
                        let sp2 = t.thread.sp as usize;
                        let rsym2 = crate::debug::ksyms::lookup(ra2)
                            .map(|(n, _, off)| alloc::format!("{}+{:#x}", n, off))
                            .unwrap_or_else(|| alloc::string::String::from("?"));
                        let _ = write!(s2, "retaddr={:#x} ({}) sp={:#x}", ra2, rsym2, sp2);
                        if sp2 > 0x1000 {
                            let w0 = crate::sync::edges::read_volatile_u64(sp2);
                            let w1 = crate::sync::edges::read_volatile_u64(sp2 + 8);
                            let w2 = crate::sync::edges::read_volatile_u64(sp2 + 16);
                            let _ = write!(s2, " stk={:#x},{:#x},{:#x}", w0, w1, w2);
                        }
                    }
                    let _ = writeln!(s2);
                    for &c in s2.as_bytes() {
                        chput(c);
                    }
                });
            }
        }
    }
    send_signal_locked_info(&*task_ref, sig, Some(info), group)
}

/// Send a signal to all processes in a given process group.
///
/// Used by the TTY ISIG handler to deliver SIGINT/SIGQUIT/SIGTSTP
/// to the foreground process group.
pub fn send_signal_to_pgid(pgid: u32, sig: i32) {
    // Broadcast over the PID hash so sleeping tasks receive it too; each
    // target still goes through the kill permission check (kernel-originated
    // signals from the TTY layer pass because init runs as root).
    crate::process::pid_hash::pid_hash_for_each_task(|task| {
        // The walk hands &Task under the bucket lock — plain safe reads.
        if task.pgid() == pgid && crate::security::can_send_signal(task.cred()) {
            let _ = send_signal(task.pid(), sig);
        }
    });
}

pub fn park_stopped_task(task: *mut crate::process::task::Task) {
    use crate::process::task::TaskState;

    // SAFETY (the one adopt edge): park_stopped_task parks the CURRENT
    // task; the running task's slot cannot be freed while this CPU
    // executes it, across every schedule() in the loop below — the
    // running-task contract extended to the park window because the
    // parker IS the owner.
    let t = match crate::process::task_ref::TaskBorrow::from_raw(task) {
        Some(t) => t,
        None => return,
    };

    // Sleeping with SIE=0 on this hart would starve the timer; every
    // blocking syscall re-enables IRQs before schedule() (see do_wait).
    crate::arch::cpu::restore_irq(true);
    loop {
        crate::sched::schedule();
        if t.state().contains(TaskState::STOPPED) {
            // schedule() returned without a resume (preempt refusal /
            // next == prev fast path). Keep parking unless a deliverable
            // signal needs a disposition decision.
            if t.pending.first_unmasked(t.sigmask).is_none() {
                continue;
            }
        }
        break;
    }
}

/// SIGNAL_UNKILLABLE test: global init (pid 1) AND the init of any
/// non-initial pid namespace (ns-local pid 1). The reference sets
/// SIGNAL_UNKILLABLE on every pid-namespace init — a container's pid 1
/// survives kill(1, SIGKILL) from INSIDE the namespace just like the
/// global init survives broadcast kills (LTP pidns04).
fn is_unkillable_init(t: &crate::process::task::Task) -> bool {
    if t.pid() == 1 && t.tgid() == 1 {
        return true;
    }
    t.ns_pid.is_some() && t.ns_local_pid == 1
}

/// Check and process signals (called before kernel returns to user space)
///
/// # Arguments
///
/// * `regs` - PtRegs pointer, passed from trap.S
///
/// The `#[no_mangle]` export shim lives in the root audited file
/// (crate::boot_edges, INV-SIG-ENTRY-1) — this file is
/// #![forbid(unsafe_code)] and cannot carry the attribute; the symbol
/// name (what trap.S calls) is unchanged.
pub extern "C" fn check_and_deliver_signals(regs: *mut crate::arch::pt_regs::PtRegs) {
    // forkprof trace: the trap-exit signal gate (every user return).
    if crate::debug::forkprof::trace_on() {
        crate::debug::forkprof::trace(13, crate::sched::get_current_pid()); // T_SIGCHECK
    }
    use crate::sched;

    // ^C interrupt path (review批次8): deliver any ISIG character the UART
    // RX IRQ recorded. Must run even when no signal is pending YET — this
    // delivery is what CREATES the pending signal, and it lets ^C reach a
    // busy foreground task that is not blocked in read().
    crate::console::tty_isig_deliver_pending();

    // Ctrl-Alt-Del path: same task-context delivery rule. The input
    // detectors (UART RX IRQ, evdev) only latch an atomic; the SIGINT to
    // init (or the immediate-reboot cascade) runs here.
    crate::process::reboot::cad_deliver_pending();

    // regs is the trap handler's frame pointer (the one frame edge
    // lives inside do_signal); sched::current() returns a typed &mut.
    {
        if regs.is_null() {
            return;
        }

        if let Some(current) = sched::current() {
            let pending = current.pending().get_all();
            // If there are pending signals, process them
            if pending != 0 {
                do_signal(regs);
            } else {
                // SMP lost-wait fix: no deliverable signal on this trip to
                // userspace — still reinstate a mask saved by rt_sigsuspend.
                // do_signal performs this restore on ITS paths, but it only
                // runs when something is pending; without this branch a
                // sigsuspend that returned EINTR while its triggering
                // signal was consumed elsewhere leaked the temporary
                // suspend mask PERMANENTLY (observed: dash's SIGCHLD left
                // blocked forever — `wait` wedged, whole system hung).
                // Mirrors Linux's restore_saved_sigmask() tail in
                // arch_do_signal_or_restart, which runs unconditionally.
                if (*current).sigmask_restore_valid {
                    (*current).sigmask = (*current).sigmask_restore;
                    (*current).sigmask_restore_valid = false;
                }
            }
        }
    }
}

// ============================================================================
// ============================================================================
// Signal Helper Functions
// ============================================================================

/// Check if current process has pending (unmasked) signals
///
///
/// This function checks for unmasked pending signals.
/// It considers the process signal mask (sigmask), only returning unblocked signals.
///
/// # Returns
/// * `true` - Has pending signals
/// * `false` - No pending signals
///
/// # Use Cases
/// - Check for `-EINTR` return in sleep syscalls
/// - Check for signal interrupt in `do_wait()`
/// - Check for signal arrival in any potentially blocking operation
///
/// # Example
/// ```no_run
/// # use rux::signal;
/// Fatal-signal check (the reference's `fatal_signal_pending` shape):
/// SIGKILL pending and unblocked. SIGKILL is unblockable in the
/// reference; the mask term keeps parity with blocked-kill corner
/// cases. Killable sleeps (the mutex_lock_killable family, exec's
/// de_thread drain) break out on this instead of parking forever —
/// the escape that lets a SIGKILLed member of a threading group
/// always reach its exit.
pub fn fatal_signal_pending() -> bool {
    use crate::sched;

    // sched::current() returns a typed &mut Task reference.
    if let Some(current) = sched::current() {
        let pending = current.pending.get_all();
        const SIGKILL_BIT: u64 = 1 << 8; // signal 9
        (pending & !current.sigmask & SIGKILL_BIT) != 0
    } else {
        false
    }
}

/// Check for signal arrival in any potentially blocking operation
///
/// # Example
/// ```no_run
/// # use rux::signal;
/// // Check for signals in sleep loop
/// loop {
///     if signal_pending() {
///         // Signal arrived, return EINTR
///         return -4_i64 as u64;  // EINTR
///     }
///     // Continue waiting...
/// }
/// ```
pub fn signal_pending() -> bool {
    use crate::sched;

    // sched::current() returns a typed &mut Task reference.
    if let Some(current) = sched::current() {
        // Get pending signals
        let pending_signals = current.pending.get_all();

        // If no pending signals, return false directly
        if pending_signals == 0 {
            return false;
        }

        // Check for unmasked signals
        // sigmask contains blocked signals
        let blocked_signals = current.sigmask;

        // If there are pending unmasked signals, return true
        (pending_signals & !blocked_signals) != 0
    } else {
        false
    }
}

/// Wake up process and set state (for signal wakeup)
///
///
/// When signal arrives, need to wake up sleeping process to handle signal.
/// This function will:
/// 1. Wake up process from sleep state (set to Running)
/// 2. Set need_resched flag, trigger scheduling
///
/// # Arguments
/// * `task` - Task to wake up
/// * `state` - Original task state (for verifying if sleeping)
///
/// # Returns
/// * `true` - Successfully woke up
/// * `false` - Task not in sleep state or invalid pointer
///
/// # Use Cases
/// - Wake up target process after sending signal in `kill` syscall
/// - Wake up parent process to handle SIGCHLD in `do_exit()`
/// - Any scenario requiring asynchronous wake up of sleeping process
///
pub fn signal_wake_up_state(task: *mut crate::process::task::Task, state: crate::process::task::TaskState) -> bool {
    if task.is_null() {
        return false;
    }

    // SAFETY (the one adopt edge): callers hold a live handle (the
    // current task, a pid-hash pin, or a tree-lock-protected parent) —
    // the same short-read contract TaskBorrow documents; the wake below
    // does not yield, so the borrow lives to its end.
    let t = match crate::process::task_ref::TaskBorrow::from_raw(task) {
        Some(t) => t,
        None => return false,
    };
    let task_state = t.state();

    // Wake sleeping tasks, and also STOPPED tasks (R7-3): a stopped
    // task was dequeued when it scheduled away, so SIGCONT/SIGKILL must
    // re-enqueue it — otherwise it can never be continued or killed
    // (job-control DoS: Ctrl+Z then kill -9 does nothing).
    //
    // R46: also route a RUNNING task that is on NO CPU (on_cpu == 0)
    // into Task::wake_up. Such a state is not producible by the
    // scheduler itself (off-CPU prev leaves __schedule either
    // RUNNING+linked or !RUNNING+unlinked) — it is the B-form phantom,
    // and without this it would be permanently unwakeable: every wake
    // of a "RUNNING" target was refused here. Task::wake_up's
    // GRQ-locked re-check authoritatively separates the genuine phantom
    // (healed + linked) from a queued/on-CPU RUNNING task (refused).
    // R49: the on_cpu == 0 condition was dropped — an ORPHANED pick
    // mark (RUNNING, unlinked, owned by no CPU's current slot) reads
    // on_cpu == 1 and is the same unwakeable phantom; only
    // wake_up_enqueue's locked current-slot scan can tell it from a
    // mark a CPU genuinely owns mid-pick. Route every RUNNING suspect;
    // the authoritative re-check refuses the legitimate ones.
    // A signal wakes a sleeper only when its state matches `state`: the
    // reference wake_up_state() returns without touching a task whose
    // state has none of the requested bits, so an UNINTERRUPTIBLE sleeper
    // is not woken by a signal. `state` used to be ignored here, and every
    // signal woke every sleeper: the vfork parent (uninterruptible by
    // contract) resumed when SIGCHLD arrived for an unrelated child,
    // glibc took that for the end of the vfork and unmapped the stack its
    // spawn child was only just starting on.
    let sleeper_matches = task_state.bits() & state.bits() != 0;
    if sleeper_matches
        || task_state.contains(TaskState::STOPPED)
        || task_state == TaskState::new(TaskState::RUNNING)
    {
        // Task::wake_up is the safe-enqueue entry (its GRQ-locked
        // re-check owns the exclusion); the raw hand-off stays the wake
        // path's interface.
        crate::process::Task::wake_up(task);

        true
    } else {
        false
    }
}

/// Wake up process (ignore state check)
///
///
/// Wakes INTERRUPTIBLE sleepers, stopped tasks and the phantom class
/// described in `signal_wake_up_state()`; an UNINTERRUPTIBLE sleeper stays
/// asleep.
///
/// # Arguments
/// * `task` - Task to wake up
///
/// # Returns
/// * `true` - Successfully woke up
/// * `false` - Invalid pointer
pub fn signal_wake_up(task: *mut crate::process::task::Task) -> bool {
    signal_wake_up_state(task, crate::process::task::TaskState::new(TaskState::INTERRUPTIBLE))
}

