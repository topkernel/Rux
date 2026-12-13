//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! NMI hard-lockup detector (x86_64) — debug-alignment campaign GAP ①.
//!
//! Reference shape: kernel/watchdog.c + kernel/events/watchdog.c +
//! kernel/watchdog_hld.c. The reference arms a per-CPU perf counter at
//! watchdog_thresh/2; the counter overflow raises a PMI that the LVT
//! PERFCNT entry delivers as NMI — an interrupt class IF cannot mask.
//! The NMI handler (watchdog_overflow_callback) compares the CPU's
//! serviced-interrupt progress across consecutive samples; two samples
//! with no progress mean the CPU has run `watchdog_thresh` seconds
//! without servicing its timer interrupts, and the handler prints
//! `BUG: hard lockup - CPU#N` WITH THE INTERRUPTED CONTEXT'S FULL
//! REGISTER SET + stack, straight from NMI context.
//!
//! That last property is what this tree lacked: the OH boot wedge was a
//! CPU spinning with IRQs off, where every same-CPU observer (tick,
//! softlockup check) is blind and the REMOTE-BT IRQ_WORK IPI can never
//! be serviced (its polls all ended TIMEOUT with no evidence). A
//! non-maskable interrupt is the only in-guest observer that still
//! interrupts such a CPU.
//!
//! ## NMI source (the one forced internal divergence)
//!
//! The reference's NMI source is the PMU counter; this tree has no PMU
//! wiring (crate::perf is software-tick based, and guest PMU emulation
//! depends on hypervisor flags we do not control). The simplest NMI
//! source a LAPIC offers is the ICR delivery-mode-NMI IPI
//! (`send_nmi`): a cross-CPU NMI that KVM delivers to the target's IDT
//! vector 2. So the watchdog is CROSS-CPU: every CPU runs a pinned
//! `nmiwd/N` sender thread (reference `watchdog/N` shape) that wakes
//! every watchdog_thresh/2 seconds and sends one NMI IPI to every
//! other started CPU. Each CPU's NMI handler (vector 2, `stub_nmi`)
//! snapshots its own serviced-tick count; two consecutive NMIs with a
//! frozen count (and a non-idle current task) equal the reference's
//! is_hardlockup predicate, and the handler prints the splat from NMI
//! context with the interrupted context's full registers.
//!
//! Coverage consequence (documented in
//! docs/architecture/design-divergences.md, D-NMIWATCH-1): every CPU
//! hosts a sleeping sender, so every healthy CPU services an hres
//! deadline every thresh/2 and keeps NMIs flowing to all its peers.
//! A CPU that wedges with IF=0 stops sending NMIs to others but keeps
//! RECEIVING them — exactly the reference's detection window. What we
//! lose against the reference is the single-CPU / machine-wide-wedge
//! case: with no local PMU, a machine whose every CPU wedges
//! simultaneously has no NMI source left. The reference would still
//! print from the local PMI; we print nothing. Honest gap, stated.
//!
//! ## Report parity
//!
//! The splat is the reference's show_regs-from-NMI parity: BUG line,
//! PID/comm of the interrupted task, the FULL register set (RIP/RSP/
//! EFLAGS + 15 GPRs, same layout as oops_show_regs), and the
//! interrupted kernel frame-pointer chain — all through the lockless
//! raw-console writer (dlspin's put_* family), because NMI context
//! cannot take the printk lock. The report is rate-limited to one per
//! lockup episode (latch cleared when the CPU's ticks resume), the
//! reference's once-per-period behavior tightened to once-per-episode
//! (the soft lockup detector's latch discipline).
//!
//! ## Wiring
//!
//! - `/proc/sys/kernel/nmi_watchdog` (reference name): 0/1, coupled
//!   with the master /proc/sys/kernel/watchdog and watchdog_thresh
//!   (the detection window and the NMI cadence both read the live
//!   threshold, as the reference couples them). This sysctl is the
//!   ONLY disable channel — the old `nmi_watchdog=0` boot-param read
//!   was removed with the boot-flag arming migration (user directive
//!   2026-12-01: debug arming lives in config; runtime tuning stays
//!   with the sysctl).
//! - Config keys (Kernel.toml [features], kernel/configs/ fragments):
//!   `enable_debug_nmi_smoke` arms the NMI-delivery self-test (one
//!   self-IPI NMI at late init; the sender prints DELIVERED/NOT-
//!   DELIVERED verdict; the debug profile arms it), `enable_debug_nmi_diag`
//!   prints each CPU's NMI receive log, `enable_debug_drill_hardlockup`
//!   arms the synthetic IF=0 wedge (the dlspin holder shape) — only in
//!   explicit `make build DRILL=hardlockup` builds.
//! - Default state follows the reference default: ON (the overhead is
//!   one NMI per CPU per watchdog_thresh/2 ≈ 0.2/s at the default
//!   threshold — measured 4-vCPU cost in the perf-gate round; see the
//!   merge-gate report). DEBUG=1 and release builds arm identically;
//!   the sysctl disables.
//!
//! riscv64/aarch64: no architectural NMI — the module is not compiled
//! there and the softlockup/hung-task detectors remain the watchdogs
//! (docs/architecture/design-divergences.md, D-ARCHNMI-1; no silent
//! fake).

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::config::MAX_CPUS;

