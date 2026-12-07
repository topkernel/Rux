//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Softlockup Detector
//!
//! Detects CPUs that are stuck in a non-sleeping loop for too long.
//! Each CPU updates a per-CPU timestamp on every `scheduler_tick()`.
//! A periodic check (driven by timer interrupt) compares timestamps
//! against current time and reports any CPU that hasn't scheduled
//! for longer than the threshold.

#![forbid(unsafe_code)]
use core::sync::atomic::{AtomicU64, AtomicBool, Ordering};
use crate::config::MAX_CPUS;
use crate::debug::taint;
use crate::debug::backtrace;

/// Softlockup threshold in seconds (default: 10s) — the live value behind
/// /proc/sys/kernel/watchdog_thresh (reference default 10; clamped
/// 1..=60 by the sysctl write, the reference's proc handler bounds).
static SOFTLOCKUP_THRESHOLD_SECS: AtomicU64 = AtomicU64::new(10);

/// Master watchdog switch (default: on) — /proc/sys/kernel/watchdog.
/// Covers the softlockup detector; the hung-task detector has its own
/// kernel.hung_task_timeout_secs knob (reference split).
static WATCHDOG_ENABLED: AtomicBool = AtomicBool::new(true);

/// Panic when a soft lockup is reported (default: off) —
/// /proc/sys/kernel/softlockup_panic. The reference's report-then-policy
/// ordering: the splat (BUG: soft lockup + show_regs + call trace) is
/// emitted FIRST, and only then does the policy escalate
/// (kernel/watchdog.c: `if (softlockup_panic) panic("softlockup: hung tasks")`).
static SOFTLOCKUP_PANIC: AtomicBool = AtomicBool::new(false);

/// Live threshold (s) — sysctl read face.
pub fn threshold_secs() -> u64 {
    SOFTLOCKUP_THRESHOLD_SECS.load(Ordering::Relaxed)
}

/// Set the threshold (s). Called by the sysctl write (already clamped).
pub fn set_threshold_secs(v: u64) {
    SOFTLOCKUP_THRESHOLD_SECS.store(v, Ordering::Relaxed);
}

pub fn watchdog_enabled() -> bool {
    WATCHDOG_ENABLED.load(Ordering::Relaxed)
}

/// Is the soft-lockup report policy set to escalate to panic?
pub fn softlockup_panic() -> bool {
    SOFTLOCKUP_PANIC.load(Ordering::Relaxed)
}

/// Set the panic escalation (the sysctl write).
pub fn set_softlockup_panic(v: bool) {
    SOFTLOCKUP_PANIC.store(v, Ordering::Relaxed);
}

/// Enable/disable the softlockup detector. On re-enable, re-stamp every
/// CPU's touch timestamp — a long disabled window must not trip instant
/// reports on the first check (the reference refreshes timestamps when
/// the watchdog threads come back up).
pub fn set_watchdog_enabled(v: bool) {
    WATCHDOG_ENABLED.store(v, Ordering::Relaxed);
    if v {
        let now = now_ns();
        for i in 0..MAX_CPUS {
            TOUCH_TS[i].store(now, Ordering::Release);
            REPORTED[i].store(false, Ordering::Release);
        }
    }
}

/// Per-CPU timestamp of last scheduler tick (nanoseconds)
static TOUCH_TS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Per-CPU flag indicating softlockup detected (to avoid repeated reports)
static REPORTED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

/// Whether the softlockup detector is enabled
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Get nanosecond timestamp from the arch wall-clock counter.
fn now_ns() -> u64 {
    let time: u64 = crate::arch::cpu::read_time();
    // timebase ticks → ns: for the 10 MHz CLINT that is exactly 100 ns per
    // tick. The old `time * (FREQ / 1_000_000)` computed ×10 instead of
    // ×100 — every elapsed window read 10x too small, delaying a 10s
    // lockup report to ~100s real time (review批次8 换算修复).
    time.saturating_mul(1_000_000_000) / crate::config::TIMER_CLOCK_FREQ_HZ as u64
}

