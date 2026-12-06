#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Softirq framework
//!
//! Defers interrupt bottom-half processing out of hardirq context.
//! Softirq vectors are registered once at init, then raised from hardirq
//! handlers. Processing happens in `__do_softirq()` at `irq_exit()` time
//! or in the ksoftirqd kernel thread on overflow.

use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use crate::config::MAX_CPUS;

// ============================================================================
// Softirq vector numbers
// ============================================================================

/// Softirq type indices
#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SoftirqIndex {
    Hi         = 0,
    Timer      = 1,
    NetTx      = 2,
    NetRx      = 3,
    Block      = 4,
    IrqPoll    = 5,
    Tasklet    = 6,
    Sched      = 7,
    Hrtimer    = 8,
    Rcu        = 9,
}

/// Total number of softirq vectors
pub const NR_SOFTIRQS: usize = 10;

/// Per-CPU, per-vector softirq raise counters (Linux /proc/softirqs).
pub static SOFTIRQ_RAISED: [[AtomicU64; NR_SOFTIRQS]; crate::config::MAX_CPUS] =
    [const { [const { AtomicU64::new(0) }; NR_SOFTIRQS] }; crate::config::MAX_CPUS];

/// Read one per-CPU softirq counter (Linux /proc/softirqs).
pub fn raised_count(cpu: usize, vec: usize) -> u64 {
    if cpu < crate::config::MAX_CPUS && vec < NR_SOFTIRQS {
        SOFTIRQ_RAISED[cpu][vec].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Maximum softirq processing loops before waking ksoftirqd
const MAX_SOFTIRQ_RESTART: usize = 10;

/// Maximum wall time spent processing softirqs at one irq_exit before
/// deferring the rest to ksoftirqd — Linux MAX_SOFTIRQ_TIME parity
/// (kernel/softirq.c: "Do NOT run for too long or the watchdog fires").
/// WT4 evidence: an unbounded irq-exit softirq budget let a timer/IO
/// storm pin both CPUs in IRQ context (93% si_busy) with scheduling
/// starved to zero picks. 2 ms of the nominal 10 MHz timebase.
const MAX_SOFTIRQ_TIME_TICKS: u64 =
    2 * crate::config::TIMER_CLOCK_FREQ_HZ / 1000;

// ============================================================================
// Softirq action handler type
// ============================================================================

/// Softirq action handler function.
/// Receives the softirq vector number as argument.
pub type SoftirqHandler = fn(usize);

// ============================================================================
// Global softirq vector table
// ============================================================================

/// Global softirq vector table.
/// Write-once at init time (via `open_softirq`), read lock-free during dispatch.
static SOFTIRQ_VEC: [crate::safety::slot::OnceSlot<SoftirqHandler>; NR_SOFTIRQS] =
    [const { crate::safety::slot::OnceSlot::new() }; NR_SOFTIRQS];

// ============================================================================
// Per-CPU pending bitmask
// ============================================================================

/// Per-CPU softirq pending bitmask. Bit N is set when softirq N is pending.
///
/// Form-2 word (INV-PCPU-4): the whole machine touches this word — every
/// device IRQ and the tick raise it, every irq-exit snapshots it — so it
/// lives in the per-CPU area (`PerCpu.softirq_pending`, PC_SOFTIRQ_PENDING)
/// and every this-CPU access is ONE `%gs:` instruction. The previous form
/// read the CPU number and indexed the array with it in a second
/// instruction; from preemptible task context (raise_softirq in a driver
/// thread, ksoftirqd's drain loop) an interrupt between the two could move
/// the task to another CPU and the raise would land on the OLD CPU's word —
/// a pending bit no irq-exit on the raising CPU would ever see until that
/// CPU raised something itself.
static SOFTIRQ_PENDING: crate::percpu::CpuWord<{crate::percpu::WORD_SOFTIRQ_PENDING}> =
    crate::percpu::CpuWord::new();

// ==================== Wakewatch forensics (softirq-storm hunt) ====
//
// wt1/wt2 (vsync-starvation boots): after ~60 s the machine collapses —
// picks go to zero while both vCPUs stay 100% busy with IF=0, sampled
// RIPs inside softirq-context code (buddy free, spinlock). __do_softirq
// has a RESTART budget but NO TIME budget (Linux caps irq-exit softirq
// work at 2 ms and defers the rest to ksoftirqd), so a packet/I-O storm
// can pin the CPUs in IRQ context forever — no schedule() ever runs
// again. These counters name the storm vector:
pub static WW_VEC_RUN: [AtomicU32; NR_SOFTIRQS] = [
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0),
    AtomicU32::new(0),
];
/// Times __do_softirq spent in handler dispatch (ticks; 1 pass each).
pub static WW_SOFTIRQ_TICKS: AtomicU64 = AtomicU64::new(0);
/// __do_softirq invocations (all contexts).
pub static WW_SOFTIRQ_RUNS: AtomicU64 = AtomicU64::new(0);

/// Per-CPU flag: is __do_softirq currently executing on this CPU?
/// Prevents recursive softirq invocation.
static SOFTIRQ_IN_PROGRESS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

// ==================== Softirq window progress (phantom-bits) ====
//
// The monopolist face of the OH wedge (incumbents at preempt=0x100 /
// 0x101 / 0x102, CFS-undefeatable for tens of seconds) is a task stuck
// INSIDE an __do_softirq window. While the window runs, its booking is
// live and legal — the tick-side orphan scan and PREEMPT-HEAL can only
// observe it if a tick lands, and a wedged window (handler spinning on
// a same-CPU-held lock, often with IF=0) is untickable. These two
// per-CPU records let ANY CPU read what a monopolized CPU's softirq
// window is doing: which vector is dispatching, the restart count, the
// pending snapshot and the window age. Packed WIN: 1<<63 open |
/// handler bit << 48 | restart_count << 40 | pending (low 16).
pub static SOFTIRQ_WIN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// read_time() ticks when the open window began (0 = closed).
pub static SOFTIRQ_WIN_T0: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// r-strand instrument (lat_fs conviction round, 2026-11-19): stuck
/// softirq-window probe for the tick-side watchdog. While a window is
/// stuck (one handler never returned), this cpu's irq-exit cannot
/// dispatch anything — the per-cpu timer vector starves, the wheel
/// stops being processed, and every timed wait on this cpu strands.
/// The softirq-side watchdog cannot report the stuck window (it runs
/// BEHIND the same IN_PROGRESS guard), so the tick hardirq probes it
/// from outside. Returns Some((vector_bit, age_ticks)) when cpu's
/// window has been open longer than 1 s, else None.
pub fn stuck_window(cpu: usize) -> Option<(u64, u64)> {
    if cpu >= MAX_CPUS {
        return None;
    }
    // SAFETY: per-CPU arrays; bounded index above.
    let inprog =  SOFTIRQ_IN_PROGRESS[cpu].load(Ordering::Acquire) ;
    if inprog == 0 {
        return None;
    }
    let win = SOFTIRQ_WIN[cpu].load(Ordering::Acquire);
    if win & (1u64 << 63) == 0 {
        return None;
    }
    let t0 = SOFTIRQ_WIN_T0[cpu].load(Ordering::Acquire);
    if t0 == 0 {
        return None;
    }
    let age = crate::drivers::timer::read_time().saturating_sub(t0);
    if age <= crate::config::TIMER_CLOCK_FREQ_HZ {
        return None;
    }
    let vec = (win >> 48) & 0xFF;
    Some((vec, age))
}

#[inline]
fn win_note(cpu: usize, open: bool, bit: usize, restart: usize, pending: u32) {
    let v = if open {
        (1u64 << 63)
            | ((bit as u64 & 0xFF) << 48)
            | ((restart as u64 & 0xFF) << 40)
            | (pending as u64 & 0xFFFF)
    } else {
        0
    };
    // SAFETY: per-CPU arrays written only by current CPU; bounded index.
    
        SOFTIRQ_WIN[cpu].store(v, Ordering::Release);
    
}

// ==================== Carrier evidence (CARRIER-HEAL, 123rd) — DELETED ====================
// The per-CPU carrier-evidence slots ({task, jiffies} stamped at
// __do_softirq's own boundaries) and their readers served ONE consumer: the
// tick-side PREEMPT-HEAL adjudication (its carrier-side refusal half). The
// per-CPU migration deleted the adjudicator and the slots had zero readers
// left (heal-residue sweep, dbg-fill 2026-12-01) — the family is gone,
// including the per-boundary store pairs. The window bookkeeping itself
// (SOFTIRQ_OFFSET booking, SOFTIRQ_IN_PROGRESS, the phantom-bits win_note
// census) is untouched: it has live readers.
// ====================

// ============================================================================
// Registration
// ============================================================================

/// Register a softirq handler for vector `nr`.
///
/// Must be called during initialization, before interrupts are enabled.
/// Once registered, handlers cannot be changed.
pub fn open_softirq(nr: usize, handler: SoftirqHandler) {
    assert!(nr < NR_SOFTIRQS, "softirq: invalid vector number {}", nr);
    // SAFETY: per-CPU arrays accessed only by current CPU; cpu_id is correct
    
        SOFTIRQ_VEC[nr].publish(handler);
    
}

// ============================================================================
// Raising softirqs
// ============================================================================

/// Mark a softirq as pending on the current CPU.
///
/// Caller must have IRQs disabled. Does NOT wake ksoftirqd.
#[inline]
pub fn raise_softirq_irqoff(nr: usize) {
    debug_assert!(nr < NR_SOFTIRQS);
    // INV-PCPU-1 (form 2): one `lock or` against this CPU's word — the
    // CPU number is never materialized for the raise, so no interrupt
    // window can redirect the bit to another CPU's mask.
    SOFTIRQ_PENDING.or(1u32 << nr);
    // /proc/softirqs: count the raise on the CPU that raised it. STAT
    // verdict: a stale-CPU sample only misattributes the counter; the
    // site stays on the gate allowlist for that reason.
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < crate::config::MAX_CPUS && nr < NR_SOFTIRQS {
        SOFTIRQ_RAISED[cpu][nr].fetch_add(1, Ordering::Relaxed);
    }
}

/// Raise a softirq and wake ksoftirqd if not in hardirq context.
///
/// Safe to call from any context.
pub fn raise_softirq(nr: usize) {
    raise_softirq_irqoff(nr);

    // If we are NOT in hardirq context and NOT already processing softirqs,
    // wake ksoftirqd so it gets serviced promptly.
    // (When called from hardirq, invoke_softirq() in irq_exit handles it.)
    if !crate::interrupt::preempt::in_irq() {
        wakeup_ksoftirqd();
    }
}

// ============================================================================
// Softirq processing
// ============================================================================

/// Process pending softirqs.
///
/// Called from:
///   1. `invoke_softirq()` at `irq_exit()` time
///   2. `ksoftirqd` kernel thread
///
/// Returns `true` if there are still pending softirqs after exhausting
/// the restart budget (caller should wake ksoftirqd).
pub fn __do_softirq() -> bool {
    // Enter softirq context in preempt_count FIRST — booked on the ENTRY
    // task (119th HARDIRQ discipline, extended to the SOFTIRQ face):
    // the window can span a context switch (a handler wakes a waiter
    // and the coroutine resume lands the exit epilogue in another
    // task's frame), and the old unconditional sub-on-current stranded
    // +SOFTIRQ_OFFSET on the entry task forever (the Session-6
    // count-migration leak: a lat_fs worker observed carrying
    // preempt=0x...2 for 377 ticks, unpreemptible, un-sleepable — the
    // lock-convoy strand root). The exit releases on the BOOKED task.
    //
    // The booking also fixes the entry CPU reads (INV-PCPU-1): from
    // ksoftirqd the old form read the CPU number and indexed
    // SOFTIRQ_IN_PROGRESS / SOFTIRQ_WIN with it in later instructions,
    // preemptible in between — a tick in that window moved the task and
    // the recursion guard, the window record and the t0 stamp hit the
    // OLD CPU's rows (or, worse, let two CPUs run overlapping windows).
    // With the count nonzero the task cannot leave this CPU, so every
    // read below names one CPU for the whole window. The recursion
    // check now runs AFTER the booking: a nested entry books, sees
    // IN_PROGRESS set, and unbooks on the way out — same refusal,
    // race-free.
    let sirq_entry_task = crate::arch::cpu::get_thread_id() as usize;
    crate::interrupt::preempt_count_add(
        crate::interrupt::preempt::SOFTIRQ_OFFSET
    );

    let cpu = crate::arch::cpu_id() as usize;

    // Prevent recursion
    if  SOFTIRQ_IN_PROGRESS[cpu].load(Ordering::Acquire)  != 0 {
        crate::interrupt::preempt_count_sub(
            crate::interrupt::preempt::SOFTIRQ_OFFSET
        );
        return false;
    }
    // SAFETY: per-CPU arrays accessed only by current CPU; the preempt
    // count is nonzero (booked above), so cpu_id cannot go stale.
    SOFTIRQ_IN_PROGRESS[cpu].store(1, Ordering::Release);
    // phantom-bits: window-open progress record (cross-CPU readable).
    win_note(cpu, true, 0, 0, 0);
    SOFTIRQ_WIN_T0[cpu].store(crate::drivers::timer::read_time(), Ordering::Release);

    // Session-6 discriminator (fleet s2): bracket the SOFTIRQ PROCESSING
    // window itself. The timer/soft/ext TRAP brackets are silent on v7
    // while the count-migration leak rate is unchanged — this window
    // books SOFTIRQ_OFFSET on the entry task around handler dispatch,
    // and a context switch between the add and the sub migrates the
    // offset to the switched-in task (the exit sub underflows there, the
    // entry task strands +SOFTIRQ_OFFSET). Same entry_tp/exit_tp shape
    // as IRQ-BRACKET-LEAK; first_pending names the vector class that ran.
    let tp_entry = crate::arch::cpu::get_thread_id() as usize;
    // syscost probe: splits the open IF=0 segment only on the inline
    // irq-exit path (no-op when off).
    crate::debug::syscost::zone_softirq_enter();

    let mut restart_count = 0;
    let budget_t0 = crate::drivers::timer::read_time();
    // First non-zero pending snapshot of this window (bracket print only).
    let mut first_pending: u32 = 0;

    'outer: loop {
        // Atomically snapshot and clear pending bits (form 2: one
        // `xchg` against this CPU's word — INV-PCPU-1).
        let pending = SOFTIRQ_PENDING.xchg(0);

        if pending == 0 {
            break;
        }
        if first_pending == 0 {
            first_pending = pending;
        }

        WW_SOFTIRQ_RUNS.fetch_add(1, Ordering::Relaxed);
        let t0 = crate::drivers::timer::read_time();

        // Process each set bit from LSB (highest priority) to MSB
        //
        // Linux checks the 2 ms budget BEFORE every vector
        // (kernel/softirq.c: "Stop at the budget time — the softirq
        // might run for long") and clears only the bit it is about to
        // run, so the vectors it did not reach stay pending for the next
        // entry. Rux used to clear the whole snapshot up front and
        // check the budget only after the batch: a batch of slow
        // handlers could therefore overrun the budget by the time of
        // every vector left in the batch, and the interrupted context
        // (the idle loop or a user task) lost exactly that much CPU —
        // the outcome the budget exists to prevent (the WT4 collapse
        // shape). Linux's placement bounds the overrun to a single
        // handler.
        let mut remaining = pending;
        while remaining != 0 {
            if crate::drivers::timer::read_time().saturating_sub(budget_t0)
                >= MAX_SOFTIRQ_TIME_TICKS
            {
                // Leave the vectors we did not reach pending (Linux
                // leaves them in local_softirq_pending); the caller
                // then wakes ksoftirqd to run them.
                SOFTIRQ_PENDING.or(remaining);
                break 'outer;
            }
            let bit = remaining.trailing_zeros() as usize;
            remaining &= !(1u32 << bit);

            // Dispatch to registered handler
            let handler = SOFTIRQ_VEC[bit].get();
            if let Some(h) = handler {
                WW_VEC_RUN[bit].fetch_add(1, Ordering::Relaxed);
                // phantom-bits: progress record — cross-CPU readers (the
                // wake-strand census) name the vector a monopolized CPU
                // is dispatching when the window wedges.
                win_note(cpu, true, bit, restart_count, pending);
                h(bit);
                // kernel/softirq.c __do_softirq(): a finished handler
                // ended every read-side section it held, which is a
                // quiescent point of this cpu (rcu_softirq_qs()).
                crate::sync::rcu::rcu_softirq_qs();
            }
        }

        WW_SOFTIRQ_TICKS.fetch_add(
            crate::drivers::timer::read_time().saturating_sub(t0),
            Ordering::Relaxed,
        );

        restart_count += 1;
        // Linux irq_exit() discipline: stop after the restart budget OR
        // the 2 ms time budget — leave the rest pending for ksoftirqd so
        // the interrupted context (idle loop / user task) always regains
        // the CPU and scheduling continues. Without the time budget a
        // self-re-raising vector (timer+net/blk storm) keeps this loop
        // inside the IRQ context forever (the WT4 collapse shape).
        if restart_count >= MAX_SOFTIRQ_RESTART
            || crate::drivers::timer::read_time().saturating_sub(budget_t0)
                >= MAX_SOFTIRQ_TIME_TICKS
        {
            break 'outer;
        }
    }

    // Close the window bookkeeping while the count is STILL booked (the
    // task cannot leave this CPU): the IN_PROGRESS clear and the
    // pending re-check index this CPU's rows, and after the booking is
    // released a tick could move the task — the old form cleared
    // another CPU's guard and answered the caller about another CPU's
    // pending bits when the exit epilogue landed after a switch.
    SOFTIRQ_IN_PROGRESS[cpu].store(0, Ordering::Release);
    // phantom-bits: window closed.
    win_note(cpu, false, 0, 0, 0);
    // SAFETY: per-CPU arrays accessed only by current CPU; the preempt
    // count is nonzero (booked), so cpu_id cannot go stale.
    SOFTIRQ_WIN_T0[cpu].store(0, Ordering::Release);

    // Whether there are still pending softirqs on THIS CPU (form 2:
    // one `%gs:` load), sampled before the booking below is released.
    let still_pending = SOFTIRQ_PENDING.load() != 0;

    // Leave softirq context — PER-CPU MIGRATION: the booking discipline
    // retired; the -SOFTIRQ_OFFSET lands on THIS cpu's word, the same
    // word the entry booked (a switch inside the window can no longer
    // strand the bit anywhere).
    {
        let sirq_exit_task = crate::arch::cpu::get_thread_id() as usize;
        if sirq_exit_task != sirq_entry_task {
            // Probe (was the remote-release trigger): the window spanned
            // a switch. Migration-verification line — must be silent on
            // healthy boots; the count itself no longer splits.
            static SEXIT_N: core::sync::atomic::AtomicU32 =
                core::sync::atomic::AtomicU32::new(0);
            if SEXIT_N.fetch_add(1, Ordering::Relaxed) < 12 {
                crate::pr_warn!(
                    "SOFTIRQ-EXIT-SPANNED probe entry_task={:#x}",
                    sirq_entry_task
                );
            }
        }
        crate::interrupt::preempt_count_sub(
            crate::interrupt::preempt::SOFTIRQ_OFFSET
        );
    }

    // Session-6 discriminator exit side (see entry comment): print when
    // the task switched inside the processing window. Direct console —
    // this can print from deep inside the irq-exit/ksoftirqd paths.
    let tp_exit = crate::arch::cpu::get_thread_id() as usize;
    if tp_entry != tp_exit {
        // Forensics edge (SOFTIRQ-BRACKET-LEAK): raw reads of tasks that
        // may already be gone — the audited unsafe.rs carries the read
        // (INV-IRQ-BRACKET-LEAK-1).
        let (pid_a, pa, pid_b, pb) = super::edges::bracket_task_fields(tp_entry, tp_exit);
        use core::fmt::Write;
        let mut w = crate::debug::backtrace::ConsoleWriter::new();
        let _ = write!(w,
            "SOFTIRQ-BRACKET-LEAK cpu={} entry_tp={:#x} (pid={} preempt={:#x}) exit_tp={:#x} (pid={} preempt={:#x}) first_pending={:#x}\n",
            cpu, tp_entry,
            pid_a, pa,
            tp_exit, pid_b, pb,
            first_pending);
    }
    crate::debug::syscost::zone_softirq_exit(); // syscost probe

    // Return whether there are still pending softirqs
    still_pending
}