// ============================================================================
// Enable state
// ============================================================================

/// Master NMI-watchdog switch — /proc/sys/kernel/nmi_watchdog. Default
/// ON (the reference default on x86_64 where an NMI source exists).
static NMI_WATCHDOG: AtomicBool = AtomicBool::new(true);

pub fn enabled() -> bool {
    NMI_WATCHDOG.load(Ordering::Acquire) && crate::debug::softlockup::watchdog_enabled()
}

/// Sysctl write face. On re-enable, clear every CPU's streak/reported
/// latch and reset the send timestamps — a long disabled window must
/// not trip instant splats on the first samples (the soft lockup
/// detector's re-enable discipline).
pub fn set_enabled(v: bool) {
    NMI_WATCHDOG.store(v, Ordering::Release);
    if v {
        for i in 0..MAX_CPUS {
            STREAK[i].store(0, Ordering::Release);
            REPORTED[i].store(false, Ordering::Release);
            SEND_TS[i].store(0, Ordering::Release);
        }
    }
}

/// Nanoseconds since boot from the arch's nominal clock (the same
/// `timer::ticks_to_ns` conversion as softlockup::now_ns).
fn now_ns() -> u64 {
    crate::timer::ticks_to_ns(crate::arch::cpu::read_time())
}

/// NMI send cadence + detection window: watchdog_thresh/2 (the
/// reference's period). Two samples with no tick progress span ~thresh.
fn period_ns() -> u64 {
    (crate::debug::softlockup::threshold_secs() / 2).max(1).saturating_mul(1_000_000_000)
}

// ============================================================================
// Per-CPU detector state (all lock-free atomics: the NMI handler may
// nest on any context and takes no locks)
// ============================================================================

/// Total NMIs this CPU received (the delivery-health counter; the
/// smoke test reads it for the verdict).
static NMI_RECV: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Serviced-tick count (procfs TIMER_COUNT) snapshot taken at the
/// previous NMI. is_hardlockup compares consecutive samples.
static PREV_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// When the previous sample was taken (the NMI the PREV_TICKS value
/// came from). A frozen count says something only between two samples
/// that are a period apart; see nmi_entry.
static PREV_TS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Consecutive samples with a frozen tick count, each pair of them a
/// period apart.
static STREAK: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// When the tick count last ADVANCED (the streak base — elapsed is
/// measured from here, matching the reference's touch_ts semantics).
static PROGRESS_TS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// One splat per lockup episode (cleared when ticks resume).
static REPORTED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// ns timestamp of the last NMI we SENT to that target (sender-side
/// rate gate; CAS'd so the N senders never stampede one target).
static SEND_TS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// NMIs received while the detector was disabled (stray-NMI counter;
/// the sender thread reports them once — NMI context cannot printk).
static STRAY: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// Boot params / smoke / drill state
// ============================================================================

static SOFTDRILL_ARMED: AtomicBool = AtomicBool::new(false);
static DIAG: AtomicBool = AtomicBool::new(false);
static SMOKE_ARMED: AtomicBool = AtomicBool::new(false);
/// 0 = pending, 1 = delivered, 2 = not delivered (timeout).
static SMOKE_VERDICT: AtomicU64 = AtomicU64::new(0);
static DRILL_ARMED: AtomicBool = AtomicBool::new(false);