/// Initialize the softlockup detector.
///
/// Called during `debug::init()`. Sets all timestamps to current time.
pub fn init() {
    let now = now_ns();
    for i in 0..MAX_CPUS {
        TOUCH_TS[i].store(now, Ordering::Release);
        REPORTED[i].store(false, Ordering::Release);
    }
    ENABLED.store(true, Ordering::Release);
}

/// Touch the softlockup timestamp for the given CPU.
///
/// Called from `scheduler_tick()` to indicate this CPU is still scheduling.
pub fn touch(cpu: usize) {
    if cpu >= MAX_CPUS {
        return;
    }
    TOUCH_TS[cpu].store(now_ns(), Ordering::Release);
    REPORTED[cpu].store(false, Ordering::Release);
}

/// Last scheduler-tick timestamp (ns) recorded for the given CPU.
///
/// 0 when the CPU has never taken a tick (early boot) — callers must treat
/// that as "unknown", never as "stale". Used by the scheduler's orphan
/// harvester to distinguish a slot owned by a live, ticking CPU from one
/// left behind by a hart that stopped taking interrupts entirely.
pub fn last_touch_ns(cpu: usize) -> u64 {
    if cpu >= MAX_CPUS {
        return 0;
    }
    TOUCH_TS[cpu].load(Ordering::Acquire)
}

/// R57 (vCPU-liveness under MTTCG starvation): last observed timer-IRQ
/// count per CPU, and the CLINT ns timestamp at which it last CHANGED.
/// A TCG-starved vCPU still services its timer ISR occasionally (3-10
/// IRQs/s under host contention vs 100 nominal — observed on CPU3 of the
/// n1-organic run: timer_irq 32604→33074 across a 1600s window while its
/// scheduler tick read "stale" the whole time). The scheduler's
/// slot-capture steal used tick-staleness alone as its "dead picker"
/// test and stole a mid-exit task from that alive-but-slow hart
/// (double-run, epc on the task's own kernel stack, illegal-instruction
/// panic at t=1796s). A hart whose timer count still moves is alive
/// no matter how stale its touch_ts reads.
static IRQ_COUNT_SEEN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static IRQ_COUNT_SEEN_AT_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Record each CPU's current timer-IRQ count; stamp the wall-clock ns of
/// any change. Called from check(), which runs on every timer interrupt —
/// healthy CPUs keep every CPU's "changed at" fresh, so a hart whose count
/// is frozen accumulates real staleness visible to any observer.
fn note_irq_counts(now: u64) {
    for cpu in 0..MAX_CPUS {
        let cnt = crate::fs::procfs::interrupts::timer_count(cpu);
        if cnt == 0 {
            // Hart has never taken a timer IRQ (early boot / not started):
            // leave seen-at at 0 — cpu_irq_frozen_ms reports 0 ("alive")
            // for that case so nothing is ever stolen from a never-started
            // hart either.
            continue;
        }
        let prev = IRQ_COUNT_SEEN[cpu].load(Ordering::Relaxed);
        if cnt != prev {
            IRQ_COUNT_SEEN[cpu].store(cnt, Ordering::Relaxed);
            IRQ_COUNT_SEEN_AT_NS[cpu].store(now, Ordering::Release);
        }
    }
}

/// Milliseconds since the named CPU's timer-IRQ count last changed.
/// 0 means "alive or unknown" (the count is currently moving, or the hart
/// has never ticked) — the SAFE answer for any "may I steal from it"
/// test: a wrong 0 merely refuses a heal, a wrong u64::MAX destroys a
/// live task.
pub fn cpu_irq_frozen_ms(cpu: usize) -> u64 {
    if cpu >= MAX_CPUS {
        return 0;
    }
    let seen_at = IRQ_COUNT_SEEN_AT_NS[cpu].load(Ordering::Acquire);
    if seen_at == 0 {
        return 0;
    }
    let now = now_ns();
    if now <= seen_at {
        return 0;
    }
    (now - seen_at) / 1_000_000
}

