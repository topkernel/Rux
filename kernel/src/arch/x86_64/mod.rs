//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 architecture support (QEMU q35, multiboot1 boot protocol)


// The unsafe floor for this file lives in kernel/src/arch/unsafe.rs
// (named INV-contracted operations); this file is compiler-enforced safe.
#![forbid(unsafe_code)]

pub use crate::arch::arch_floor::x86_64 as unsafe_edges;
pub mod boot;
pub mod mpk;
pub mod pt_regs;
pub mod trap;
pub mod context;
pub mod cpu;
pub mod mm;
pub mod smp;
pub mod ipi;
pub mod process;
pub mod thread;
pub mod uaccess;
/// PAT memtype view (/sys/kernel/debug/x86/pat_memtype_list — the
/// reference's arch_debugfs_dir file; see pat.rs for the honest scope:
/// Rux programs no IA32_PAT, the list is the uncached programming set).
pub mod pat;

use crate::println;

pub fn arch_init() {
    init();
}

pub fn init() {
    println!("arch: Initializing x86_64 architecture...");

    // Default-deny for direct kernel-side user-pointer dereferences:
    // user memory is reachable ONLY through the uaccess primitives,
    // matching the riscv64 SUM-clear semantics.
    //
    // SMAP is NOT armed at this stage (sec-r1, 2026-11-02): setting
    // CR4.SMAP before the IDT is up triple-faulted the machine on the
    // first kernel data access after the store — the kernel page-table
    // links then carried the user bit, and the kernel dereferenced its
    // own U/S-mapped pages. The old CPUID bug (G1: EDX[20] read instead
    // of EBX[20]) meant the arm path had never executed, which is why
    // the fault was invisible. SMAP is armed later, in cpu::smap_report()
    // (P0-U5, 2026-12-04), once the links are supervisor-only; that
    // function also prints the REAL armed state (CPUID capability +
    // live CR4) on every boot, so a silently-off SMAP cannot pass again.

    // Set up the IDT, TSS, GDT (user + TSS entries) and the syscall MSRs.
    trap::init();
    trap::init_syscall();

    println!("arch: Architecture initialization [DONE]");
}
/// Collected into `arch::arch_floor` (INV-ARCH-MOD-4): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub fn enable_interrupts() {
    crate::arch::arch_floor::x86_64::root::enable_interrupts()
}

/// Get current CPU number.
///
/// Read from the GS-based per-CPU area (kernel GS base = &PerCpu[cpu],
/// established by smp::init before any code that can call this; APs get
/// theirs from the trampoline before executing any Rust).
pub fn cpu_id() -> u64 {
    smp::gs_cpu_id()
}