/// Seed the arm bits from the CONFIGURATION (debug::init slot). The
/// boot-param arming channel is gone (user directive 2026-12-01: debug
/// arming lives in the config domain, never in boot flags):
/// - the detector switch itself stays runtime-tunable through
///   /proc/sys/kernel/nmi_watchdog (the reference's interface for it),
/// - `enable_debug_nmi_smoke` / `enable_debug_nmi_diag` arm the
///   delivery self-checks (kernel/configs/debug.toml arms both in the
///   debug profile),
/// - `enable_debug_drill_hardlockup` / `enable_debug_drill_softlockup`
///   arm the synthetic wedges — drill keys arm only in explicit
///   `make build DRILL=<name>` builds (kernel/configs/drill-*.toml),
///   never in the debug profile.
pub fn init() {
    SMOKE_ARMED.store(crate::config::DEBUG_NMI_SMOKE, Ordering::Release);
    DRILL_ARMED.store(crate::config::DEBUG_DRILL_HARDLOCKUP, Ordering::Release);
    DIAG.store(crate::config::DEBUG_NMI_DIAG, Ordering::Release);
    SOFTDRILL_ARMED.store(crate::config::DEBUG_DRILL_SOFTLOCKUP, Ordering::Release);
    // HOTPATH-PRINT: one boot line when the config arms a self-check.
    if SMOKE_ARMED.load(Ordering::Acquire) || DIAG.load(Ordering::Acquire) {
        crate::pr_info!(
            "nmi-watchdog: config-armed (nmi_smoke={} nmi_diag={})",
            crate::config::DEBUG_NMI_SMOKE,
            crate::config::DEBUG_NMI_DIAG
        );
    }
}

/// Late-boot slot (lib.rs, next to dlspin::late_init): secondaries are
/// online and the scheduler is live, so the pinned sender threads can
/// be placed and their hres wakes serviced. Spawns one `nmiwd/N`
/// sender per CPU (reference `watchdog/N` shape), the synthetic wedge
/// kthread when enable_debug_drill_hardlockup, and fires the NMI-delivery
/// smoke when enable_debug_nmi_smoke.
pub fn late_init() {
    let cpus = crate::arch::smp::num_started_cpus();
    // One sender per CPU (the sleeper guarantees its host CPU services
    // an hres deadline every period even under nohz idle — that is the
    // whole coverage argument, see the module doc).
    for cpu in 0..cpus {
        let name = match cpu {
            0 => "nmiwd/0", 1 => "nmiwd/1", 2 => "nmiwd/2", 3 => "nmiwd/3",
            4 => "nmiwd/4", 5 => "nmiwd/5", 6 => "nmiwd/6", _ => "nmiwd/7",
        };
        let spawned = crate::process::kthread::kthread_run_on_cpu(
            nmiwd_fn,
            cpu as *mut core::ffi::c_void,
            name,
            cpu,
        );
        if spawned.is_none() {
            crate::pr_err!("nmi-watchdog: {} sender spawn FAILED on cpu={}", name, cpu);
        }
    }

    if SOFTDRILL_ARMED.load(Ordering::Acquire) {
        // Pin to the LAST started CPU (never the boot CPU on SMP>=2).
        let target = if cpus > 1 { cpus - 1 } else { 0 };
        let spawned = crate::process::kthread::kthread_run_on_cpu(
            softdrill_hog_fn,
            core::ptr::null_mut(),
            "softlockup-hog",
            target,
        );
        // HOTPATH-PRINT: drill arm report (enable_debug_drill_softlockup boots only).
        crate::pr_info!(
            "nmi-watchdog: softlockup parity drill armed, hog pinned to cpu={} ({})",
            target,
            if spawned.is_some() { "spawned" } else { "SPAWN FAILED" }
        );
    }

    if DRILL_ARMED.load(Ordering::Acquire) {
        // Pin the wedge to the LAST started CPU (the drill runs from
        // the boot CPU, so on SMP>=2 this is never the boot CPU — the
        // boot CPU keeps its nmiwd sender alive to observe).
        let target = if cpus > 1 { cpus - 1 } else { 0 };
        let spawned = crate::process::kthread::kthread_run_on_cpu(
            drill_hog_fn,
            core::ptr::null_mut(),
            "hardlockup-hog",
            target,
        );
        // HOTPATH-PRINT: drill arm report (enable_debug_drill_hardlockup boots only).
        crate::pr_info!(
            "nmi-watchdog: hardlockup drill armed, hog pinned to cpu={} ({})",
            target,
            if spawned.is_some() { "spawned" } else { "SPAWN FAILED" }
        );
    }

    if SMOKE_ARMED.load(Ordering::Acquire) {
        // The delivery smoke: one NMI to SELF. Runs the vector-2 stub +
        // handler end to end; the sender thread prints the verdict on
        // its first pass (the NMI is asynchronous to this store — the
        // counter is sampled later, not raced for the print itself).
        let me = crate::arch::cpu_id() as usize;
        if me < cpus {
            let lapic = crate::drivers::intc::apic::lapic_id(me);
            if lapic != u32::MAX {
                crate::drivers::intc::apic::send_nmi(lapic);
                // HOTPATH-PRINT: smoke arm report (enable_debug_nmi_smoke boots).
                crate::pr_info!("nmi-watchdog: smoke self-NMI sent (cpu={})", me);
            } else {
                SMOKE_VERDICT.store(2, Ordering::Release);
            }
        } else {
            SMOKE_VERDICT.store(2, Ordering::Release);
        }
    }
}

