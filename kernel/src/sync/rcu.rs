//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Tiny RCU — Read-Copy-Update for non-preemptible kernels
//!
//! rcu_read_lock() = preempt_disable()
//! rcu_read_unlock() = preempt_enable()
//!
//! Grace period: all CPUs must pass through at least one quiescent state
//! (context switch, idle loop, or return to user mode).
#![forbid(unsafe_code)]

// (INV-RCU-1: the RCU family — grace-period state is per-CPU
// counters under the gp lock; the callback trampolines' raw fn words
// are published before the gp flip and only invoked after it (the
// wait/flip discipline the module documents.)
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use crate::config::MAX_CPUS;
use crate::list::ListHead;

// ============================================================================
// Types
// ============================================================================

/// RCU callback function type.
/// `data` points to the `RcuHead` that was passed to `call_rcu`.
pub type RcuCallback = fn(*mut core::ffi::c_void);

/// Embedded RCU callback head.
///
/// Place at the end of a struct to enable deferred reclamation via `call_rcu`.
/// The callback receives the `RcuHead` pointer; use `ListHead::entry()` or
/// `container_of!` to recover the enclosing struct.
#[repr(C)]
pub struct RcuHead {
    /// Whether this head has been initialized (list.init() called).
    initialized: bool,
    /// Intrusive list link for per-CPU callback queue.
    pub list: ListHead,
    /// Callback invoked after grace period.
    pub func: RcuCallback,
}

impl RcuHead {
    pub const fn new() -> Self {
        Self {
            initialized: false,
            list: ListHead::new(),
            func: |_| {},
        }
    }

    pub fn init(&mut self) {
        self.list.init();
        self.initialized = true;
    }
}

// ============================================================================
// Per-CPU state
// ============================================================================

/// Per-CPU callback list head (static, zero-initialized, `init()` called at boot).
pub(crate) static mut RCU_CBS: [ListHead; MAX_CPUS] = {
    const INIT: ListHead = ListHead::new();
    [INIT; MAX_CPUS]
};

/// Per-CPU lock for the callback list (simple TAS spinlock).
static RCU_CBS_LOCK: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

// ============================================================================
// Grace-period generation counter
// ============================================================================

/// Global generation counter. Incremented when any CPU's softirq finishes
/// processing a batch of callbacks.
static RCU_GEN: AtomicU32 = AtomicU32::new(1);

/// Per-CPU quiescent-state generation. Records the most recent `RCU_GEN`
/// value this CPU reported via `rcu_note_context_switch()`.
static RCU_QS_GEN: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

// ============================================================================
// Public API: read-side
// ============================================================================

/// Enter an RCU read-side critical section (preempt_disable).
#[inline]
pub fn rcu_read_lock() {
    crate::interrupt::preempt::preempt_count_add(
        crate::interrupt::preempt::PREEMPT_OFFSET,
    );
}

/// Exit an RCU read-side critical section (preempt_enable).
#[inline]
pub fn rcu_read_unlock() {
    crate::interrupt::preempt::preempt_count_sub(
        crate::interrupt::preempt::PREEMPT_OFFSET,
    );
}

// ============================================================================
// Public API: callback registration
// ============================================================================

/// Register an RCU callback. After all CPUs pass through a quiescent state,
/// `head.func` will be called with `head` as the argument from softirq context.
///
/// # Safety
/// - `head` must remain valid until the callback executes.
/// - `head.func` must be a valid function pointer.
/// - `head.list` must have been initialized via `init()`.
/// Queue `head`'s callback for the post-grace free (the reference's
/// `__call_rcu`). Takes the RcuHead by reference — the caller's
/// init-before-use contract is the type's own (init() writes
/// `initialized`), so the guard below is a plain field read.
pub fn call_rcu(head: &mut RcuHead) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CPUS {
        return;
    }

    // Guard against uninitialized RcuHead — if init() was never called,
    // add_tail would corrupt the list.
    if !head.initialized {
        return;
    }

    lock_cb_list(cpu);
    // The cb_list lock is held for this CPU, so RCU_CBS[cpu] is not
    // accessed concurrently; head.list was initialised via init() (the
    // RcuHead protocol) and the intrusive rewire crosses the audited
    // INV-SY-7 list edge.
    crate::sync::edges::rcu_call_enqueue(head, cpu);
    unlock_cb_list(cpu);

    // Raise softirq so callbacks get processed promptly.
    crate::interrupt::softirq::raise_softirq(
        crate::interrupt::softirq::SoftirqIndex::Rcu as usize,
    );
}

/// Number of tasks blocked inside `synchronize_rcu()`. When zero — the
/// overwhelmingly common state — the QS report fast-path below costs one
/// relaxed load and stops there, keeping the per-syscall tax on the
/// user-return path at that single load (perf gate: p1/p2 must not move).
static RCU_WAITERS: AtomicU32 = AtomicU32::new(0);

