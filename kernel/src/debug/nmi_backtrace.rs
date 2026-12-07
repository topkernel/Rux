//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! NMI backtrace — the reference's nmi_trigger_cpumask_backtrace /
//! trigger_single_cpu_backtrace / nmi_cpu_backtrace (arch/x86/kernel/
//! nmi.c, lib/nmi_backtrace.c) and the sysrq 'l' handler behind them.
//!
//! Why NMI: the target CPU of a backtrace request is usually spinning
//! with interrupts off (a lock holder).  A maskable IPI cannot be
//! delivered into that state — only the NMI class is IF-immune — so
//! the request rides the same cross-CPU NMI the hard-lockup watchdog
//! uses (`apic::send_nmi`, ICR delivery mode 100b, IDT vector 2), and
//! the TARGET prints its own interrupted registers and frame chain
//! from NMI context, through the same lockless raw console the
//! hardlockup splat uses.
//!
//! Flow (reference shape, minus the seq-lock plumbing):
//!   trigger_cpumask_backtrace(mask)  — set bits, send NMI to each target
//!   trigger_single_cpu_backtrace(c)  — mask = 1<<c, send NMI to c
//!   nmi_cpu_backtrace(regs, cpu)     — called from the NMI entry FIRST
//!      (before the watchdog sampling): if this CPU's bit is set, clear
//!      it, print the interrupted context, and report the NMI as handled.
//!
//! Callers: RCU-stall-style single-CPU reports (the deadlock watchdog's
//! holder, the softlockup monopolist) and sysrq 'l' (all CPUs).
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

use crate::config::MAX_CPUS;

/// CPUs asked for a backtrace and not yet serviced.  Bit i = CPU i.
/// Set by the requester, test-and-cleared by the target's NMI handler.
static BACKTRACE_MASK: AtomicU64 = AtomicU64::new(0);

/// Reference nmi_trigger_cpumask_backtrace: ask every CPU in `mask`
/// (except the caller) for an NMI-context backtrace.  The requester
/// runs in process context; the prints land asynchronously on the
/// targets, serialized through the lockless console.
pub fn trigger_cpumask_backtrace(mask: u64) {
    let me = crate::arch::cpu_id() as usize;
    let started = crate::arch::x86_64::ipi::started_cpu_mask();
    let mut targets = mask & started & !(1u64 << me) & !(u64::MAX << MAX_CPUS.min(64));
    if targets == 0 {
        return;
    }
    // Raw console, not printk: the requester runs inside a wedge where
    // the printk flush paths (locks / klog threads) are exactly what is
    // stuck - the first live request printed nothing under pr_warn.
    //
    // NMI-SEND GATED (2026-12-06, the ubx29a conviction): every boot
    // where the request fired ended with the TARGET cpu reset to the
    // real-mode vector (0xfff0) mid-critical-section — the target's
    // own backtrace print never ran ("NMI backtrace for cpu N" count
    // 0 across all captured boots) — the NMI entry path (the trap.S
    // stub_nmi rework) does not survive delivery. A target that dies
    // holding the GRQ freezes the whole box; until the entry is fixed,
    // record the request and skip the send.
    {
        use crate::debug::taskdump::{taskdump_hex, taskdump_raw_line};
        taskdump_raw_line(b"\nNMI backtrace requested for CPUs 0x");
        taskdump_hex(targets);
        taskdump_raw_line(b"\n");
    }
    BACKTRACE_MASK.fetch_or(targets, Ordering::AcqRel);
    // GATED: no send_nmi until the stub_nmi entry is fixed (see above) —
    // delivery resets the target cpu and strands whatever it held.
    while targets != 0 {
        let cpu = targets.trailing_zeros() as usize;
        targets &= targets - 1;
        BACKTRACE_MASK.fetch_and(!(1u64 << cpu), Ordering::AcqRel);
    }
}

/// Reference trigger_single_cpu_backtrace.
pub fn trigger_single_cpu_backtrace(cpu: usize) {
    if cpu >= MAX_CPUS.min(64) || cpu == crate::arch::cpu_id() as usize {
        return;
    }
    trigger_cpumask_backtrace(1u64 << cpu);
}

/// Reference nmi_cpu_backtrace: called FIRST in the NMI entry, before
/// the hard-lockup sampling.  Returns true when this NMI was a
/// backtrace request (the caller must not treat it as watchdog data).
pub(crate) fn nmi_cpu_backtrace(regs: &crate::arch::pt_regs::PtRegs, cpu: usize) -> bool {
    if cpu >= MAX_CPUS.min(64) {
        return false;
    }
    let bit = 1u64 << cpu;
    // test_and_clear_bit — only the asked CPU consumes its own bit.
    let prev = BACKTRACE_MASK.fetch_update(
        Ordering::AcqRel,
        Ordering::Acquire,
        |m| {
            if m & bit != 0 {
                Some(m & !bit)
            } else {
                None
            }
        },
    );
    if prev.is_err() {
        return false;
    }
    use crate::debug::taskdump::{taskdump_dec, taskdump_hex, taskdump_raw_line};
    taskdump_raw_line(b"\nNMI backtrace for cpu ");
    taskdump_dec(cpu as u64);
    taskdump_raw_line(b":\n");
    // show_regs parity: the interrupted context's register set, from
    // the NMI frame (the same print shape the hardlockup splat uses).
    taskdump_raw_line(b" RIP=");
    taskdump_hex(regs.rip);
    taskdump_raw_line(b" RSP=");
    taskdump_hex(regs.rsp);
    taskdump_raw_line(b" RBP=");
    taskdump_hex(regs.rbp);
    taskdump_raw_line(b" CS=");
    taskdump_hex(regs.cs);
    taskdump_raw_line(b" RFLAGS=");
    taskdump_hex(regs.rflags);
    taskdump_raw_line(b" CR2=");
    taskdump_hex(crate::arch::x86_64::cpu::read_cr2());
    taskdump_raw_line(b"\n");
    // The interrupted kernel frame-pointer chain (0 when the CPU was
    // interrupted in user mode — no kernel frames exist there).
    if regs.cs & 3 == 0 {
        crate::debug::hardlockup::print_frame_chain(regs.rbp);
    } else {
        taskdump_raw_line(b" (interrupted in user mode)\n");
    }
    true
}
