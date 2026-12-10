#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/stat — per-CPU time accounting and system counters.
//!
//! Linux's /proc/stat is the first file anyone reads when the question
//! is "where did the time go". Its layout:
//!
//! ```text
//! cpu  <user> <nice> <system> <idle> <iowait> <irq> <softirq> <steal> <guest> <guest_nice>
//! cpu0 ...
//! ...
//! intr <total interrupts since boot>
//! ctxt <total context switches since boot>
//! btime <boot time, epoch seconds>
//! processes <forks since boot>
//! procs_running <runnable tasks>
//! procs_blocked <tasks blocked on I/O>
//! ```
//!
//! Accounting model (Linux's `account_process_tick`): the timer tick
//! charges one jiffy to whatever was running — the IDLE time when the
//! CPU had nothing to run, the task's USER time when the tick hit it in
//! user mode, and SYSTEM time when it hit it in kernel mode. A kernel
//! thread (no address space) is SYSTEM time, not idle time.
//!
//! The per-task half of the same accounting (utime/stime) lives on the
//! `Task` and is charged by the architecture tick handler; the switches
//! are counted in the scheduler's `context_switch`.

use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::process::task::TaskState;

/// One CPU's time accounting, in jiffies (Linux /proc/stat columns).
///
/// `nice`, `iowait`, `irq`, `softirq`, `steal`, `guest` and
/// `guest_nice` exist because Linux's file has those columns; Rux has
/// no nice levels, no iowait accounting and no IRQ-time accounting
/// (CONFIG_IRQ_TIME_ACCOUNTING is off on many Linux boxes too), so
/// they report zero rather than a fabricated number.
pub struct CpuTime {
    pub user: AtomicU64,
    pub nice: AtomicU64,
    pub system: AtomicU64,
    pub idle: AtomicU64,
    pub iowait: AtomicU64,
    pub irq: AtomicU64,
    pub softirq: AtomicU64,
    pub steal: AtomicU64,
    pub guest: AtomicU64,
    pub guest_nice: AtomicU64,
}

impl CpuTime {
    const fn new() -> Self {
        Self {
            user: AtomicU64::new(0),
            nice: AtomicU64::new(0),
            system: AtomicU64::new(0),
            idle: AtomicU64::new(0),
            iowait: AtomicU64::new(0),
            irq: AtomicU64::new(0),
            softirq: AtomicU64::new(0),
            steal: AtomicU64::new(0),
            guest: AtomicU64::new(0),
            guest_nice: AtomicU64::new(0),
        }
    }
}

static CPU_TIME: [CpuTime; crate::config::MAX_CPUS] =
    [const { CpuTime::new() }; crate::config::MAX_CPUS];

/// Per-CPU wall-clock credit for the tick accounting: the raw timer
/// time of the LAST dispatch (0 = this CPU never dispatched) and the
/// fixed-point remainder (raw ticks × KERNEL_HZ, below one jiffy).
static LAST_TICK_RAW: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];
static TICK_CREDIT: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];

/// Pure accrual: how many WHOLE KERNEL_HZ jiffies `delta_raw` raw
/// timer ticks add on top of the carried remainder `credit_raw`, and
/// the remainder left behind.
///
/// The timer dispatch is hrtimer-boosted (a busy CPU sees 230+/s
/// dispatches against KERNEL_HZ = 100): charging one jiffy per
/// dispatch made /proc/stat time run 2.3× faster than the wall clock
/// (the columns' RATIOS stayed right, the absolute USER_HZ scale did
/// not). Credit carries the sub-jiffy fraction between dispatches, so
/// the accrued jiffies track elapsed time at exactly KERNEL_HZ.
pub(crate) fn accrue_jiffies(delta_raw: u64, credit_raw: u64) -> (u64, u64) {
    let credit = credit_raw.saturating_add(delta_raw.saturating_mul(crate::config::KERNEL_HZ as u64));
    (
        credit / crate::config::TIMER_CLOCK_FREQ_HZ as u64,
        credit % crate::config::TIMER_CLOCK_FREQ_HZ as u64,
    )
}