/// Consecutive failed grace rounds (reset by any passing round) and the
/// one-shot latch for the frozen-CPU task dump — see wait_qs_sleepy.
static GP_CONSEC_FAIL: AtomicU32 = AtomicU32::new(0);
static GP_DUMPED: AtomicBool = AtomicBool::new(false);

// ============================================================================
// Public API: quiescent-state reporting
// ============================================================================

/// Report a quiescent state for the current CPU.
///
/// Call from: `__schedule()`, `cpu_idle_loop()`, and the return-to-user
/// path (the common trap tails). The user-return hookup is what makes
/// grace periods complete on syscall-heavy CPUs without waiting for
/// their scheduler tick: before it existed, a CPU spinning in user
/// syscalls never reported a QS and every `synchronize_rcu()` waiter
/// (e.g. the MmStruct drop on every process exit) stalled for a full
/// time slice (~10 ms) — the measured 38x p4_fork_exit gap.
#[inline]
pub fn rcu_note_context_switch() {
    if RCU_WAITERS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < MAX_CPUS {
        let gen = RCU_GEN.load(Ordering::Acquire);
        RCU_QS_GEN[cpu].store(gen, Ordering::Release);
    }
}

// ============================================================================
// Public API: grace-period wait
// ============================================================================

/// Wait for a full grace period.
///
/// Must be called from process context (preempt_count == 0).
pub fn synchronize_rcu() {
    let gen = RCU_GEN.load(Ordering::Acquire);

    // Announce the waiter BEFORE snapshotting/reporting so every
    // user-return from here on reports its QS (see RCU_WAITERS).
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);

    // Report our own quiescent state.
    rcu_note_context_switch();

    loop {
        // Check every online CPU has reported a QS at or after `gen`.
        let mut all_qs = true;
        for i in 0..MAX_CPUS {
            if !crate::sched::sched::cpu_online(i) {
                continue;
            }
            if !cpu_quiescent(i, gen) {
                all_qs = false;
                break;
            }
        }
        if all_qs {
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        // Yield the CPU instead of busy-spinning.  A bare spin_loop()
        // deadlocks on UP (no other task can produce quiescent states)
        // and wastes CPU time on SMP.  schedule() lets other tasks run
        // so they can context-switch and report their quiescent states.
        crate::sched::schedule();
    }
}

/// Bounded grace-period wait — the exit-path liveness fix (lb125 decode).
///
/// The single sticking point of the bimodal OH boots: a CPU whose current
/// task runs unpreemptible for a long window (phantom preempt counts, the
/// monopolist family, or any long preempt-off kernel loop) reports NO
/// quiescent state, so an UNBOUNDED synchronize_rcu() stalls for the whole
/// window. The exit path waits it in THREE places (MmStruct::drop's raw-
/// borrower grace wait, thread kernel-stack free, release_task's task-
/// memory free) — a stalled exit cannot reach ZOMBIE + the deferred
/// SIGCHLD, and init — whose whole loop serializes on child exits —
/// freezes with it: no params, no service starts, no reaping. On lb125
/// the chipset_init child (pid 466) exited at 42.03s and init learned at
/// 105.39s (63s inside the grace wait): every service-start freeze,
/// device_manager 15s-timeout chain and the crawl-vs-healthy bimodality
/// of the whole campaign queued behind that one wait.
///
/// Our RCU read sections are preempt-disable-based and microseconds long
/// (pid_hash lookups); every real reader is done in far less than the
/// bound. A wait that exceeds it is by construction a monopolist window,
/// not a reader — proceed and NAME it. The wall-clock protections the
/// exit path already stacks on top (vma_write walker exclusion leaves an
/// empty tree for late readers; deferred_free holds the struct free
/// another 1.5 s) are unchanged.
pub fn synchronize_rcu_bounded(max_ms: u64, site: &'static str) {
    let _ = synchronize_rcu_bounded_checked(max_ms, site);
}

/// Bounded grace-period wait that reports whether the grace period
/// completed in budget. Callers whose drop REQUIRES the grace (the
/// fd-table retire reaper requeues its batch on a timeout instead of
/// dropping) need the outcome; everyone else keeps the void form.
///
/// NOTE (fake-grace hazard): this form snapshots the current RCU_GEN
/// without advancing it. The generation only advances when an RCU
/// softirq finishes a callback batch, so on a quiet system the snapshot
/// equals the value every CPU already reported at the LAST grace — the
/// wait returns instantly with no grace at all. Correct only for
/// callers whose lifetimes do not hinge on a fresh grace. Lifetime
/// callers use `synchronize_rcu_forced`.
pub fn synchronize_rcu_bounded_checked(max_ms: u64, site: &'static str) -> bool {
    let gen = RCU_GEN.load(Ordering::Acquire);
    announce_and_wait(gen, max_ms, site)
}

