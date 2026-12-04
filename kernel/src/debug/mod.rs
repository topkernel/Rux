//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! DFX Subsystem — Debug, Fault, and Diagnostics
//!
//! Unified diagnostic subsystem for the Rux kernel. Consolidates scattered
//! debugging features into a single module and implements critical missing
//! capabilities for production kernel debugging.
//!
//! # Modules
//!
//! - `taint`      — Kernel taint bitmask
//! - `backtrace`  — Reusable `dump_stack()`, `dump_regs()`, `dump_csrs()`
//! - `bug`        — `WARN()`, `BUG()` macros
//! - `softlockup` — Softlockup detector (per-CPU timestamp check)
//! - `hung_task`  — Hung task detector (khungtaskd kernel thread)
//!
//! # Macros
//!
//! ```rust
//! warn_on!(condition)       // Non-fatal warning if condition is true
//! warn_on_once!(condition)  // Same but fires only once per callsite
//! bug_on!(condition)        // Fatal BUG if condition is true
//! bug!()                    // Unconditional fatal BUG
//! ```

/// Boot-window tick sampler (debug-bootsample feature — compile-out class of
/// the release-gate consolidation; the DEBUG=1 profile arms it, the
/// debug_bootsample_window_secs config window stays explicit).
#[cfg(feature = "debug-bootsample")]
pub mod bootsample;
pub mod mmforensics;
pub mod taint;
/// Allocator class-lock holder watch (cmdline `rux:allocwatch (retired dfx=allocwatch)`): cross-CPU
/// naming of a small_alloc/slab/buddy class-lock holder frozen mid-section
/// (IF=0 kills its own tick; only the other CPU's tick can see it);
/// see debug/allocwatch.rs.
pub mod allocwatch;
pub mod backtrace;
pub mod hbpwatch;
pub mod bug;

pub mod softlockup;
pub mod hung_task;
/// NMI hard-lockup detector (x86_64 only — the other arches have no
/// architectural NMI; see docs/architecture/design-divergences.md
/// D-ARCHNMI-1): the debug-alignment GAP 1 detector. Config keys
/// enable_debug_nmi_smoke/nmi_diag/drill_hardlockup/drill_softlockup;
/// sysctl /proc/sys/kernel/nmi_watchdog.
#[cfg(feature = "x86_64")]
pub mod hardlockup;
/// NMI backtrace (x86_64 only, same reason as hardlockup): the
/// reference nmi_trigger_cpumask_backtrace / trigger_single_cpu_backtrace
/// / nmi_cpu_backtrace and the sysrq 'l' backend.
#[cfg(feature = "x86_64")]
pub mod nmi_backtrace;
// (round-5: debug/sbi_debug.rs DELETED — the SBI low-level print helpers
// had zero consumers anywhere in the tree; same dead-hunt-module class
// as round-4D's hexdump.rs.)
// NOTE (2026-11-27 consolidation): this file deliberately carries NO
// tree-level #![forbid(unsafe_code)] — unlike syscall (whose audited
// edges module is declared at the crate root, outside the forbid tree),
// dfx's audited unsafe file (forensics_edges, #[path = "unsafe.rs"]) is
// a CHILD of this module and would inherit a forbid. The per-file
// #![forbid(unsafe_code)] in every hunt/diagnostic file carries the
// boundary instead.
/// Runtime kernel symbol table (/proc/kallsyms, symbolized traces).
pub mod ksyms;
pub mod taskdump;
/// The subsystem's ONE audited unsafe file (mainline minimal-first
/// consolidation, 2026-11-27): the former `forensics_edges` collection
/// renamed to `unsafe.rs` on disk per the 2026-11-25 edges->unsafe.rs
/// naming decision (git mv keeps history); the #[path] keeps the FILE
/// name the gate requires while the module keeps its historical
/// `forensics_edges` identifier, so every crate::debug::forensics_edges
/// call site stays stable. The irreducibility proofs in
/// docs/architecture/safety-and-performance.md name this file as the
/// owner of the stale-handle read family; the hunt modules' absorbed
/// raw accesses join the same INV families here.
#[path = "unsafe.rs"]
pub mod forensics_edges;

