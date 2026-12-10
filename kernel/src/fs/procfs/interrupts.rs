//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/interrupts - Interrupt statistics
//!
//! Reads per-IRQ per-CPU counters from the irq_desc framework.
//! Timer and software interrupt counters remain local (RISC-V internal,
//! not routed through PLIC/irq_desc).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// Maximum number of CPUs — must match config::MAX_CPUS
const MAX_CPUS: usize = crate::config::MAX_CPUS;

// ============================================================================
// Per-CPU local interrupt counters (RISC-V internal, not via PLIC)
// ============================================================================

/// Timer interrupt counters per CPU
static TIMER_COUNT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Software interrupt (IPI) counters per CPU
static SOFT_COUNT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

// ============================================================================
// Counter increment functions (called from trap handler)
// ============================================================================

/// Increment timer interrupt counter
pub fn timer_inc(cpu: usize) {
    if cpu < MAX_CPUS {
        TIMER_COUNT[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// Increment software interrupt counter
pub fn soft_inc(cpu: usize) {
    if cpu < MAX_CPUS {
        SOFT_COUNT[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

// ============================================================================
// Counter read functions
// ============================================================================

/// Get timer interrupt count
pub fn timer_count(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        TIMER_COUNT[cpu].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Get software interrupt count
pub fn soft_count(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        SOFT_COUNT[cpu].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// Total interrupts since boot, summed over every source this file
/// reports (Linux /proc/stat "intr").
pub fn total_interrupt_count() -> u64 {
    let num_cpus = crate::arch::smp::num_started_cpus().min(MAX_CPUS);
    let mut total = 0u64;
    for cpu in 0..num_cpus {
        total = total.saturating_add(timer_count(cpu));
        total = total.saturating_add(soft_count(cpu));
    }
    for irq in (1..=15).chain(32..=47) {
        for cpu in 0..num_cpus {
            total = total.saturating_add(crate::interrupt::irq_get_count(irq as u32, cpu));
        }
    }
    total
}

// ============================================================================
// PLIC counters now live in irq_desc.per_cpu_count
// These wrappers delegate to the IRQ framework.
// ============================================================================

/// Increment PLIC interrupt counter (delegates to irq framework)
pub fn plic_inc(irq: usize, cpu: usize) {
    crate::interrupt::irq_inc_count(irq as u32, cpu);
}

/// Get PLIC interrupt count (delegates to irq framework)
pub fn plic_count(irq: usize, cpu: usize) -> u64 {
    crate::interrupt::irq_get_count(irq as u32, cpu)
}

// ============================================================================
// /proc/interrupts generation
// ============================================================================

/// Generate /proc/interrupts content
pub fn generate() -> Vec<u8> {
    let mut output = String::new();

    let num_cpus = crate::arch::smp::num_started_cpus().min(MAX_CPUS);

    // Header: CPU0 CPU1 CPU2 CPU3 ...
    output.push_str("           ");
    for cpu in 0..num_cpus {
        output.push_str(&format!(" {:>10}", format!("CPU{}", cpu)));
    }
    output.push_str("\n");

    // Local timer interrupt. The reference's x86 file names this row
    // "LOC ... Local timer interrupts" (the tick rides the local APIC
    // timer); the RISC-V file names it "TMR ... RISC-V Timer".
    #[cfg(feature = "x86_64")]
    {
        output.push_str("LOC:      ");
        for cpu in 0..num_cpus {
            output.push_str(&format!(" {:>10}", timer_count(cpu)));
        }
        output.push_str("  Local timer interrupts\n");
    }
    #[cfg(not(feature = "x86_64"))]
    {
        output.push_str("TMR:      ");
        for cpu in 0..num_cpus {
            output.push_str(&format!(" {:>10}", timer_count(cpu)));
        }
        output.push_str("  RISC-V Timer\n");
    }

    // Software interrupt (IPI) counters, the RISC-V-only row: the x86
    // IPI paths (RESCHEDULE / CALL_FUNCTION / TLB_FLUSH) do not run
    // through soft_inc — an always-zero SWI row on x86 would be a
    // fabricated number, so x86 skips it (its special rows are LOC /
    // TLB / CAL / RES on the reference, populated by their own
    // counters).
    #[cfg(not(feature = "x86_64"))]
    {
        output.push_str("SWI:      ");
        for cpu in 0..num_cpus {
            output.push_str(&format!(" {:>10}", soft_count(cpu)));
        }
        output.push_str("  RISC-V Software IPI\n");
    }

    // x86_64 TLB-shootdown IPIs SENT (any path; the mm_cpumask filter's
    // target metric, OH boot lane 2026-11-12). Single machine-wide total
    // — the send sites do not attribute per-CPU.
    #[cfg(feature = "x86_64")]
    {
        let tlb = crate::arch::x86_64::ipi::TLB_IPI_SENT.load(Ordering::Relaxed);
        output.push_str(&format!("TLB:      {:>10}  TLB shootdowns\n", tlb));
    }

    // External interrupt vectors - read from irq_desc. The controller
    // tag follows the arch: the reference's x86 file tags MSI device
    // rows "PCI-MSI", the RISC-V file tags its external rows "PLIC".
    let show_irqs: Vec<usize> = (1..=15).chain(32..=47).collect();
    #[cfg(feature = "x86_64")]
    let controller_tag = "PCI-MSI";
    #[cfg(not(feature = "x86_64"))]
    let controller_tag = "PLIC";

    for irq in show_irqs {
        // IRQ number
        output.push_str(&format!("{:>3}: ", irq));

        // Per-CPU counts from irq_desc
        for cpu in 0..num_cpus {
            let count = crate::interrupt::irq_get_count(irq as u32, cpu);
            output.push_str(&format!(" {:>10}", count));
        }

        // Interrupt controller type
        output.push_str(&format!("  {} ", controller_tag));

        // IRQ type - level-triggered
        output.push_str("level ");

        // Device/driver name from irq_desc
        let name = crate::interrupt::irq_get_name(irq as u32)
            .unwrap_or(if irq >= 32 && irq < 128 { "virtio-pci" } else { "unknown" });
        output.push_str(name);
        output.push_str("\n");
    }

    // ERR count (spurious interrupts)
    output.push_str("ERR:          0\n");

    output.into_bytes()
}