// ============================================================================
// Sender thread (nmiwd/N — reference watchdog/N shape)
// ============================================================================

extern "C" fn nmiwd_fn(arg: *mut core::ffi::c_void) -> i32 {
    use crate::process::task::TaskState;
    let _cpu_pin = (arg as usize) as usize;

    loop {
        if crate::process::kthread::kthread_should_stop() {
            break;
        }
        // Period sleep — the khungtaskd shape (state-first one-shot
        // wake; never a waker-less schedule). Jiffy granularity is fine
        // for a thresh/2 cadence.
        // Sleep window: the period (thresh/2), but capped at 1.8 s — the
        // wakewatch strand census flags >2 s no-run stretches, and a
        // watchdog sender must never look like a strand (that was observed
        // live: WAKE-STRANDED pid=nmiwd at 2090 ms on the first drill
        // boot). The per-target SEND_TS gate keeps the NMI volume at one
        // per target per period, so shorter passes are free.
        let interval_jiffies =
            ((crate::debug::softlockup::threshold_secs() * 1000 / 2).clamp(200, 1800)
                * crate::config::KERNEL_HZ as u64
                / 1000)
                .max(1);
        let my_pid = match crate::sched::current() {
            Some(t) => t.pid(),
            None => break,
        };
        let target = crate::drivers::timer::get_jiffies() + interval_jiffies;
        let timer_id = crate::timer::add_timer_wakeup(target, my_pid);
        if timer_id != 0 {
            crate::sched::current().map(|t| t.set_state(TaskState::new(TaskState::INTERRUPTIBLE)));
            if crate::drivers::timer::get_jiffies() >= target {
                if let Some(t) = crate::sched::current() {
                    t.set_state(TaskState::new(TaskState::RUNNING));
                    crate::sched::dequeue_task(t);
                }
                crate::timer::del_timer(timer_id);
            } else {
                crate::arch::cpu::restore_irq(true);
                crate::sched::schedule();
                if crate::timer::timer_pending(timer_id) {
                    crate::timer::del_timer(timer_id);
                }
            }
        } else {
            // Timer table full — stay runnable, yield, retry (khungtaskd).
            crate::sched::schedule();
        }

        // ---- the send pass ----
        send_pass();
        // enable_debug_nmi_diag: one census line per pass (task context, printk is
        // legal here) — NMI receive counters + streaks per CPU. The
        // delivery-leg evidence when a wedge eats the reports themselves.
        if DIAG.load(Ordering::Acquire) {
            let mut line = alloc::format!(
                "NMI-DIAG: cpu={} recv=[",
                (arg as usize) as usize
            );
            for c in 0..crate::arch::smp::num_started_cpus().min(MAX_CPUS) {
                if c > 0 {
                    line.push(',');
                }
                line.push_str(&alloc::format!(
                    "{}:{}/s{}",
                    c,
                    NMI_RECV[c].load(Ordering::Relaxed),
                    STREAK[c].load(Ordering::Relaxed)
                ));
            }
            line.push(']');
            crate::pr_info!("{}", line);
        }

        // Smoke verdict + stray-NMI report ride the first passes
        // (task context: printk is legal here, unlike NMI context).
        smoke_report();
        stray_report();
    }
    0
}

/// One sender pass: NMI every other started CPU whose per-target
/// throttle has expired. The CAS rate gate makes the N senders
/// cooperative (each target gets at most one NMI per period no matter
/// how many senders wake).
fn send_pass() {
    if !enabled() {
        return;
    }
    let now = now_ns();
    let period = period_ns();
    let me = crate::arch::cpu_id() as usize;
    let cpus = crate::arch::smp::num_started_cpus();
    for t in 0..cpus.min(MAX_CPUS) {
        if t == me || !crate::arch::smp::cpu_started(t) {
            continue;
        }
        // Never NMI a CPU that has never serviced a tick (early-boot
        // park loop) — the softlockup detector's guard; a splat there
        // would be boot noise, not a lockup.
        if crate::fs::procfs::interrupts::timer_count(t) == 0 {
            continue;
        }
        let last = SEND_TS[t].load(Ordering::Acquire);
        if last != 0 && now.wrapping_sub(last) < period {
            continue;
        }
        if SEND_TS[t]
            .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue; // another sender won this target's slot
        }
        let lapic = crate::drivers::intc::apic::lapic_id(t);
        if lapic != u32::MAX {
            crate::drivers::intc::apic::send_nmi(lapic);
        }
    }
}