/// bugdrill (debug-active only): the synthetic planted bug + bench
/// target for the ACTIVE-instrumentation drill — see debug/bugdrill.rs.
#[cfg(feature = "debug-active")]
pub mod bugdrill;
pub mod memwatch;
/// Full physical-accounting ledger (fake-OOM family): census + counters
/// reconciliation, triggered at the OOM moment and via the UART magic.
pub mod ledger;
/// Zero-put / free-refusal attribution counters (freelist-drift family):
/// which release site orphaned the census's refcount-0 pages.
pub mod driftwatch;
/// CLOCK_MONOTONIC jump tripwire (rux:monowatch (retired dfx=monowatch)): samples the shared
/// timebase ~1 Hz and reports backward motion or multi-second spikes
/// with the active clocksource named.
pub mod monowatch;
/// Buddy-meta shadow scan (rux:metawatch (retired dfx=metawatch)): periodic lock-confirmed
/// INV-HEAP-* audit of the buddy free lists + per-page bitmap; see
/// debug/metawatch.rs (wildwrite-hunt line).
pub mod metawatch;
/// Whole-syscall cost table + tick-mode accounting + kernel-rip page
/// histogram (perf-audit line, cmdline `syscost=1`); see debug/syscost.rs.
pub mod syscost;
/// Cached-file read(2) cost anatomy (perf-filerd lane, cmdline
/// `rux:filerd (retired dfx=filerd)`): RDTSC phase counters around the ext4 read fast path,
/// reported via /proc/filerd; see debug/filerd.rs.
pub mod filerd;
/// Dynamic debug (the reference's dynamic_debug discipline): every
/// `pr_debug!` site becomes a generated, queryable call site — the site
/// table is emitted from the source tree at compile time (build.rs
/// emit_dyndbg_sites), the control file arms sites at run time, and
/// release builds compile the table out; see debug/dyndbg.rs.
#[cfg(debug_assertions)]
pub mod dyndbg;
/// pstore-lite: the last panic's record in reserved RAM, re-exposed as
/// /sys/fs/pstore/console-ramoops-0 after the reboot (Tranche 5); see
/// debug/pstore.rs.
pub mod pstore;
/// The non-fatal Oops path: Linux-shaped report, pstore dmesg capture,
/// task-death policy (Tranche 5); see debug/oops.rs.
pub mod oops;
/// ext4/bio cost-anatomy counters (perf-audit line, cmdline `fsw=1`);
/// see debug/fsw.rs.
pub mod fsw;
/// AF_UNIX hot-path per-op phase anatomy (39th lane, cmdline `unixrd=1`):
/// monotonic-ns phase brackets around the recvmsg/recvfrom/writev unix
/// branches — names where the hilogd storm's 28-58 us per-op wall goes;
/// see debug/unixrd.rs.
pub mod unixrd;
/// fork/exec/exit phase profiler (cmdline forkprof=1, process-lifecycle
/// perf lane): TSC deltas per fork/exit phase, dumped at shutdown; see
/// debug/forkprof.rs.
pub mod forkprof;
/// mmap/mprotect stage profiler (cmdline mmprof=1, oh-launcher perf
/// handoff): TSC deltas per vm-op stage + issuer attribution, dumped
/// from the timer heartbeat; see debug/mmprof.rs.
pub mod mmprof;
/// Lost-park event ring (rux:lostpark (retired dfx=lostpark), fix-lostpark lane): last-64
/// scheduling events around an SMP lost-park wedge, dumped by the
/// wakewatch heartbeat when the system freezes; see debug/lostpark.rs.
pub mod lostpark;
/// Context-switch / wake / IPC-syscall cost anatomy (cctx=1, closegap
/// lane): NS-sum brackets for the __schedule, context_switch, wake and
/// semop/pipe/unix bodies, dumped at shutdown; see debug/cctx.rs.
pub mod cctx;
/// panicdrill (the panic-chain lane's synthetic shapes): the deep
/// chain / khungtaskd-snapshot / free_pages-reject panics the
/// in-boot-chain bar is graded against — see debug/panicdrill.rs.
pub mod panicdrill;
/// Spinlock-deadlock last-gasp bundle (D-31, debug-dlspin lane): inline
/// symbolization + cross-CPU holder peek + all-CPU stack twin +
/// spinpanic escalation on the 100M-spin deadlock warn path.
/// Compile-out class (debug-dlspin feature) of the release-gate
/// consolidation: release builds carry none of it; the DEBUG=1 profile
/// arms it and spinpanic=/spindeadlock= stay the second-stage arm.
// NMI/irqsafe raw console writers — always compiled (the NMI hard
// lockup splat needs them regardless of the dlspin drill gate).
mod hardconsole;