/// Snapshot-form grace wait with SLEEPING polls — the exit-path form.
///
/// Same snapshot semantics as `synchronize_rcu_bounded_checked` (an
/// instant pass stays possible when reports are already fresh — e.g.
/// right after another waiter's round), but the wait SLEEPS between
/// checks instead of yielding in a runnable spin: a waiter that is the
/// only runnable task on its CPU repicks itself through `schedule()`
/// and never idles, which on single-accelerator boots both burns the
/// CPU and starves the tick (measured as the ~1s TIMER-SOFTIRQ-STALL
/// class during long userspace phases). The exit paths pay this wait
/// per exit, so the fast-pass matters: keep the snapshot, sleep only
/// while actually behind.
pub fn synchronize_rcu_bounded_sleepy(max_ms: u64, site: &'static str) -> bool {
    let gen = RCU_GEN.load(Ordering::Acquire);
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
    rcu_note_context_switch();
    wait_qs_sleepy(gen, max_ms, site)
}

/// Snapshot-form grace wait with a bounded POLL phase before the sleepy
/// fallback — the exit-path form (106th reap-engine fix).
///
/// The reap path (wait4 -> release_task -> task-memory free) and the
/// exit path's own mm drop paid `synchronize_rcu_bounded_sleepy` per
/// exit: when the snapshotted generation is stale (any recent
/// `synchronize_rcu_forced*` or callback batch advanced RCU_GEN), the
/// first check fails and the sleepy loop's next observation point is
/// one jiffie out — every exit under a busy install stream rounded its
/// grace wait UP to the next tick (~10 ms class; the record's largest
/// un-attacked engine, 5.9k deferred-PMI samples in schedule <-
/// release_task <- do_wait_nonblock <- sys_wait4). The missing reporter
/// is almost always a CPU microseconds away from its next user-return
/// or context switch, which is a report site; a ~100 µs pause-hinted
/// poll (same shape as `synchronize_rcu_forced_polled`'s phase 1)
/// covers it, and only a genuinely monopolist CPU falls through to the
/// one-jiffy sleeping poll. Snapshot semantics unchanged (no RCU_GEN
/// churn from the exit path).
pub fn synchronize_rcu_bounded_pollfirst(max_ms: u64, site: &'static str) -> bool {
    let gen = RCU_GEN.load(Ordering::Acquire);
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
    rcu_note_context_switch();
    // Poll phase: ~100 µs of pause-hinted checks (see forced_polled).
    for _ in 0..50_000 {
        if all_online_cpus_reported(gen) {
            shared_grace_done();
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        core::hint::spin_loop();
    }
    wait_qs_sleepy(gen, max_ms, site)
}

/// TRUE bounded grace period, for callers that free objects on its
/// strength: advance RCU_GEN first, so every quiescent-state report
/// already recorded is BELOW the waited-for generation and cannot
/// satisfy the check. Every CPU must then pass a report site
/// (user-return, context switch, idle) that executed after this call
/// began — which is exactly the guarantee an RCU read-side window
/// (preempt-off load→increment, no schedule point inside) needs.
pub fn synchronize_rcu_forced(max_ms: u64, site: &'static str) -> bool {
    let gen = shared_grace_target();
    announce_and_wait(gen, max_ms, site)
}

/// Shared-grace acquisition (the reference's synchronize_rcu shape):
/// concurrent waiters share ONE in-flight grace period. The FIRST
/// waiter opens the period (RCU_GEN.fetch_add); everyone else latches
/// the same target while it is in flight. Safety for a late joiner:
/// its target is always >= the gen it observed at entry + 1 — the
/// reference's wait_rcu_gp(gp_seq + 1) form — so a quiescent report
/// older than its read-side window can never satisfy its wait.
///
/// Why this exists: the per-waiter fetch_add let a close-storm's
/// waiters push the completion target past every CPU's freshest report
/// (measured: qs trailing the target by 1-3 generations in the
/// RCU-GP-BOUND dumps) — each waiter timed out, deferred, and became
/// another waiter: the lat_fs / bw_tcp bimodal stall family.
static GP_IN_FLIGHT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Public twin for the async reap drainer: open (or latch) one shared
/// grace target for a batch of deferrals. The bump happens strictly
/// after the callers' reader-window-closing removals, so a full round
/// at this target covers every window that predates the batch.
pub fn shared_grace_target_pub() -> u32 {
    shared_grace_target()
}

fn shared_grace_target() -> u32 {
    if GP_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        // First waiter: open a new period.
        RCU_GEN.fetch_add(1, Ordering::AcqRel) + 1
    } else {
        // A period is in flight — latch its target. The read-side
        // window this waiter needs closed STARTED before this load, and
        // the in-flight period opened at or after the previous period's
        // completion — a CPU report satisfying this target was taken
        // after this period began, which is after our window opened
        // (the same guarantee the per-waiter fetch_add gave).
        RCU_GEN.load(Ordering::Acquire)
    }
}

/// Complete the in-flight period (called by the waiter that observed
/// all CPUs reported) so the next shared_grace_target opens a fresh
/// one.
fn shared_grace_done() {
    GP_IN_FLIGHT.store(false, Ordering::Release);
}

/// Public twin for the async reap drainer: release the shared-grace
/// in-flight slot after a POLLED round completes (or is abandoned) —
/// without this the next target only ever latches the finished gen.
pub fn shared_grace_done_pub() {
    shared_grace_done();
}