/// The NMI-delivery smoke verdict (nmi_smoke=1): after the self-NMI
/// fired at late_init, the first send_pass here samples the receive
/// counter. Prints DELIVERED (with the interrupt count and the
/// interrupted RIP the handler latched) or NOT-DELIVERED honestly.
fn smoke_report() {
    if !SMOKE_ARMED.load(Ordering::Acquire) {
        return;
    }
    let me = crate::arch::cpu_id() as usize;
    let n = if me < MAX_CPUS { NMI_RECV[me].load(Ordering::Acquire) } else { 0 };
    if n > 0 {
        // HOTPATH-PRINT: smoke verdict (enable_debug_nmi_smoke boots only).
        crate::pr_info!(
            "NMI-SMOKE: DELIVERED — cpu={} nmi_recv={} (handler ran end-to-end: stub, frame, exit)",
            me, n
        );
        SMOKE_ARMED.store(false, Ordering::Release);
        return;
    }
    // Give delivery a bounded window (two periods) before declaring
    // failure — an NMI that never arrives is itself the honest result.
    static SMOKE_PASSES: AtomicU64 = AtomicU64::new(0);
    let p = SMOKE_PASSES.fetch_add(1, Ordering::AcqRel);
    if p >= 2 {
        // HOTPATH-PRINT: smoke verdict (enable_debug_nmi_smoke boots only).
        crate::pr_err!(
            "NMI-SMOKE: NOT DELIVERED — cpu={} nmi_recv=0 after {} send passes; \
             ICR delivery-mode NMI does not reach guest vector 2 on this host; \
             the cross-NMI watchdog cannot work here (see design-divergences.md)",
            me, p
        );
        SMOKE_ARMED.store(false, Ordering::Release);
    }
}

/// One-line stray-NMI report (task context — the NMI handler only
/// counts, it cannot printk): NMIs that arrived while the detector was
/// disabled. The reference dmesgs "Uhhuh. NMI received" per event;
/// we aggregate to one line per report pass window.
fn stray_report() {
    let n = STRAY.swap(0, Ordering::AcqRel);
    if n > 0 {
        // HOTPATH-PRINT: stray-NMI aggregate — one line per report pass
        // when NMIs arrive with the detector disabled.
        crate::pr_warn!(
            "trap: {} unexpected NMI(s) while nmi_watchdog disabled (one aggregate line; reference Uhhuh class)",
            n
        );
    }
}

// ============================================================================
// NMI handler — called from the vector-2 stub (trap.S stub_nmi) with
// the interrupt frame and the CPU number.
// ============================================================================