#[cfg(feature = "debug-dlspin")]
pub mod dlspin;

/// Initialize the DFX subsystem.
///
/// Called during kernel boot after `sched::init()`.
/// Starts the softlockup detector and hung task detector.
pub fn init() {
    // mmprof (cmdline mmprof=1): spawn the task-context dump thread here
    // (cmdline is parsed; the thread prints with the task emit budget).
    mmprof::ensure_dump_thread();
    // The taskdump census consumer (censusd) is created HERE, in process
    // context at boot — the reference's kthread_create is process-context
    // only. Its old lazy spawn ran from defer_emit_line, which the
    // periodic task dump reaches in idle context: the task build landed
    // on an idle stack (2026-12-02 idle-jump family). defer_emit_line's
    // call now only finds the thread already up.
    // Only where the census producers are armed at boot
    // (debug-trace-all — the DEBUG profile): a release boot never
    // queued a census line and gains no thread.
    #[cfg(feature = "debug-trace-all")]
    taskdump::ensure_defer_thread();
    // oops=panic seeds panic_on_oops (the sysctl can flip it later).
    oops::init_from_cmdline();
    // dlspin arm bits seed from the [features] debug domain (D-31):
    // enable_debug_dlspin_panic (escalation policy, no profile arms it)
    // and enable_debug_drill_dlspin (explicit DRILL=dlspin builds). The
    // whole bundle is compile-out class (debug-dlspin feature): release
    // builds carry none of it.
    #[cfg(feature = "debug-dlspin")]
    dlspin::init();
    // nmi smoke/diag + lockup drills arm from the [features] debug
    // domain (x86_64 module; sysctl /proc/sys/kernel/nmi_watchdog
    // stays the runtime switch).
    #[cfg(feature = "x86_64")]
    hardlockup::init();
    // softlockup detector (boot-start class, config::DEBUG_SOFTLOCKUP —
    // release default OFF per the 2026-11-29 directive; DEBUG=1 starts it).
    // The R57 CPU-liveness table (touch/last_touch_ns/cpu_irq_frozen_ms)
    // feeding the scheduler's slot-capture steal runs UNCONDITIONALLY —
    // check() refreshes it ahead of the ENABLED gate.
    // (An unconditional softlockup::init() used to sit here — it armed
    // the detector on every boot including release, contradicting the
    // config gate below; removed 2026-12-02, dbg-matrix2 audit.)
    if crate::config::DEBUG_SOFTLOCKUP {
        softlockup::init();
    }
    // Publish the tracepoint control surface (tracefs).
    crate::trace::files::register();

    // PAT memtype view (x86_64): /sys/kernel/debug/x86/pat_memtype_list —
    // the reference's arch_debugfs_dir file, mode 0400 (S_IRUSR). The
    // list composes the ranges the kernel programs uncached (see
    // arch/x86_64/pat.rs); Rux programs no IA32_PAT, so no runtime gate.
    #[cfg(feature = "x86_64")]
    crate::arch::x86_64::pat::register_debugfs();

    // ACTIVE instrumentation (debug-active feature): the debugfs
    // kprobes/{list,blacklist} files (the tracefs kprobe_events + ftrace
    // filter files are published by files::register).
    #[cfg(feature = "debug-active")]
    crate::trace::active_init();

    // The planted-bug trigger (debug-active feature): /sys/kernel/
    // debug/ruxdbg/bugdrill — inert at boot.
    #[cfg(feature = "debug-active")]
    bugdrill::register();

    // Dynamic-debug control file (debug builds; the pr_debug! macro and
    // this module both compile out of release): /sys/kernel/debug/
    // dynamic_debug/control — read lists the sites, write applies
    // queries (file/line/format selectors + [+-=]p flags; func rejected).
    #[cfg(debug_assertions)]
    dyndbg::register();

    // aarch64 bring-up probe (dfx-aa64-uaccess-selftest): exercise the
    // uaccess exception-table fault containment with a poisoned user
    // pointer before init exec — every access must come back EFAULT
    // with no oops. Compile-time gated (the aarch64 cmdline cannot
    // carry a dfx= switch yet: the EL2 trampoline clobbers the x0 DTB
    // pointer, so cmdline parsing falls back to the default string).
    #[cfg(all(feature = "aarch64", feature = "dfx-aa64-uaccess-selftest"))]
    crate::arch::aarch64::uaccess::selftest();
}