/// Check all CPUs for softlockup (no register frame available — the
/// riscv64/aarch64 twin call sites keep this form).
pub fn check() {
    check_inner(None);
}

/// Check all CPUs for softlockup, carrying the TICK'S INTERRUPTED
/// FRAME (debug-alignment GAP 2, nmi-watch lane). When the detector
/// names THIS CPU, `regs` IS the stuck context's full register image
/// (the tick interrupted the spinner on the stuck CPU itself — the
/// reference's show_regs(regs) mechanism: its hrtimer callback receives
/// the interrupted pt_regs from the tick run loop and prints them).
/// When it names a PEER, the registers come from the peer's own
/// interrupt frame via the extended REMOTE-BT capture (INV-ARCH-IPI-25)
/// — both paths capture registers ON the stuck CPU by an interrupting
/// frame, never fabricated from task->thread.sp guesses.
pub fn check_intr(regs: &crate::arch::pt_regs::PtRegs) {
    check_inner(Some(regs));
}

fn check_inner(regs: Option<&crate::arch::pt_regs::PtRegs>) {
    // R57: refresh the timer-count liveness table on EVERY boot, before
    // any consumer (the scheduler's slot-capture steal) reads it. This
    // used to sit after the ENABLED gate — safe only because init() armed
    // the detector on every boot; the release-gate consolidation makes
    // the detector default-OFF (config::DEBUG_SOFTLOCKUP), and the
    // scheduler's cpu_irq_frozen_ms/last_touch_ns consumers are
    // load-bearing whether or not the detector reports. The cost when the
    // detector is off is exactly this refresh loop (the part the
    // scheduler depends on) + one Acquire load.
    let now = now_ns();
    note_irq_counts(now);

    if !ENABLED.load(Ordering::Acquire) || !watchdog_enabled() {
        return;
    }

    let threshold_ns = threshold_secs().saturating_mul(1_000_000_000);

    for cpu in 0..MAX_CPUS {
        // Skip CPUs that haven't received any timer interrupt yet.
        // During boot, secondary CPUs may not have started their timers,
        // so TOUCH_TS remains at the init() value — not a real lockup.
        let timer_cnt = crate::fs::procfs::interrupts::timer_count(cpu);
        if timer_cnt == 0 {
            continue;
        }

        // Skip CPUs that are idle with no runnable tasks on the system.
        // After init exits, all CPUs enter idle loop with no work to
        // do — timer ticks stop and timestamps go stale, but this is
        // not a lockup.
        let nr_running = crate::sched::sched::GlobalRunQueue::grq_nr_running();
        if nr_running == 0 {
            continue;
        }

        // Skip CPUs running the idle task (PID 0).  The idle task
        // intentionally never schedules — it only runs when there is
        // nothing else to do.  A stale touch_ts on an idle CPU is
        // expected behaviour, not a lockup.
        {
            // The pick slot's task is another CPU's CURRENT pick — a
            // possibly-stale handle read through the forensics edge.
            let current = crate::sched::sched::cpu_state(cpu).current;
            if current.is_null() || crate::debug::forensics_edges::t_pid(current) == 0 {
                continue;
            }
        }

        let touch_ts = TOUCH_TS[cpu].load(Ordering::Acquire);

        // Skip CPUs that haven't been initialized (touch_ts == 0)
        if touch_ts == 0 {
            continue;
        }

        let elapsed = now.saturating_sub(touch_ts);

        if elapsed > threshold_ns {
            // Only report once per occurrence
            if REPORTED[cpu].compare_exchange(
                false, true,
                Ordering::AcqRel, Ordering::Acquire
            ).is_err() {
                continue;
            }

            let elapsed_secs = elapsed / 1_000_000_000;

            // Through the printk ring (KERN_ERR), same discipline as the
            // hung-task report: the raw-uart ConsoleWriter bypassed the
            // ring, so `dmesg` never saw the splat and it was lost after
            // reboot (2026-11-28 drill b3 class). KERN_ERR enters the ring
            // at any console_loglevel and matches the reference class.
            crate::pr_err!(
                "BUG: soft lockup - CPU#{} stuck for {}s! timer_irq={}",
                cpu, elapsed_secs, timer_cnt
            );

            // Print the stuck CPU's current task
            let stuck_task = crate::sched::sched::cpu_state(cpu).current;
            if !stuck_task.is_null() {
                let pid = crate::debug::forensics_edges::t_pid(stuck_task);
                // PER-CPU MIGRATION: the count is the stuck cpu's word.
                let pc = crate::interrupt::preempt::cpu_preempt_count(cpu);
                crate::pr_err!("  CPU: {} PID: {} pc={:#x}", cpu, pid, pc);
            }

            // GAP 2 (nmi-watch): show_regs parity. Self case — this CPU's
            // own tick frame IS the stuck context (the tick interrupted the
            // spinner); print the full register set + the interrupted
            // kernel chain from it (reference show_regs shape). Peer case
            // — the extended REMOTE-BT below now captures and prints the
            // peer's own entry-frame registers.
            #[cfg(feature = "x86_64")]
            if cpu == crate::arch::cpu_id() as usize {
                if let Some(r) = regs {
                    let mut w = backtrace::ConsoleWriter::new();
                    crate::arch::x86_64::trap::oops_show_regs(&mut w, r);
                    print_chain_ring(&mut w, r.rbp);
                }
            }

            // Stack trace — ring variant (raw-uart dump_stack() is
            // panic-only).
            backtrace::dump_stack_ring();

            // oh-crash 91st: the DETECTOR's own chain (above) is not the
            // stuck CPU's. Poke the stuck CPU over the IRQ_WORK IPI and
            // capture its live interrupted stack (REMOTE-BT): its RIP +
            // frame chain is what that CPU has been spinning in for the
            // whole 10s+ window. A timeout is itself evidence (that CPU
            // stopped servicing interrupts entirely). x86_64 only.
            #[cfg(feature = "x86_64")]
            {
                crate::debug::nmi_backtrace::trigger_single_cpu_backtrace(cpu);
            }

            // Taint kernel
            taint::add_taint(taint::TaintFlags::SOFTLOCKUP);

            // kernel.softlockup_panic=1: escalate AFTER the report (the
            // reference's report-then-policy ordering — watchdog_timer_fn
            // splats the report first, then panics with the same message
            // class). The message carries the same prefix the reference
            // panics with.
            if softlockup_panic() {
                panic!("softlockup: hung tasks - CPU#{} stuck for {}s", cpu, elapsed_secs);
            }
        }
    }
}