/// x86_64 NMI entry body (the asm-visible `x86_nmi_entry` #[no_mangle]
/// thunk lives in the arch floor — forbid(unsafe_code) forbids the
/// attribute here; the floor's INV-ARCH-TRAP-77 note owns the raw
/// adoption). NMI context: inside the handler the interrupt gate has
/// IF off, and NMIs nest.
/// CONTRACT (the whole module lives by this): no locks, no allocation,
/// no printk ring — the splat path below uses the lockless raw console
/// (dlspin put_* family) and the audited diagnostic read edges only.
pub fn nmi_entry(regs: *mut crate::arch::pt_regs::PtRegs, cpu: usize) {
    if cpu >= MAX_CPUS {
        return; // gs-hell class: the stub read a garbage CPU number - no state updates
    }
    // INV-FOR-3 adoption: `regs` is the NMI stub's own frame at the top
    // of the current stack - machine-lifetime for the handler's body.
    let frame = crate::debug::forensics_edges::raw_ref(regs);

    // Reference nmi_cpu_backtrace: a backtrace request rides the same
    // NMI and is serviced BEFORE the watchdog sampling; its registers
    // are not watchdog data.
    if crate::debug::nmi_backtrace::nmi_cpu_backtrace(frame, cpu) {
        return;
    }

    NMI_RECV[cpu].fetch_add(1, Ordering::Relaxed);

    if !enabled() {
        STRAY.fetch_add(1, Ordering::Relaxed);
        return;
    }

    let now = now_ns();
    let ticks = crate::fs::procfs::interrupts::timer_count(cpu);
    let prev = PREV_TICKS[cpu].load(Ordering::Acquire);
    let prev_at = PREV_TS[cpu].load(Ordering::Acquire);
    PREV_TICKS[cpu].store(ticks, Ordering::Release);
    PREV_TS[cpu].store(now, Ordering::Release);

    if prev == 0 {
        // First sample for this CPU (or the CPU has never ticked — the
        // early-boot park shape): establish the baseline, nothing to
        // compare yet. Never fire on a CPU that has not serviced a
        // tick — same guard as the softlockup detector's boot filter.
        PROGRESS_TS[cpu].store(now, Ordering::Release);
        STREAK[cpu].store(0, Ordering::Release);
        return;
    }

    if ticks != prev {
        // Tick progress: healthy (or recovered). Reset the episode.
        PROGRESS_TS[cpu].store(now, Ordering::Release);
        STREAK[cpu].store(0, Ordering::Release);
        REPORTED[cpu].store(false, Ordering::Release);
        return;
    }

    // A frozen count is evidence only between two samples that are a
    // period apart. The reference's samples are spaced by the overflow
    // period of its own perf counter; these arrive as NMI IPIs, and one
    // NMI can run this handler again without a second one being sent
    // (measured with the per-CPU counters read through the debugger's
    // stub: a pass that delivers one NMI per CPU ran the handler twice
    // on four of them). Samples microseconds apart read the same count
    // on a healthy CPU, and a third one met the two-sample rule: the
    // false "stuck for 0s" report of about every second boot. Such a
    // sample is not a new one: it changes nothing, and the streak keeps
    // its value for the next sample a period away.
    if now.saturating_sub(prev_at) < period_ns() / 2 {
        return;
    }

    let streak = STREAK[cpu].fetch_add(1, Ordering::AcqRel) + 1;
    if streak < 2 {
        return; // one stale sample: wait for the confirming NMI
    }

    // Two consecutive NMIs (>= thresh apart) with zero serviced ticks.
    // The reference fires here; before printing, exclude the shapes
    // that are not lockups:
    //  - the CPU sits idle / early-boot (no current task, or the idle
    //    task pid 0): a nohz-parked CPU legitimately services no ticks
    //    (the reference stops the whole watchdog on idle entry);
    //  - the episode was already reported (rate limit).
    let cur = crate::sched::sched::cpu_state(cpu).current;
    let pid = match cur.is_null() {
        true => 0,
        false => crate::debug::forensics_edges::t_pid(cur),
    };
    if pid == 0 {
        return;
    }
    let elapsed_s = now.saturating_sub(PROGRESS_TS[cpu].load(Ordering::Acquire)) / 1_000_000_000;
    if REPORTED[cpu].swap(true, Ordering::AcqRel) {
        return; // already splatted this episode — rate limited
    }

    // HOTPATH-PRINT (whole path below): the hard-lockup splat — one
    // per lockup episode, latch above. Tracepoint per the observability
    // policy (kind 0 = SPLAT), then taint, then the lockless report.
    crate::trace::trace_hardlockup(0, pid, ticks, elapsed_s);
    crate::debug::pstore::arm_sink();
    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::SOFTLOCKUP);

    nmi_splat(frame, cpu, pid, ticks, elapsed_s);
}