/// Total context switches since boot (Linux /proc/stat "ctxt").
static CTXT_SWITCHES: AtomicU64 = AtomicU64::new(0);

/// Total forks since boot (Linux /proc/stat "processes").
static FORKS: AtomicU64 = AtomicU64::new(0);

/// Charge one timer dispatch to the calling CPU's time accounting.
///
/// `user_mode` is the privilege mode the timer hit. The idle task
/// (pid 0) means the CPU had nothing to run — that is idle time, not
/// system time.
///
/// Returns the number of jiffies the dispatch carried (wall-clock
/// scaled — see `accrue_jiffies`), so the caller can charge the SAME
/// amount to the interrupted task's utime/stime and stay on the same
/// scale.
pub fn charge_tick(user_mode: bool) -> u64 {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= crate::config::MAX_CPUS {
        return 0;
    }
    let now = crate::arch::cpu::read_time();
    let last = LAST_TICK_RAW[cpu].swap(now, Ordering::Relaxed);
    let (jiffies, credit) = if last == 0 {
        // First dispatch on this CPU: one jiffy, no history to
        // integrate over.
        (1u64, 0u64)
    } else {
        let (j, c) = accrue_jiffies(now.saturating_sub(last), TICK_CREDIT[cpu].load(Ordering::Relaxed));
        // A CPU that comes back after a long stop (hotplug, debugger
        // pause) credits at most 1000 jiffies per dispatch.
        (j.min(1000), c)
    };
    TICK_CREDIT[cpu].store(credit, Ordering::Relaxed);

    let idle = match crate::sched::current() {
        Some(task) => task.pid() == 0,
        None => true,
    };
    if idle {
        CPU_TIME[cpu].idle.fetch_add(jiffies, Ordering::Relaxed);
    } else if user_mode {
        CPU_TIME[cpu].user.fetch_add(jiffies, Ordering::Relaxed);
    } else {
        CPU_TIME[cpu].system.fetch_add(jiffies, Ordering::Relaxed);
    }
    jiffies
}

/// Count one context switch and split it into the per-task voluntary /
/// involuntary buckets (Linux's `__schedule` accounting).
///
/// A task that was still runnable when it was switched out was
/// PREEMPTED — involuntary. A task that had gone to sleep had BLOCKED
/// — voluntary.
pub fn note_switch(prev: &crate::process::task::Task) {
    CTXT_SWITCHES.fetch_add(1, Ordering::Relaxed);
    // perf per-CPU context-switch accounting (PERF_COUNT_SW_CONTEXT_
    // SWITCHES; one relaxed load when no perf event wants it).
    crate::perf::note_ctxsw();
    if prev.pid() == 0 {
        return; // the idle task is not a process
    }
    let state = prev.state().bits();
    let blocked = state & (TaskState::INTERRUPTIBLE | TaskState::UNINTERRUPTIBLE) != 0;
    if blocked {
        prev.nvcsw.fetch_add(1, Ordering::Relaxed);
        // NOTE: this is a voluntary context switch (nvcsw), NOT a
        // schedstat yld_count — Linux counts yld_count only in the
        // sched_yield paths (kernel/sched/syscalls.c), so the schedstat
        // counter is bumped from sys_sched_yield, not here.
    } else {
        prev.nivcsw.fetch_add(1, Ordering::Relaxed);
    }
}

/// Count one fork (Linux /proc/stat "processes").
pub fn note_fork() {
    FORKS.fetch_add(1, Ordering::Relaxed);
}

/// Total context switches since boot.
pub fn total_context_switches() -> u64 {
    CTXT_SWITCHES.load(Ordering::Relaxed)
}

/// Total forks since boot.
pub fn total_forks() -> u64 {
    FORKS.load(Ordering::Relaxed)
}

/// Number of runnable tasks (Linux "procs_running").
fn procs_running() -> u64 {
    crate::sched::sched::grq_diag_counts().0 as u64
}