/// Called from `irq_exit()` to process pending softirqs.
///
/// Mirrors the reference's invoke_softirq() context split for x86_64
/// (kernel/softirq.c + arch/x86 Kconfig selections):
/// - HAVE_IRQ_EXIT_ON_IRQ_STACK arm: when the window already runs on the
///   hardirq stack (in_irq() from a nested booking, or the P1 cond wrapper
///   switched this CPU onto it — hardirq_stack_in_use()), run __do_softirq
///   inline; the stack is near-empty at that stage.  Reaching do_softirq_own_stack
///   from ON the stack would overwrite the outer switch's parked
///   interrupted-RSP slot (its last qword) — the inline arm exists to keep
///   that impossible.
/// - HAVE_SOFTIRQ_ON_OWN_STACK arm: otherwise (task context: ksoftirqd-side,
///   bh-enable paths, or an irq-exit whose entry ran in place on the empty
///   task stack) switch to the per-CPU hardirq stack via do_softirq_own_stack().
#[inline]
pub fn invoke_softirq() {
    // Form 2 (INV-PCPU-1): one `%gs:` load — irq-exit runs in hardirq
    // context, but the word access costs one instruction either way.
    let pending = SOFTIRQ_PENDING.load();

    if pending == 0 {
        return;
    }

    // Run inline on the interrupted stack, like the reference's
    // CONFIG_HAVE_IRQ_EXIT_ON_IRQ_STACK=n configuration (the state main
    // ships since f8c4b5e66).  The own-stack switch is RESTORED and kept
    // mechanically verified (kernel/src/tests/p2_own_stack_switch.rs,
    // do_softirq_own_stack + hardirq_stack_in_use are live), but it is NOT
    // wired back into this dispatch site: with the window on the hardirq
    // stack, KVM OH boots reset-loop (29-33 reset cycles, deaths mid-print,
    // hres-gate flapping x183/boot, zero on every control) — see the
    // race notes in do_softirq_own_stack for the captured evidence (the
    // GS-bracket desync is fixed; a second, timer/hres-correlated face
    // remains open).
    let overflow = __do_softirq();

    if overflow {
        wakeup_ksoftirqd();
    }
}

