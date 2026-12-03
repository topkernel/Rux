//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Architecture-specific code
//!
//! # Architecture interface layer
//!
//! Code outside `arch/` must depend only on `crate::arch::<item>` — never on
//! a concrete backend (`crate::arch::...`). The backend is selected
//! by cargo feature; this module re-exports the backend's module tree so the
//! interface is a path-compatible set of items:
//!
//! - `arch::{uaccess, mm, cpu, pt_regs, smp, thread, trap, boot, ipi,
//!   context, process}` — per-arch implementations of the same surface
//! - `arch::{arch_init, init, enable_interrupts, cpu_id, context_switch}` —
//!   top-level entry points
//!
//! A new backend implements the same module tree with matching signatures;
//! adding a symbol to the interface requires both backends to provide it.

// ---------------------------------------------------------------------------
// Backends
// ---------------------------------------------------------------------------

#[cfg(feature = "riscv64")]
pub mod riscv64;

#[cfg(feature = "x86_64")]
pub mod x86_64;

// aarch64 backend: under bring-up — see docs/development/aarch64-port-plan.md
// (the living spine of the port; stage gates and the interface contract).
#[cfg(feature = "aarch64")]
pub mod aarch64;

// ---------------------------------------------------------------------------
// Interface: re-export the active backend's surface
// ---------------------------------------------------------------------------

/// Safe typed user-memory entries over the active backend's uaccess
/// mechanics (see `uaccess_safe.rs`): the only user-copy surface the
/// `#![forbid(unsafe_code)]` service files are allowed to call.
pub mod uaccess_safe;

// The arch unsafe floor: every unsafe site of this subsystem lives in this
// one file (merged edges + collected scatter); all other arch files are
// `#![forbid(unsafe_code)]`-enforced. See the file head for the map.
// (The module is spelled `arch_floor`; the file it maps to is unsafe.rs —
// the unsafe keyword itself may not appear in this non-exempt file.)
#[path = "unsafe.rs"]
pub mod arch_floor;

#[cfg(feature = "riscv64")]
pub use riscv64::{
    arch_init, cpu_id, enable_interrupts, init, boot, context, cpu, ipi, mm, process, pt_regs,
    smp, thread, trap, uaccess,
};

#[cfg(feature = "x86_64")]
pub use x86_64::{
    arch_init, cpu_id, enable_interrupts, init, boot, context, cpu, ipi, mm, process, pt_regs,
    smp, thread, trap, uaccess,
};

#[cfg(feature = "aarch64")]
pub use aarch64::{
    arch_init, cpu_id, enable_interrupts, init, boot, context, cpu, ipi, mm, process, pt_regs,
    smp, thread, trap, uaccess,
};

/// Direct switch of context (see backend `context` module for the exact
/// semantics; both backends expose `context_switch` with the same signature).
#[cfg(feature = "riscv64")]
pub use riscv64::context::context_switch;

#[cfg(feature = "x86_64")]
pub use x86_64::context::context_switch;

#[cfg(feature = "aarch64")]
pub use aarch64::context::context_switch;

/// The prev task of THIS cpu's most recent context switch (the per-CPU
/// slot `context_switch` publishes for ret_from_fork's schedule_tail).
///
/// Wedge-hunt (p4_fork_exec): the `__schedule` tail after
/// `context_switch` runs in the INCOMING task's resumed frame, where the
/// `prev` local is that frame's OWN binding from its last suspension —
/// NOT the prev of the switch that just completed. The only source of
/// the real prev after the asm switch is this slot; the tail's
/// terminal-switch retire must read it here (schedule_tail already
/// consumes the same slot for the newborn resume path).
#[cfg(feature = "riscv64")]
pub fn sched_switch_prev_task() -> *mut crate::process::task::Task {
    crate::arch::riscv64::context::get_prev_task()
}

#[cfg(feature = "x86_64")]
pub fn sched_switch_prev_task() -> *mut crate::process::task::Task {
    crate::arch::x86_64::context::get_prev_task()
}

#[cfg(feature = "aarch64")]
pub fn sched_switch_prev_task() -> *mut crate::process::task::Task {
    crate::arch::aarch64::context::get_prev_task()
}

/// do_softirq_own_stack hook: x86_64 runs __do_softirq on the per-CPU 16
/// KiB hardirq stack (the reference's CONFIG_SOFTIRQ_ON_OWN_STACK); the
/// other arches run it on the current stack (the reference's
/// generic-arch behavior — their IRQ entry never switches stacks).
#[cfg(feature = "x86_64")]
pub fn do_softirq_own_stack() -> bool {
    crate::arch::x86_64::trap::do_softirq_own_stack()
}

#[cfg(not(feature = "x86_64"))]
pub fn do_softirq_own_stack() -> bool {
    crate::interrupt::softirq::__do_softirq()
}

/// Is this CPU currently executing on its hardirq stack?  x86_64 reads the
/// per-CPU inuse flag; the other arches never switch stacks, so false.
#[cfg(feature = "x86_64")]
pub fn hardirq_stack_in_use() -> bool {
    crate::arch::x86_64::trap::hardirq_stack_in_use()
}

#[cfg(not(feature = "x86_64"))]
pub fn hardirq_stack_in_use() -> bool {
    false
}

/// MPK (pkey) guard shim: the real implementation is x86_64-only; the
/// other arches get always-off stubs so generic code (safety/dma.rs)
/// compiles unchanged.
#[cfg(feature = "x86_64")]
pub use crate::arch::x86_64::mpk;
#[cfg(not(feature = "x86_64"))]
pub mod mpk {
    #[inline]
    pub fn guard_on() -> bool {
        false
    }
    #[inline]
    pub fn zone_open() -> u32 {
        0
    }
    #[inline]
    pub fn zone_close(_prev: u32) {}
    pub fn tag_kernel_pages(_va: usize, _len: usize) -> usize {
        0
    }
    pub fn untag_kernel_pages(_va: usize, _len: usize) -> usize {
        0
    }
    pub fn guard_arm() -> bool {
        false
    }
    pub fn switch_rearm() {}
}