/// GAP 2 helper: print the interrupted context's kernel frame-pointer
/// chain through the printk-ring writer. THE validated walk
/// (walk_frames_validated — fp readable/aligned/ascending, ra kernel
/// text + ksyms-resolved, first unresolved frame prints "?" and the
/// walk stops): one implementation for every splat path, no per-path
/// divergent walkers. Symbolization uses ksyms::format_symbol —
/// allocation is legal here (this runs on the healthy observer's tick,
/// the same context the oops report prints in).
#[cfg(feature = "x86_64")]
fn print_chain_ring(w: &mut backtrace::ConsoleWriter, start_rbp: u64) {
    use core::fmt::Write;
    let _ = w.write_str("Call trace (interrupted context):\n");
    let mut frames = [const {
        backtrace::ChainFrame {
            ra: 0,
            fp: 0,
            resolved: false,
        }
    }; 24];
    let n = backtrace::walk_frames_validated(start_rbp, &mut frames);
    for (i, f) in frames.iter().take(n).enumerate() {
        let _ = writeln!(
            w,
            "  #{:02} {:#x} {}",
            i,
            f.ra,
            crate::debug::ksyms::format_symbol(f.ra)
        );
    }
    if n == 0 {
        let _ = w.write_str("  (no frames - interrupted in user mode or wild rbp)\n");
    }
}