// ============================================================================
// Re-exported macros
// ============================================================================

/// `warn_on!` — Non-fatal warning if condition is true.
///
/// Returns `true` if the condition was true (warning was printed),
/// `false` otherwise. Always evaluates the condition.
///
/// # Example
/// ```rust
/// if warn_on!(ptr.is_null()) {
///     // warning was printed
/// }
/// ```
#[macro_export]
macro_rules! warn_on {
    ($cond:expr) => {{
        if $cond {
            $crate::debug::bug::warn(file!(), line!(), stringify!($cond));
            true
        } else {
            false
        }
    }};
}

/// `warn_on_once!` — Non-fatal warning, fires only once per callsite.
///
/// Uses a static `AtomicBool` per callsite to ensure the warning
/// is printed at most once per boot.
#[macro_export]
macro_rules! warn_on_once {
    ($cond:expr) => {{
        static ONCE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
        if $cond && $crate::debug::bug::warn_on_once_check(&ONCE) {
            $crate::debug::bug::warn(file!(), line!(), stringify!($cond));
            true
        } else {
            false
        }
    }};
}

/// `bug_on!` — Fatal BUG if condition is true.
///
/// If the condition is true, prints a BUG message with stack trace
/// and calls `panic!()`. The kernel will not continue.
#[macro_export]
macro_rules! bug_on {
    ($cond:expr) => {
        if $cond {
            $crate::debug::bug::bug(file!(), line!());
        }
    };
}

/// `bug!` — Unconditional fatal BUG.
///
/// Always triggers a BUG and calls `panic!()`. As an expression it has
/// the never type, so it can close a branch that must produce a value.
#[macro_export]
macro_rules! bug {
    () => {
        $crate::debug::bug::bug(file!(), line!())
    };
}

/// DFX shared: diagnostic read of ONE `T: Copy` through a task's page
/// tables (round-4 consolidation — the ONE audited PageTableWalker edge
/// for the dfx family; INV-DFXWALK-1: `root` is the diagnosed task's own
/// mm root and the read is read-only through the linear map).
#[cfg(feature = "dfx-futex-trace")]
pub(crate) fn walk_read<T: Copy>(root: u64, va: u64) -> Option<T> {
    // INV-DFXWALK-1 unchanged; the raw body is the audited edge
    // (forensics_edges::dfx_walk_read_raw).
    crate::debug::forensics_edges::dfx_walk_read_raw(root, va)
}