/// The splat: lockless raw console, reference show_regs-from-NMI
/// parity. Contents: the BUG line (reference wording), the interrupted
/// task identity, the FULL register set from the NMI frame (the
/// interrupted context — the parity REMOTE-BT could never produce),
/// and the interrupted kernel frame-pointer chain.
fn nmi_splat(
    frame: &crate::arch::pt_regs::PtRegs,
    cpu: usize,
    pid: u32,
    ticks: u64,
    elapsed_s: u64,
) {
    use crate::debug::hardconsole::{putc, put_dec, put_hex, put_lit, put_sym};

    put_lit(b"BUG: hard lockup - CPU#");
    put_dec(cpu as u64);
    put_lit(b" stuck for ");
    put_dec(elapsed_s);
    put_lit(b"s! (nmi-watchdog: 2 samples, ticks=");
    put_dec(ticks);
    put_lit(b" frozen)\n");

    put_lit(b"  CPU: ");
    put_dec(cpu as u64);
    put_lit(b" PID: ");
    put_dec(pid as u64);
    let comm = current_comm(cpu);
    put_lit(b" Comm: ");
    put_lit(&comm);
    putc(b'\n');

    // ---- full register set (oops_show_regs layout, lockless) ----
    // Reference layout: RIP: 0010:<sym> / RSP: 0018:<rsp> EFLAGS: <eflags>
    // (oops_show_regs; CS/SS as 4 hex digits).
    put_lit(b"RIP: ");
    put_hex4(frame.cs & 0xffff);
    putc(b':');
    put_hex(frame.rip);
    putc(b' ');
    put_sym(frame.rip);
    putc(b'\n');
    put_lit(b"RSP: ");
    put_hex4(frame.ss & 0xffff);
    putc(b':');
    put_hex(frame.rsp);
    put_lit(b" EFLAGS: ");
    put_hex(frame.rflags);
    putc(b'\n');
    let cells: [(&str, u64); 15] = [
        ("RAX", frame.rax),
        ("RBX", frame.rbx),
        ("RCX", frame.rcx),
        ("RDX", frame.rdx),
        ("RSI", frame.rsi),
        ("RDI", frame.rdi),
        ("RBP", frame.rbp),
        ("R8", frame.r8),
        ("R9", frame.r9),
        ("R10", frame.r10),
        ("R11", frame.r11),
        ("R12", frame.r12),
        ("R13", frame.r13),
        ("R14", frame.r14),
        ("R15", frame.r15),
    ];
    for row in cells.chunks(3) {
        for (i, (name, val)) in row.iter().enumerate() {
            if i > 0 {
                putc(b' ');
            }
            put_lit(name.as_bytes());
            put_lit(b": ");
            put_hex(*val);
        }
        putc(b'\n');
    }

    // ---- interrupted-context kernel stack (the parity core: the NMI
    // interrupted the spinner, so frame.rbp chains the live frames of
    // whatever the CPU has been executing) ----
    put_lit(b"Call Trace (interrupted context, NMI):\n");
    if frame.user_mode() {
        put_lit(b"    (interrupted in USER mode - no kernel chain)\n");
    } else {
        print_frame_chain(frame.rbp);
    }
    put_lit(b"--- hard lockup report end (rate-limited: once per episode) ---\n");
}

/// The interrupted-context kernel frame-pointer chain walk, shared by
/// the hardlockup splat and the NMI backtrace (both print the same
/// "Call Trace" shape from NMI context, reference show_regs parity).
pub fn print_frame_chain(rbp0: u64) {
    use crate::debug::hardconsole::{putc, put_hex, put_lit, put_sym};
    let mut fp = rbp0;
    let mut shown = 0usize;
    while shown < 24 {
        if fp == 0 || fp % 8 != 0 || fp < 0x8000_0000 {
            break;
        }
        // INV-FOR-2 reads: the caller validated alignment + kernel
        // canon range; the two frame words are the standard unwind.
        let ret = crate::debug::forensics_edges::diag_read_qword((fp + 8) as usize);
        let next = crate::debug::forensics_edges::diag_read_qword(fp as usize);
        if ret == 0 {
            break;
        }
        put_lit(b"    ");
        put_hex(ret);
        putc(b' ');
        put_sym(ret);
        putc(b'\n');
        shown += 1;
        if next <= fp || next.wrapping_sub(fp) > 0x4000 {
            break;
        }
        fp = next;
    }
    if shown == 0 {
        put_lit(b"    (no frames - wild or torn rbp)\n");
    }
}

/// 4-hex-digit field (the oops_show_regs CS/SS column width).
fn put_hex4(v: u64) {
    use crate::debug::hardconsole::putc;
    static HEX: &[u8; 16] = b"0123456789abcdef";
    for shift in (0..16).rev().step_by(4) {
        putc(HEX[((v >> shift) & 0xF) as usize]);
    }
}

/// The interrupted task's comm (16-byte fixed array read through the
/// forensics edge; printable-filtered like the REMOTE-BT path).
fn current_comm(cpu: usize) -> [u8; 17] {
    let mut out = [0u8; 17];
    let cur = crate::sched::sched::cpu_state(cpu).current;
    if cur.is_null() {
        return out;
    }
    let Some(t) = crate::debug::forensics_edges::adopt_task(cur) else {
        return out;
    };
    let comm = t.comm();
    let mut cl = 0;
    for &b in comm.iter() {
        if b == 0 || cl == 16 {
            break;
        }
        if (0x20..0x7f).contains(&b) {
            out[cl] = b;
            cl += 1;
        }
    }
    out
}

// ============================================================================
// Synthetic IF=0 wedge (hardlockup=1 — the acceptance drill). The
// dlspin holder shape: acquire under irqsave, spin with IF=0 for a
// bounded wall window, then release and exit. During the window this
// CPU's tick is dead — every same-CPU observer is blind, REMOTE-BT
// times out, and the ONLY witness is the cross-NMI watchdog.
// ============================================================================