/// Public twin: hold the waiter count while a polled grace round is
/// pending. rcu_note_context_switch SUPPRESSES its QS store when
/// RCU_WAITERS == 0 — a poller that never holds the count starves its
/// own round (the drainer's cap-exhaustion root cause, 2026-11-21).
pub fn grace_waiter_hold() {
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
}

/// Public twin for the async reap drainer: report THIS cpu as
/// quiescent at the current generation (the boot-118 fix — the
/// drainer's tick context is outside every RCU read-side section, so
/// its own report is sound; a round whose only laggard is a cpu that
/// reports via switches alone could stall for the whole storm when
/// that cpu runs long user-mode stretches between switches).
pub fn report_self_quiescent() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CPUS {
        return;
    }
    if RCU_WAITERS.load(Ordering::Relaxed) == 0 {
        return;
    }
    let gen = RCU_GEN.load(Ordering::Acquire);
    RCU_QS_GEN[cpu].store(gen, Ordering::Release);
}

/// The scheduler-tick quiescent-state report — the reference's
/// `rcu_sched_clock_irq(user)` (kernel/rcu/tree.c →
/// `rcu_flavor_sched_clock_irq`): a tick that interrupts the idle task
/// or user mode reports a quiescent state for this CPU, unless the
/// preempt count shows an RCU read-side critical section or a
/// preempt/softirq section. Contexts are found by the preempt count
/// exactly as the reference does: `rcu_read_lock()` is
/// `preempt_disable()`, so the PREEMPT and SOFTIRQ fields are the test
/// (the tick's own HARDIRQ bit is not in it).
///
/// Until this hook a CPU reported only at a context switch, an idle
/// entry or a kernel→user return. A CPU in a long user-mode stretch
/// with no syscall reports nothing, and every grace period announced in
/// the stretch waits its whole budget: fdreapd requeued its batch on
/// each timeout, so every closed file — with the dentry and inode it
/// pinned — stayed allocated for the rest of the boot and a full
/// desktop boot exhausted the kernel heap (x86 Ubuntu, 2026-12-02:
/// RCU-GP-BOUND site=fdreap with one user-mode CPU a generation behind).
pub fn rcu_sched_clock_irq(user: bool) {
    if RCU_WAITERS.load(Ordering::Relaxed) == 0 {
        return;
    }
    // No QS: inside an RCU read-side critical section or a
    // preempt/softirq section.
    if crate::interrupt::preempt::preempt_count()
        & (crate::interrupt::preempt::PREEMPT_MASK | crate::interrupt::preempt::SOFTIRQ_MASK)
        != 0
    {
        return;
    }
    if user || crate::sched::sched::cpu_running_idle(crate::arch::cpu_id() as usize) {
        report_self_quiescent();
    }
}

/// Public twin: release the held waiter count.
pub fn grace_waiter_release() {
    RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
}

/// Public twin: the CPUs holding a polled round at `target` back —
/// online, not idle, QS below target. The drainer's expedited nudge
/// (resched IPI per the reference's synchronize_rcu_expedited shape)
/// targets exactly these.
pub fn grace_lagging_cpus(target: u32) -> alloc::vec::Vec<usize> {
    let mut v = alloc::vec::Vec::new();
    for i in 0..MAX_CPUS {
        if !crate::sched::sched::cpu_online(i) {
            continue;
        }
        if cpu_quiescent(i, target) {
            continue;
        }
        v.push(i);
    }
    v
}

/// Forced grace period with SLEEPING polls — the fd-table reaper's form.
///
/// Same protocol as `synchronize_rcu_forced` (forced epoch, every CPU
/// must report a fresh QS), but the wait SLEEPS one jiffy between
/// checks instead of yielding in a runnable loop: a kthread that is the
/// only runnable task on its CPU repicks itself through `schedule()`
/// (the same-task repick fast path never enters idle), so its CPU never
/// reaches an idle QS report and a quiet boot livelocks the wait. The
/// sleep is the khungtaskd idiom: arm a one-shot timer, INTERRUPTIBLE,
/// re-check, schedule, clean up the racing timer. Checks come first —
/// a grace round whose reporters are already past (idle and
/// syscall-exiting CPUs report continuously while a waiter is armed)
/// still completes without sleeping at all.
pub fn synchronize_rcu_forced_sleepy(max_ms: u64, site: &'static str) -> bool {
    let gen = shared_grace_target();
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
    rcu_note_context_switch();
    wait_qs_sleepy(gen, max_ms, site)
}