/// Raw per-CPU pending mask (VW forensic instrumentation).
pub fn softirq_pending_raw(cpu: usize) -> u32 {
    // Remote read of the form-2 word (the reference's per_cpu()).
    SOFTIRQ_PENDING.load_of(cpu)
}


/// Run `__do_softirq()` on the per-CPU hardirq stack (x86_64) or on the
/// current stack (other arches — arch/mod.rs hook).
///
/// do_softirq_own_stack (irq_stack.h CONFIG_SOFTIRQ_ON_OWN_STACK port):
/// the reference marks hardirq_stack_inuse, call_on_irqstack(__do_softirq),
/// unmarks.  The 2026 removal note below described the OLD hand-rolled
/// switch that was deleted over a ra-clobber bug; the rebuild routes
/// through the audited call_on_stack primitive in the x86_64 arch floor
/// (full caller-saved clobber list, INV-ARCH-TRAP-79), so the switch is
/// back exactly as the reference defines it.
fn do_softirq_own_stack() -> bool {
    crate::arch::do_softirq_own_stack()
}

// ============================================================================
// Query functions
// ============================================================================

/// Check if any softirqs are pending on the current CPU.
/// Used by ksoftirqd to decide whether to sleep.
#[inline]
pub fn has_pending_softirqs() -> bool {
    // Form 2 (INV-PCPU-1): one `%gs:` load. ksoftirqd calls this from
    // preemptible task context — the old two-step form could read
    // another CPU's mask after a tick moved the task, and the drain
    // loop would exit with THIS CPU's softirqs still pending (the
    // sleep-with-pending-bits shape).
    SOFTIRQ_PENDING.load() != 0
}