/// Number of tasks blocked on I/O (Linux "procs_blocked": state D).
fn procs_blocked() -> u64 {
    let mut blocked = 0u64;
    // Non-blocking walk: a busy bucket is skipped rather than waited
    // for, so reading /proc/stat never blocks the caller.
    crate::process::pid_hash::pid_hash_for_each_task_try(|task| {
        // SAFETY: the pid-hash walk hands out live task pointers.
        let t =  &*task ;
        if t.pid() != 0 && t.state().bits() & TaskState::UNINTERRUPTIBLE != 0 {
            blocked += 1;
        }
    });
    blocked
}

/// Boot time in epoch seconds (Linux "btime").
///
/// The wall-clock epoch offset is the realtime value that corresponds to
/// monotonic time zero, i.e. the moment the kernel started counting —
/// exactly what Linux reports in btime.
fn btime() -> u64 {
    crate::timer::wall_epoch_offset_ns() / 1_000_000_000
}

/// Generate /proc/stat content (Linux layout).
///
/// leg-36: the fixed-shape cpu rows are derived by `procfile!`'s
/// `cols` form (rust-design-headroom §4, track-1 third conversion) —
/// the column list, the row function's argument order and the
/// rendered byte order are one declaration (`stat_cpu_row`,
/// `STAT_CPU_COLUMNS`, shape-tested). The two DYNAMIC-arity lines
/// (`intr`, `softirq` — sums over live IRQ/vector tables) and the
/// kv tail (`render_kv`, keys listed once, in order) stay explicit:
/// they have no fixed field list to derive.
pub fn generate() -> Vec<u8> {
    let mut out = String::new();
    let num_cpus = crate::arch::smp::num_started_cpus().min(crate::config::MAX_CPUS);

    // Aggregate line: the sum over all CPUs. Linux prints the label
    // as "cpu  " (two spaces) so the columns align under the cpu0
    // rows — the trailing space belongs to the label passed here.
    let mut user = 0u64;
    let mut nice = 0u64;
    let mut system = 0u64;
    let mut idle = 0u64;
    let mut iowait = 0u64;
    let mut irq = 0u64;
    let mut softirq = 0u64;
    let mut steal = 0u64;
    let mut guest = 0u64;
    let mut guest_nice = 0u64;
    for cpu in 0..num_cpus {
        user += CPU_TIME[cpu].user.load(Ordering::Relaxed);
        nice += CPU_TIME[cpu].nice.load(Ordering::Relaxed);
        system += CPU_TIME[cpu].system.load(Ordering::Relaxed);
        idle += CPU_TIME[cpu].idle.load(Ordering::Relaxed);
        iowait += CPU_TIME[cpu].iowait.load(Ordering::Relaxed);
        irq += CPU_TIME[cpu].irq.load(Ordering::Relaxed);
        softirq += CPU_TIME[cpu].softirq.load(Ordering::Relaxed);
        steal += CPU_TIME[cpu].steal.load(Ordering::Relaxed);
        guest += CPU_TIME[cpu].guest.load(Ordering::Relaxed);
        guest_nice += CPU_TIME[cpu].guest_nice.load(Ordering::Relaxed);
    }
    out.push_str(&stat_cpu_row(
        "cpu ",
        user, nice, system, idle, iowait, irq, softirq, steal, guest, guest_nice,
    ));

    // Per-CPU lines.
    for cpu in 0..num_cpus {
        out.push_str(&stat_cpu_row(
            &format!("cpu{}", cpu),
            CPU_TIME[cpu].user.load(Ordering::Relaxed),
            CPU_TIME[cpu].nice.load(Ordering::Relaxed),
            CPU_TIME[cpu].system.load(Ordering::Relaxed),
            CPU_TIME[cpu].idle.load(Ordering::Relaxed),
            CPU_TIME[cpu].iowait.load(Ordering::Relaxed),
            CPU_TIME[cpu].irq.load(Ordering::Relaxed),
            CPU_TIME[cpu].softirq.load(Ordering::Relaxed),
            CPU_TIME[cpu].steal.load(Ordering::Relaxed),
            CPU_TIME[cpu].guest.load(Ordering::Relaxed),
            CPU_TIME[cpu].guest_nice.load(Ordering::Relaxed),
        ));
    }

    // Linux's intr line: the grand total, then one sum over CPUs per
    // IRQ, in IRQ index order (fs/proc/stat.c show_stat). Linux
    // accumulates the total from the very values it prints; Rux reads
    // each source once and sums those, so the total always equals the
    // tail (no read-skew between two passes). The per-IRQ tail uses
    // the same source list as /proc/interrupts: the two arch-internal
    // vectors first (timer, IPI soft-interrupt), then the external
    // (PLIC) lines.
    out.push_str("intr ");
    {
        let mut total = 0u64;
        let mut line = String::new();
        // Arch-internal vectors (not in the PLIC irq space).
        for cpu in 0..num_cpus {
            let v = super::interrupts::timer_count(cpu);
            total = total.saturating_add(v);
            line.push(' ');
            line.push_str(&v.to_string());
        }
        for cpu in 0..num_cpus {
            let v = super::interrupts::soft_count(cpu);
            total = total.saturating_add(v);
            line.push(' ');
            line.push_str(&v.to_string());
        }
        // External IRQs, IRQ index order 0..48 (rows 16..31 do not
        // exist on either board we boot; Linux prints its full NR_IRQS
        // space the same way, holes included).
        for irq in 0..48u32 {
            let mut sum = 0u64;
            for cpu in 0..num_cpus {
                sum = sum.saturating_add(crate::interrupt::irq_get_count(irq, cpu));
            }
            total = total.saturating_add(sum);
            line.push(' ');
            line.push_str(&sum.to_string());
        }
        out.push_str(&total.to_string());
        out.push_str(&line);
    }
    out.push('\n');
    // kv tail: Linux order ctxt/btime/processes/procs_running/
    // procs_blocked (fs/proc/stat.c show_stat); keys and order are one
    // list here — same drift floor as the macro's kv form.
    out.push_str(&super::procfile::render_kv(&[
        ("ctxt", &total_context_switches()),
        ("btime", &btime()),
        ("processes", &total_forks()),
        ("procs_running", &procs_running()),
        ("procs_blocked", &procs_blocked()),
    ]));
    // Linux's aggregate softirq line: the grand total FIRST (fs/proc/
    // stat.c show_stat — mpstat reads field 1 as the total), then one
    // value per vector in the kernel's vector order. Dynamic arity
    // (NR_SOFTIRQS sums), so it stays explicit — see the generate()
    // doc note.
    // The reference prints "softirq <total> <v0> <v1> ..." — field 1 is
    // the grand total (mpstat reads it as such); ours had only the
    // per-vector values, so field 1 read the HI vector, usually 0.
    let mut line = alloc::string::String::from("softirq");
    let mut softirq_total = 0u64;
    for vec in 0..crate::interrupt::softirq::NR_SOFTIRQS {
        let mut total = 0u64;
        for cpu in 0..num_cpus {
            total = total.saturating_add(crate::interrupt::softirq::raised_count(cpu, vec));
        }
        softirq_total = softirq_total.saturating_add(total);
        line.push_str(&format!(" {}", total));
    }
    // Splice the grand total in as field 1.
    if let Some(rest) = line.strip_prefix("softirq") {
        let mut full = alloc::format!("softirq {}", softirq_total);
        full.push_str(rest);
        line = full;
    }
    out.push_str(&line);
    out.push('\n');

    out.into_bytes()
}

crate::procfile! {
    /// /proc/stat cpu rows — fixed 10-column jiffy lines (Linux
    /// fs/proc/stat.c show_stat order; user..guest_nice). The argument
    /// order IS the column order; the aggregate row passes `"cpu "` as
    /// the label (Linux's two-space alignment, see generate()).
    rowfn stat_cpu_row(label: &str) columns STAT_CPU_COLUMNS test stat_row_shape
        -> alloc::string::String cols {
        "user"        => user,
        "nice"        => nice,
        "system"      => system,
        "idle"        => idle,
        "iowait"      => iowait,
        "irq"         => irq,
        "softirq"     => softirq,
        "steal"       => steal,
        "guest"       => guest,
        "guest_nice"  => guest_nice,
    }
}