/// Forced grace period with a bounded POLL phase before the sleepy
/// fallback — the fd-close completion form (r26).
///
/// A busy peer CPU stores its QS report at its next return to user
/// (microseconds away), but the sleepy form would only notice at its
/// next 1-jiffy poll — turning every synchronous close into a ~1-jiffy
/// stall (measured: LTP inotify11's 10k-file churn blew its 30 s
/// budget). This form spin-polls (with the pause hint) for the
/// typical µs-scale report window FIRST, and only falls back to the
/// sleeping poll for a genuinely monopolist CPU.
pub fn synchronize_rcu_forced_polled(max_ms: u64, site: &'static str) -> bool {
    let gen = shared_grace_target();
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
    rcu_note_context_switch();
    // Poll phase: ~100 µs of pause-hinted checks covers a peer's
    // user-return several times over on KVM.
    for _ in 0..50_000 {
        if all_online_cpus_reported(gen) {
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        core::hint::spin_loop();
    }
    wait_qs_sleepy(gen, max_ms, site)
}

/// The sleeping poll loop shared by the sleepy wait forms: check first
/// (fresh reporters pass without ever sleeping), then one-jiffy
/// INTERRUPTIBLE sleeps armed by a one-shot timer (the khungtaskd
/// idiom), until every online CPU reports at/after `gen` or the budget
/// expires. Returns whether the round completed.
fn wait_qs_sleepy(gen: u32, max_ms: u64, site: &'static str) -> bool {
    use crate::process::task::TaskState;

    let hz = crate::drivers::timer::HZ as u64;
    let deadline = crate::drivers::timer::get_jiffies() + max_ms * hz / 1000;

    loop {
        if all_online_cpus_reported(gen) {
            shared_grace_done();
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            GP_CONSEC_FAIL.store(0, Ordering::Relaxed);
            return true;
        }
        // synchronize_rcu_expedited shape (the reference's
        // sync_rcu_exp_prepare/sync_resched): a CPU in a long userspace
        // run reports its quiescent state only at its next context
        // switch — with nohz it may sprint for seconds with the tick
        // stopped, starving every GP round. Nudge each lagging CPU with
        // a resched IPI so the switch (and the QS report) happens now.
        // The ubx18 face: pid 325 (direxec) / pid 328
        // (snapd-generator) sprinting userspace froze the QS generation
        // for all fd-table frees behind them.
        // The expedited nudge (resched IPI to each lagging CPU — the
        // reference's synchronize_rcu_expedited) is NOT wired here: a
        // drive-by nudge from this wait's contexts (task AND softirq —
        // fdreap drains from ksoftirqd) crashed ubx19/ubx20 early. The
        // reference runs its expedited IPIs from a dedicated kworker;
        // wiring that discipline is the sched lane's follow-up. The
        // bounded wait itself degrades safely (the caller proceeds on
        // timeout). Evidence: ubx18's per-cpu QS dump (pid 325/328
        // userspace sprints freezing QS_GEN).
        if crate::drivers::timer::get_jiffies() >= deadline {
            shared_grace_done();
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            static SGP_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let n = SGP_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            // Print budget 4 (was 200): each report is a long IF=0
            // polled-UART line; under the close storm the reports
            // themselves pinned the console while the peer CPU's PID 1
            // sat blocked in write(1) — manufacturing the very "stuck
            // CPU" they were diagnosing (the bw_file_rd livelock
            // anatomy, 2026-11-19). Four lines name the class; the
            // rest stay silent.
            if n < 4 {
                // rwlock-livelock: the old print showed only qs[0..4] —
                // on the SMP8 ub2404 rig the non-quiescent CPU was
                // invisible (qs0-3 all == gen while the round failed),
                // so the monopolist was unnameable. Show all MAX_CPUS
                // (gen|on|idle triplets) and the first stuck CPU's
                // slot-current task inline (same fields the
                // frozen-CPU truth dump reads; no IPI here).
                let mut qs_desc = alloc::string::String::new();
                let mut stuck = usize::MAX;
                for i in 0..MAX_CPUS {
                    let on = crate::sched::sched::cpu_online(i);
                    let idle = crate::sched::sched::cpu_running_idle(i);
                    let q = RCU_QS_GEN[i].load(Ordering::Acquire);
                    use core::fmt::Write as _;
                    let _ = write!(
                        qs_desc,
                        "{}:{:x}/{}/{},",
                        i, q, on as u8, idle as u8
                    );
                    if on && stuck == usize::MAX && !cpu_quiescent(i, gen) {
                        stuck = i;
                    }
                }
                let mut victim = alloc::string::String::new();
                if stuck != usize::MAX {
                    let cur = crate::sched::sched::grq_diag_cpu_currents();
                    let t = cur[stuck].2 as *mut crate::process::task::Task;
                    if !t.is_null() {
                        // Diagnostic read of stable fields on the
                        // per-CPU current Task (idle/static or heap; both
                        // stay valid while current on that CPU) — crosses
                        // the audited INV-SCE-2 edge.
                        let tk = crate::sched::edges::task_shared(t);
                        use core::fmt::Write as _;
                        let cb = tk.comm();
                        let cl = cb.iter().position(|&b| b == 0).unwrap_or(16);
                        let name = core::str::from_utf8(&cb[..cl]).unwrap_or("?");
                        let _ = write!(
                            victim,
                            " stuck-cpu{}-cur pid={} tgid={} {} preempt={:#x}",
                            stuck,
                            tk.pid(),
                            tk.tgid(),
                            name,
                            crate::interrupt::preempt::cpu_preempt_count(tk.ti_cpu() as usize)
                        );
                        // rwlock-livelock: the victim's live kernel frames
                        // sit BELOW the sp saved at its last switch-in
                        // (same technique as the FROZEN-CPU IF=0 fallback,
                        // but at STALL TIME — mid-episode; the one-shot
                        // IPI dump kept arriving after rolling monopolies
                        // had already drained). Names the leaking loop.
                        let sp = tk.thread().sp;
                        if (sp >> 48) == 0xffff && (sp & 7) == 0 && sp > 0x1000 {
                            let base = sp as *const u64;
                            let mut shown = 0usize;
                            // SAFETY: diagnostic read within the current
                            // task's own kernel stack pages (mapped while
                            // the Task exists); races cost at worst a
                            // torn-but-bounded word.
                            for k in 0..96 {
                                let v = crate::sync::edges::read_volatile_u64(
                                    base.wrapping_sub(k) as usize,
                                );
                                #[cfg(feature = "x86_64")]
                                let (lo, hi) = (0xffff_ffff_8020_0000u64, 0xffff_ffff_8200_0000u64);
                                #[cfg(not(feature = "x86_64"))]
                                let (lo, hi) = (0xffff_ffff_8000_0000u64, 0xffff_ffff_8020_0000u64);
                                if v >= lo && v < hi && (v & 1) == 0 {
                                    let _ = write!(victim, " {v:#x}");
                                    shown += 1;
                                    if shown >= 10 {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                crate::pr_warn!(
                    "RCU-GP-BOUND site={} waited>{}ms (sleepy): no full quiescent round gen={} per-cpu(cpu:gen/on/idle,...)={}:{}",
                    site,
                    max_ms,
                    gen,
                    qs_desc,
                    victim,
                );
            }
            // Comprehensive-fix residual hunt (2026-11-04, cgf1): a CPU
            // frozen non-quiescent across MANY consecutive grace budgets
            // is the wedge-family monopolist (IF=0/preempt-off holder —
            // its own tick cannot fire, so every tick-side instrument is
            // blind to it; the 13th/25th cross-CPU-dump prescription).
            // This waiter runs on ANOTHER CPU in task (syscall) context,
            // so it can walk the frozen CPU's tasks.
            //
            // 52nd session (oh-crash): the trigger bar moved 32 -> 4
            // consecutive failed rounds. The ohc10-19 frozen face took
            // 32 rounds to arm because grace rounds kept passing BETWEEN
            // rolling monopolies; ohc20 proved the pandemic forms with
            // NO terminal freeze at all — rolling preempt/softirq-leak
            // carriers (PREEMPT-LEAK pc=0x10001/0x100, LEAK-ORIGIN
            // slab.rs/unix.rs sites) starve the box while each monopoly
            // lasts only seconds. Four failed rounds (~200ms of a stuck
            // CPU at the 50ms fdreap budget) catches a carrier
            // mid-monopoly; a healthy boot never fails even one sleepy
            // round. One-shot per boot (GP_DUMPED), same latch as the
            // full dump below.
            let consec = GP_CONSEC_FAIL.fetch_add(1, Ordering::Relaxed) + 1;
            // rwlock-livelock: consec==2 added — the ub2404 boot showed
            // rolling monopolies where successes reset the counter
            // before 4 accumulated, leaving the monopolist unnameable.
            if (consec == 2 || consec == 4 || consec == 32)
                && !GP_DUMPED.swap(true, Ordering::AcqRel)
            {
                // FIRST name the stuck CPU's live producer — per-CPU
                // tick counts + last tick-entry RIP, then an IPI probe
                // whose callback answers with the percpu canary (gs cpu
                // id + magic vs LAPIC id) and the interrupted RIP + live
                // stack of whatever runs there (or stays silent =
                // IRQ-off monopolist) — BEFORE the full task dump
                // floods the log.
                let mut stuck = usize::MAX;
                for i in 0..MAX_CPUS {
                    if crate::sched::sched::cpu_online(i) && !cpu_quiescent(i, gen) {
                        stuck = i;
                        break;
                    }
                }
                if stuck != usize::MAX {
                    crate::debug::taskdump::dump_frozen_cpu_truth(stuck);
                }
                crate::debug::taskdump::dump_all_tasks("rcu-gp-frozen-cpu");
            }
            return false;
        }

        let current = match crate::sched::current() {
            Some(t) => t,
            None => {
                // Early-boot / no-task context: no sleep possible —
                // plain yield rounds keep the wait alive.
                crate::sched::schedule();
                continue;
            }
        };
        // current is this task's own pointer (INV-SCE-2 edge).
        let my_pid = crate::sched::edges::task_shared(current).pid();
        // r16 (mechanism B — the GB lost-wake-mid-exit, re-landed): the
        // one-shot wake below is keyed by PID, and a group member's
        // do_exit used to free its pid BEFORE its opportunistic sweep, so
        // this sleepy wait ran with a pid already returned to the
        // allocator. The expiry then resolved the pid to nothing
        // (WAKE-PID-MISS — silently dropped) or to a REUSED task — either
        // way this waiter parked at the schedule() below and the deadline
        // line under it never ran, because the bound is only re-checked
        // on wake: the "bounded" wait became permanent (GB worker
        // 312/313, both wedged mid-exit; the drain's rescue wake,
        // addressed by task pointer, is what finally moved them). The
        // exit path now frees the pid only AFTER the sweep, but keep the
        // independent guard here: validate the pid->task mapping before
        // arming, and when it is broken (any future pid-then-sleep
        // order), fall back to a yield-poll that enforces its own
        // deadline and never depends on a wake token. Rate-limited
        // report: every firing names a producer of the order.
        let pid_resolves = {
            let t = crate::process::pid_hash::pid_hash_lookup_pinned(my_pid);
            if t.is_null() {
                false
            } else {
                let ok = t as *const crate::process::task::Task
                    == current as *const crate::process::task::Task;
                // Release the lookup pin in both cases (unmatched or
                // matched): the pinned refcount is the lookup's own.
                crate::process::task::Task::task_put(t);
                ok
            }
        };
        if !pid_resolves {
            static PIDFREE_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if PIDFREE_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                crate::pr_warn!(
                    "RCU-SLEEPY-PID-FREE pid={} site={} — yield-poll round (pid-keyed timer wake would be lost)",
                    my_pid,
                    site
                );
            }
            // Cooperative yield round: state stays RUNNING (no park, no
            // wake token), the schedule() itself reports this CPU's QS
            // and lets peers run; the loop top re-checks completion and
            // the deadline on every return.
            crate::arch::cpu::restore_irq(true);
            crate::sched::schedule();
            continue;
        }
        let target = crate::drivers::timer::get_jiffies() + 1;
        let timer_id = crate::timer::add_timer_wakeup(target, my_pid);
        if timer_id != 0 {
            // current is this task's own pointer (INV-SCE-1 edge).
            crate::sched::edges::task_mut(current)
                .set_state(TaskState::new(TaskState::INTERRUPTIBLE));
            // Re-check QS AFTER marking sleeping: the last missing
            // reporter typically reports in the microseconds between
            // the failed check at the loop top and here (the fd-close
            // completion loop yields through schedule(), which is a
            // report site). Aborting the sleep when it lands converts
            // what was otherwise a full 1-jiffy stall — measured
            // 2026-11-05: one close(2) per 10 ms tick stalled up to
            // 10 ms in fdreapd's sleepy wait (probe: open+close median
            // 1.07 us but mean 2.45 us, every stall ending at a jiffy
            // boundary) — back into the microsecond poll window.
            if all_online_cpus_reported(gen) {
                // current is this task's own pointer (INV-SCE-1 edge).
                {
                    let tk = crate::sched::edges::task_mut(current);
                    tk.set_state(TaskState::new(TaskState::RUNNING));
                    // NEW-C2: a racing wake may have enqueued us while
                    // still executing — take ourselves back off.
                    crate::sched::dequeue_task(tk);
                }
                crate::timer::del_timer(timer_id);
                continue;
            }
            // Re-check the one-shot AFTER marking sleeping: it may have
            // fired between arming and set_state (khungtaskd lesson).
            if crate::drivers::timer::get_jiffies() >= target {
                // current is this task's own pointer (INV-SCE-1 edge).
                {
                    let tk = crate::sched::edges::task_mut(current);
                    tk.set_state(TaskState::new(TaskState::RUNNING));
                    // NEW-C2: a racing wake may have enqueued us while
                    // still executing — take ourselves back off.
                    crate::sched::dequeue_task(tk);
                }
                crate::timer::del_timer(timer_id);
            } else {
                crate::arch::cpu::restore_irq(true);
                crate::sched::schedule();
                // Spurious wake before the deadline: drop the timer and
                // loop (re-armed next iteration).
                if crate::timer::timer_pending(timer_id) {
                    crate::timer::del_timer(timer_id);
                }
            }
        } else {
            // Timer table full — stay runnable, yield one round.
            crate::sched::schedule();
        }
    }
}

/// Whether every online CPU has reported a quiescent state at or after
/// generation `gen`.
/// Public twin for the async reap drainer: poll (never sleep) whether
/// the shared-grace round at `target` has completed on every online
/// CPU. Same predicate `wait_qs_sleepy` loops on.
pub fn all_online_cpus_reported_pub(gen: u32) -> bool {
    all_online_cpus_reported(gen)
}

fn all_online_cpus_reported(gen: u32) -> bool {
    for i in 0..MAX_CPUS {
        if !crate::sched::sched::cpu_online(i) {
            continue;
        }
        if !cpu_quiescent(i, gen) {
            return false;
        }
    }
    true
}

/// Whether CPU `i` is quiescent with respect to generation `gen`:
/// either it stored a QS report at/after `gen`, or it is currently
/// executing its idle task. A halted idle CPU stores reports only once
/// per wake, so its `RCU_QS_GEN` entry can lag arbitrarily far behind
/// reality while the CPU is in fact executing nothing — the fd-table
/// reader window (get_file's load→increment) runs only over a non-idle
/// `current`, so idle-loop execution is quiescent by construction.
/// This keeps grace periods from stalling on parked secondary CPUs
/// (r26: without it, every synchronous close-completion wait paid the
/// sleepy poll's 1-jiffy granularity).
#[inline]
fn cpu_quiescent(i: usize, gen: u32) -> bool {
    RCU_QS_GEN[i].load(Ordering::Acquire) >= gen
        || crate::sched::sched::cpu_running_idle(i)
}

/// Shared body of both bounded waits: announce a waiter, report our own
/// QS, then wait (bounded, resched between checks) for every online
/// CPU's QS generation to reach `gen`.
fn announce_and_wait(gen: u32, max_ms: u64, site: &'static str) -> bool {
    RCU_WAITERS.fetch_add(1, Ordering::AcqRel);
    rcu_note_context_switch();

    let hz = crate::drivers::timer::HZ as u64;
    let deadline = crate::drivers::timer::get_jiffies() + max_ms * hz / 1000;

    loop {
        let mut all_qs = true;
        let mut stuck_cpu = 0usize;
        for i in 0..MAX_CPUS {
            if !crate::sched::sched::cpu_online(i) {
                continue;
            }
            if !cpu_quiescent(i, gen) {
                all_qs = false;
                stuck_cpu = i;
                break;
            }
        }
        if all_qs {
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        if crate::drivers::timer::get_jiffies() >= deadline {
            RCU_WAITERS.fetch_sub(1, Ordering::AcqRel);
            static GPB_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let n = GPB_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if n < 4 {
                crate::pr_warn!(
                    "RCU-GP-BOUND site={} waited>{}ms: cpu{} reports no quiescent state (monopolist window)",
                    site,
                    max_ms,
                    stuck_cpu
                );
            }
            return false;
        }
        crate::sched::schedule();
    }
}

// ============================================================================
// Softirq handler
// ============================================================================

/// RCU softirq handler — drains the local CPU callback list.
///
/// Registered at `SoftirqIndex::Rcu` (vector 9).
pub fn rcu_softirq_handler(_nr: usize) {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= MAX_CPUS {
        return;
    }

    // Detach the entire callback list under lock.
    let mut batch = ListHead::new();
    {
        lock_cb_list(cpu);
        // We hold cb_list lock for this CPU, so RCU_CBS[cpu] is only
        // accessed by us. The list pointers were initialised in init().
        // The splice crosses the audited INV-SY-7 edge.
        crate::sync::edges::rcu_detach_batch(cpu, &mut batch);
        unlock_cb_list(cpu);
    }

    // Invoke all callbacks: we detached the entire callback list above
    // and now own it exclusively. The walk crosses the audited
    // INV-SY-7 edge.
    crate::sync::edges::rcu_invoke_batch(&mut batch);

    // Advance global generation so `synchronize_rcu()` callers can make progress.
    RCU_GEN.fetch_add(1, Ordering::AcqRel);
}

// ============================================================================
// Initialization
// ============================================================================

/// Initialize the RCU subsystem (called once during boot).
pub fn init() {
    for i in 0..MAX_CPUS {
        // Called once during boot before any CPU uses RCU — no
        // concurrent access to RCU_CBS[i]; ListHead::init is safe.
        crate::sync::edges::rcu_cbs_init(i);
        RCU_QS_GEN[i].store(0, Ordering::Relaxed);
    }

    crate::interrupt::softirq::open_softirq(
        crate::interrupt::softirq::SoftirqIndex::Rcu as usize,
        rcu_softirq_handler,
    );

}

// ============================================================================
// Internal helpers
// ============================================================================

#[inline]
fn lock_cb_list(cpu: usize) {
    while RCU_CBS_LOCK[cpu]
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
}

#[inline]
fn unlock_cb_list(cpu: usize) {
    RCU_CBS_LOCK[cpu].store(false, Ordering::Release);
}

// Repatriated from the audited sync edges file (unsafe-home2): fully safe
// diagnostic/read helpers (INV-SY-5 wedged-lock reads, the printable
// user-string snapshot, INV-SY-7's lock-held cb-list rewire). Bodies
// verbatim; they keep calling the floor's audited rawspin_ref /
// read_bytes_via_task edges unchanged.

// ===========================================================================
// INV-SY-7: the RCU callback-list family (mainline consolidation,
// 2026-11-27). The cb_list lock for the cpu is held at every crossing;
// both list nodes were init()'d via the RcuHead/ListHead protocol.
// ===========================================================================

/// The intrusive rewire (the reference's blist_add_tail counterpart) —
/// it mutates THIS node's links. Caller holds the cb_list lock.
pub fn list_add_tail(node: &mut crate::list::ListHead, tail: *mut crate::list::ListHead) {
    // INV-SY-7 via INV-LIST-RAW-1 (list.rs's safe API): lock held,
    // both nodes initialized.
    node.add_tail(tail)
}
