//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Audited unsafe edges of the per-CPU access interface.
//!
//! Declared OUTSIDE the `percpu` tree as `crate::percpu_edges` (the
//! syscall/unsafe.rs sibling convention) so that `kernel/src/percpu/`
//! stays `#![forbid(unsafe_code)]`. Every edge here serves INV-PCPU-1:
//! reaching this CPU's element of a per-CPU array.
//!
//! - INV-PCPU-E1: `elem_raw` — the row address of a per-CPU array
//!   given a CPU number. The caller supplies the CPU number from a
//!   pin (`CpuPin::cpu()`, INV-PCPU-2) or from a provably
//!   non-preemptible context; the edge only does the bounded pointer
//!   arithmetic (out-of-range panics, no silent wrap).

/// The row address of a per-CPU array for CPU `cpu`.
///
/// Callers pass `arr` as the array's base pointer (for a `static mut`
/// array, `core::ptr::addr_of_mut!(ARR)`) and the CPU number from a
/// pin or from a provably non-preemptible context (INV-PCPU-1). The
/// bound is checked here — an out-of-range CPU number is an identity
/// bug, not a fall-back-to-row-0 situation.
///
/// # Safety
///
/// `arr` must point to `[T; MAX_CPUS]` (a per-CPU array's base), and
/// the returned pointer must be dereferenced only under the
/// exclusivity the caller's context provides (pin, interrupt context,
/// or the owning subsystem's documented rules — e.g. INV-SCE-10 for
/// the scheduler slots).
#[inline]
pub(crate) unsafe fn elem_raw<T>(arr: *mut T, cpu: usize) -> *mut T {
    assert!(cpu < crate::config::MAX_CPUS, "percpu: cpu {} >= MAX_CPUS", cpu);
    unsafe { arr.add(cpu) }
}