// ============================================================================
// ksoftirqd interface (implemented in ksoftirqd.rs)
// ============================================================================

/// Wake the per-CPU ksoftirqd kernel thread.
/// Forwarded to ksoftirqd module to avoid circular dependency.
fn wakeup_ksoftirqd() {
    crate::interrupt::ksoftirqd::wakeup_ksoftirqd();
}

// ============================================================================
// Initialization
// ============================================================================

/// Initialize the softirq subsystem.
/// Called once during boot, before interrupts are enabled.
pub fn init() {
    // SOFTIRQ_PENDING and SOFTIRQ_IN_PROGRESS are already zero-initialized.

    // Register softirq handlers for each vector.
    // Tasklet vectors (Hi, Tasklet) are registered by tasklet::init().
    // Note: tasklet::init() runs after softirq::init() in interrupt::init(),
    // so it will overwrite the None entries for Hi and Tasklet — that's fine.

    open_softirq(
        SoftirqIndex::Timer as usize,
        crate::net::tcp_timer::timer_softirq_handler,
    );
    open_softirq(
        SoftirqIndex::NetRx as usize,
        crate::drivers::net::virtio_net::net_rx_softirq_handler,
    );
    open_softirq(
        SoftirqIndex::Block as usize,
        crate::drivers::virtio::block_bh_handler,
    );
    open_softirq(
        SoftirqIndex::Hrtimer as usize,
        crate::timer::timer_softirq_handler,
    );

}