/// The wedge lock — dedicated (never taken by any other subsystem) so
/// the drill cannot mask a real wedge's report.
static DRILL_LOCK: crate::sync::spinlock::Spinlock<()> = crate::sync::spinlock::Spinlock::new(());

/// Spin wall window: 90 s comfortably spans a default 10 s threshold
/// (first possible report at ~thresh + one period).
const DRILL_SPIN_S: u64 = 90;

extern "C" fn drill_hog_fn(_arg: *mut core::ffi::c_void) -> i32 {
    // HOTPATH-PRINT: drill arm report (enable_debug_drill_hardlockup boots only).
    crate::pr_info!(
        "HARDLOCKUP-DRILL: hog on cpu={} — freezing with IF=0 for {}s (expect the NMI splat)",
        crate::arch::cpu_id(),
        DRILL_SPIN_S
    );
    let g = DRILL_LOCK.lock_irqsave();
    let t0 = crate::arch::cpu::read_time();
    let cap = DRILL_SPIN_S * crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let mut beat = 0u64;
    while {
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        elapsed < cap
    } {
        // Progress beat printed RAW (IF=0: no printk here — dlspin
        // put_* family), one line per 10 s, so the serial log shows
        // the wedge is alive and the splat's elapsed column has a
        // reference point.
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        if elapsed / (10 * crate::config::TIMER_CLOCK_FREQ_HZ as u64) > beat {
            beat = elapsed / (10 * crate::config::TIMER_CLOCK_FREQ_HZ as u64);
            use crate::debug::hardconsole::{put_dec, put_lit};
            put_lit(b"HARDLOCKUP-DRILL: cpu=");
            put_dec(crate::arch::cpu_id() as u64);
            put_lit(b" spinning IF=0 t=");
            put_dec(beat * 10);
            put_lit(b"s\n");
        }
        core::hint::spin_loop();
    }
    drop(g);
    // HOTPATH-PRINT: drill end report (enable_debug_drill_hardlockup boots only).
    crate::pr_info!(
        "HARDLOCKUP-DRILL: hog released after {}s — boot continues",
        DRILL_SPIN_S
    );
    0
}

/// The soft-lockup parity wedge (softlockupdrill=1): mask THIS CPU's
/// LAPIC timer and spin WITH interrupts enabled for a bounded window.
/// The CPU stays alive (it services IPIs and NMIs), its touch_ts
/// freezes, and the peer's softlockup check names it — the REMOTE-BT
/// capture then SUCCEEDS and prints the stuck context's full register
/// set (GAP 2 parity evidence). The NMI hard-lockup detector will ALSO
/// report this CPU (its tick count is frozen — exactly the reference's
/// is_hardlockup predicate); both reports naming the same spinner is
/// the correct parity behavior, not a double-fire bug.
const SOFTDRILL_SPIN_S: u64 = 60;

extern "C" fn softdrill_hog_fn(_arg: *mut core::ffi::c_void) -> i32 {
    // HOTPATH-PRINT: drill arm report (softlockupdrill=1 boots only).
    crate::pr_info!(
        "SOFTLOCKUP-DRILL: hog on cpu={} - masking own LAPIC timer, spinning IF=1 for {}s",
        crate::arch::cpu_id(),
        SOFTDRILL_SPIN_S
    );
    crate::arch::x86_64::trap::disable_timer_interrupt();
    let t0 = crate::arch::cpu::read_time();
    let cap = SOFTDRILL_SPIN_S * crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let mut beat = 0u64;
    loop {
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        if elapsed >= cap {
            break;
        }
        if elapsed / (10 * crate::config::TIMER_CLOCK_FREQ_HZ as u64) > beat {
            beat = elapsed / (10 * crate::config::TIMER_CLOCK_FREQ_HZ as u64);
            use crate::debug::hardconsole::{put_dec, put_lit};
            put_lit(b"SOFTLOCKUP-DRILL: cpu=");
            put_dec(crate::arch::cpu_id() as u64);
            put_lit(b" spinning IF=1 (tick masked) t=");
            put_dec(beat * 10);
            put_lit(b"s\n");
        }
        core::hint::spin_loop();
    }
    crate::arch::x86_64::trap::enable_timer_interrupt();
    // HOTPATH-PRINT: drill end report (softlockupdrill=1 boots only).
    crate::pr_info!(
        "SOFTLOCKUP-DRILL: hog released after {}s - timer re-armed, boot continues",
        SOFTDRILL_SPIN_S
    );
    0
}
