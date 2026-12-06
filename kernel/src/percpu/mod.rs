//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Per-CPU access: the two legal forms (INV-PCPU-1).
//!
//! On x86_64 every per-CPU datum is a static array `[T; MAX_CPUS]`
//! indexed by the CPU number, and the CPU number is one instruction
//! (`mov %gs:0`, `arch::cpu_id()`). Reaching the element is a second
//! instruction. In preemptible task context an interrupt between the
//! two can schedule the task out, and the global run queue resumes it
//! on a different CPU (measured: 67.7% of switch-ins — 37592 of 55520
//! in one traced boot). The second instruction then uses the OLD CPU's
//! index on the new CPU: wrong `current`, a wrong CPU's preempt count
//! zeroed, softirq pending bits raised on the wrong CPU, a tasklet
//! queued on a vec nobody drains. The current/preempt-count round
//! (INV-ARCH-SMP-27/28) fixed those two words; this module gives every
//! OTHER per-CPU array the same guarantee through an aggregated
//! interface instead of per-site locking.
//!
//! The two forms are exactly the two the reference kernel has:
//!
//! **Form (1) — the scoped CPU pin** (the reference's `local_lock` /
//! `get_cpu()`..`put_cpu()`): creating the guard disables preemption,
//! dropping it re-enables. While the guard is alive the CPU number
//! cannot go stale (the preempt count is nonzero, so `schedule()`
//! refuses), and Rust ownership scopes the disabled window — an early
//! return cannot leak the count the way a manual
//! disable/enable pair can. [`CpuPinIrqSave`] additionally saves and
//! disables interrupts (the reference's `local_lock_irqsave()`) for
//! data this CPU's interrupt handlers also touch. The
//! [`CpuPin::elem`] accessors tie this CPU's element to the guard's
//! lifetime. A pin must never be held across a sleeping operation
//! (INV-PCPU-3) — the reference's local_lock discipline: fast path
//! under the pin, slow path outside.
//!
//! **Form (2) — single-instruction words** (the reference's
//! `this_cpu_*()`): word-sized state on hot paths lives in the
//! per-CPU area the GS base points at (`PerCpu`, arch/x86_64/smp.rs)
//! and is reached by one `%gs:`-relative instruction. [`CpuWord`]
//! exposes that storage through a token whose declaration and call
//! sites look the same on every architecture: on x86_64 the token
//! addresses the per-CPU area, on riscv64/aarch64 it falls back to an
//! array element under a pin. Correctness never DEPENDS on form (2) —
//! form (1) already fixes every site; form (2) is the measured
//! optimization for the words the whole machine touches.
//!
//! # The rule (INV-PCPU-1)
//!
//! A CPU number read in preemptible context may not index a per-CPU
//! array. Reach this CPU's element either under a pin
//! ([`pin`] / [`pin_irqsave`] + [`CpuPin::elem`]) or through a
//! [`CpuWord`]. scripts/percpu_gate.py keeps the property after this
//! round: it fails when `cpu_id()` indexes a per-CPU array outside the
//! allowlist of provably non-preemptible files.
//!
//! # Invariants
//!
//! - **INV-PCPU-1**: a per-CPU access names its CPU and uses the name
//!   in one atomic step with respect to preemption — either the pin
//!   holds preemption off across both instructions (form 1), or the
//!   access is one `%gs:`-addressed instruction (form 2, x86_64).
//! - **INV-PCPU-2**: a pin's `cpu()` value is the executing CPU for
//!   the guard's whole lifetime (preemption is disabled from before
//!   the read until after the `Drop`); the guards are `!Send` (a
//!   pinned identity cannot cross to another thread) and
//!   `#[must_use]` (a dropped-on-creation pin disables nothing).
//!   Nesting pins on an already non-preemptible context (hardirq,
//!   softirq, IRQs-off spinlock section, an outer pin) is harmless —
//!   the counts nest.
//! - **INV-PCPU-3**: a pin is not held across anything that can sleep
//!   (allocation slow paths, sleeping locks, I/O waits). The count is
//!   nonzero across the sleep, which makes the sleeping task
//!   unpreemptible and monopolizes a CPU — the reference's
//!   might_sleep() BUG class. Fast path under the pin, slow path
//!   outside.
//! - **INV-PCPU-4**: a [`CpuWord`]'s x86_64 storage is a field of
//!   `PerCpu` at its `WORD_*` offset, asserted by
//!   `offset_of!` in arch/x86_64/smp.rs; every this-CPU access is one
//!   `%gs:`-relative instruction (the lock forms do not claim
//!   `preserves_flags`); remote CPUs read the same storage through
//!   `PerCpu` by CPU number.
//!
//! # Raw edges
//!
//! This module is `#![forbid(unsafe_code)]`. The raw pointer
//! arithmetic for `static mut` per-CPU arrays lives in the audited
//! `percpu/unsafe.rs` (declared OUTSIDE the tree as
//! `crate::percpu_edges` — the syscall/unsafe.rs sibling convention),
//! and the form-2 `%gs:` asm lives in the arch floor
//! (`arch::arch_floor::x86_64::smp`), next to the preempt-count
//! accessors of INV-ARCH-SMP-28.
#![forbid(unsafe_code)]

use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::config::MAX_CPUS;

// ============================================================================
// Form (1): the scoped CPU pin — the reference's local_lock / get_cpu
// ============================================================================

/// A preemption-disabled pin on the current CPU (the reference's
/// `local_lock`, or `get_cpu()`..`put_cpu()` as a scoped guard).
///
/// Creating one adds the PREEMPT offset to this CPU's preempt count
/// and reads the CPU number AFTER that — the two-step read that makes
/// a bare `cpu_id()` + array index unsound in preemptible context is
/// collapsed into a stable identity for the guard's lifetime
/// (INV-PCPU-2). `Drop` subtracts the offset.
///
/// `!Send`/`!Sync` on purpose: the pinned identity belongs to the
/// thread that took it. `#[must_use]`: a pin dropped without use
/// still paid the count round-trip; the lint names the pointless one.
#[must_use = "a CPU pin dropped immediately disables preemption for nothing; bind it and use .elem()"]
pub struct CpuPin {
    cpu: usize,
    _nosend: PhantomData<*mut ()>,
}

/// An IRQ-saving pin on the current CPU (the reference's
/// `local_lock_irqsave()`): saves the interrupt state, disables
/// interrupts AND preemption, restores both on drop. Use it for
/// per-CPU data this CPU's interrupt handlers also touch — the pin
/// must keep a tick's `SOFTIRQ_PENDING.fetch_or` from interleaving
/// with the task-context reader, and so on.
#[must_use = "an irqsave CPU pin dropped immediately restores nothing that was saved"]
pub struct CpuPinIrqSave {
    cpu: usize,
    flags: bool,
    _nosend: PhantomData<*mut ()>,
}

/// Pin the current CPU against preemption (the reference's
/// `get_cpu()`): preemption is disabled from here until the returned
/// guard drops, and the guard's `cpu()` / `elem()` name THIS CPU for
/// that whole window. Nesting is harmless (contexts that are already
/// non-preemptible just bump and drop the count). Do not sleep under
/// it (INV-PCPU-3).
#[inline]
pub fn pin() -> CpuPin {
    crate::interrupt::preempt::preempt_disable();
    let cpu = crate::arch::cpu_id() as usize;
    CpuPin {
        cpu,
        _nosend: PhantomData,
    }
}

/// Pin the current CPU against preemption AND interrupts, saving the
/// interrupt state (the reference's `local_lock_irqsave()`). Restores
/// the saved state on drop.
#[inline]
pub fn pin_irqsave() -> CpuPinIrqSave {
    let flags = crate::arch::cpu::save_and_disable_irq();
    crate::interrupt::preempt::preempt_disable();
    let cpu = crate::arch::cpu_id() as usize;
    CpuPinIrqSave {
        cpu,
        flags,
        _nosend: PhantomData,
    }
}

impl CpuPin {
    /// The pinned CPU number. Stable for the guard's lifetime
    /// (INV-PCPU-2): preemption is disabled, so no context switch can
    /// move this task between the read above and any use of this
    /// value.
    #[inline]
    pub fn cpu(&self) -> usize {
        self.cpu
    }

    /// This CPU's element of a per-CPU array, tied to the guard's
    /// lifetime (the reference's `this_cpu_ptr(pcp)`; on x86_64 the
    /// plain-`static` array keeps its rows reachable by number for
    /// remote readers, and the GUARD is what makes this-CPU indexing
    /// sound). Bounds-checked by the type: the array is
    /// `[T; MAX_CPUS]`, and an out-of-range CPU number at pin time is
    /// a boot configuration error — it panics here (the existing
    /// survive-and-report stance inverts for a wrong identity: there
    /// is no correct "other" element to fall back to).
    #[inline]
    pub fn elem<'a, T>(&self, arr: &'a [T; MAX_CPUS]) -> &'a T {
        &arr[self.cpu]
    }

    /// This CPU's element of a per-CPU array the caller already owns a
    /// `&mut` view of (bring-up code, local scratch). For `static
    /// mut` arrays use the audited raw edge
    /// (`crate::percpu_edges::elem_raw`) with `self.cpu()` instead of
    /// inventing a `&mut` to a static.
    #[inline]
    pub fn elem_mut<'a, T>(&self, arr: &'a mut [T; MAX_CPUS]) -> &'a mut T {
        &mut arr[self.cpu]
    }

    /// Run `f` with the pin (closure form of the guard — convenient
    /// where the body fits an expression; the guard form is preferred
    /// because it keeps the window visible in the source).
    #[inline]
    pub fn with<R>(f: impl FnOnce(&CpuPin) -> R) -> R {
        let pin = pin();
        f(&pin)
    }
}

impl Drop for CpuPin {
    #[inline]
    fn drop(&mut self) {
        crate::interrupt::preempt::preempt_enable();
    }
}

impl CpuPinIrqSave {
    /// The pinned CPU number (see [`CpuPin::cpu`]).
    #[inline]
    pub fn cpu(&self) -> usize {
        self.cpu
    }

    /// This CPU's element of a per-CPU array (see [`CpuPin::elem`]).
    #[inline]
    pub fn elem<'a, T>(&self, arr: &'a [T; MAX_CPUS]) -> &'a T {
        &arr[self.cpu]
    }

    /// This CPU's element of a per-CPU array the caller owns a `&mut`
    /// view of (see [`CpuPin::elem_mut`]).
    #[inline]
    pub fn elem_mut<'a, T>(&self, arr: &'a mut [T; MAX_CPUS]) -> &'a mut T {
        &mut arr[self.cpu]
    }

    /// Run `f` with the irqsave pin (closure form).
    #[inline]
    pub fn with<R>(f: impl FnOnce(&CpuPinIrqSave) -> R) -> R {
        let pin = pin_irqsave();
        f(&pin)
    }
}

impl Drop for CpuPinIrqSave {
    #[inline]
    fn drop(&mut self) {
        crate::interrupt::preempt::preempt_enable();
        crate::arch::cpu::restore_irq(self.flags);
    }
}

// ============================================================================
// Form (2): single-instruction words — the reference's this_cpu_*
// ============================================================================

// The PerCpu-area offsets of the words that took form (2) (x86_64).
// The constants exist on every architecture so that a token's
// declaration — and every call site — looks the same on all of them;
// on non-x86 arches the values are placeholders (the storage rides
// inline in the token instead). The x86_64 values are pinned to the
// `PerCpu` layout by the `offset_of!` asserts in arch/x86_64/smp.rs
// (INV-PCPU-4).
/// `PerCpu.need_resched` — this CPU's reschedule flag
/// (`NEED_RESCHED`, the reference's a per-cpu bit the whole machine
/// touches: wake paths set it, every preempt-enable and irq-enable
/// path tests it, the tick sets it from hardirq).
#[cfg(feature = "x86_64")]
pub const WORD_NEED_RESCHED: usize = crate::arch::x86_64::smp::PC_NEED_RESCHED;
/// `PerCpu.softirq_pending` — this CPU's pending softirq bitmask
/// (`SOFTIRQ_PENDING`; raised from every device IRQ and the tick,
/// snapshotted at every irq-exit).
#[cfg(feature = "x86_64")]
pub const WORD_SOFTIRQ_PENDING: usize = crate::arch::x86_64::smp::PC_SOFTIRQ_PENDING;
/// `PerCpu.rcu_dynticks` — this CPU's context-tracking counter
/// (`RCU_DYNTICKS`; the RCU watching bit lives in it).
#[cfg(feature = "x86_64")]
pub const WORD_RCU_DYNTICKS: usize = crate::arch::x86_64::smp::PC_RCU_DYNTICKS;
/// Placeholder offsets (unused storage-wise) on non-x86 arches.
#[cfg(not(feature = "x86_64"))]
pub const WORD_NEED_RESCHED: usize = 0;
#[cfg(not(feature = "x86_64"))]
pub const WORD_SOFTIRQ_PENDING: usize = 0;
#[cfg(not(feature = "x86_64"))]
pub const WORD_RCU_DYNTICKS: usize = 0;

/// One 32-bit word of this CPU's state, in the reference's
/// `this_cpu_*()` shape (INV-PCPU-4).
///
/// On x86_64 the storage is a field of the per-CPU area (`PerCpu` at
/// `OFF`) and every this-CPU method is ONE `%gs:[OFF]`-addressed
/// instruction: load/store are plain `mov`, `or`/`and` are `lock`
/// RMWs, `xchg` is the exchange. The token itself is a ZST — the
/// offset is the type.
///
/// On riscv64/aarch64 the token owns a plain
/// `[AtomicU32; MAX_CPUS]` and each this-CPU method takes a pin
/// (form 1) around the index — two or three instructions instead of
/// one, same semantics.
///
/// Remote readers use [`CpuWord::load_of`] / [`CpuWord::store_of`]
/// (the reference's `per_cpu(pcp, cpu)`), which on x86_64 index the
/// same `PerCpu` storage by number.
///
/// Declaration shape (identical on every architecture):
///
/// ```ignore
/// static NEED_RESCHED: CpuWord<WORD_NEED_RESCHED> = CpuWord::new();
/// ```
pub struct CpuWord<const OFF: usize, const INIT: u32 = 0> {
    /// x86_64: the storage lives in `PerCpu`; the token carries
    /// nothing.
    #[cfg(feature = "x86_64")]
    _priv: (),
    /// Other arches: the token owns the per-CPU array (form 1 under
    /// the hood).
    #[cfg(not(feature = "x86_64"))]
    cells: [AtomicU32; MAX_CPUS],
}

// No unsafe impl needed on either shape: the x86_64 token is a ZST over
// `()` (auto Send+Sync — all state lives in the per-CPU area, addressed
// per access through %gs or by explicit CPU number), and the generic
// token's only field is an `[AtomicU32; MAX_CPUS]` (native Sync; every
// access is an atomic op on one row).

impl<const OFF: usize, const INIT: u32> CpuWord<OFF, INIT> {
    /// Const constructor (see the declaration shape above). The initial
    /// value of every CPU's row is the token's `INIT` parameter (0 for
    /// plain flag words; the RCU dynticks token carries its watching
    /// bit). On x86_64 the value lives in `PerCpu::new()` — the ZST
    /// carries the offset only.
    #[inline]
    pub const fn new() -> Self {
        #[cfg(feature = "x86_64")]
        {
            CpuWord { _priv: () }
        }
        #[cfg(not(feature = "x86_64"))]
        {
            CpuWord {
                cells: [const { AtomicU32::new(INIT) }; MAX_CPUS],
            }
        }
    }

    /// This CPU's word (the reference's `this_cpu_read(pcp)`).
    #[inline]
    pub fn load(&self) -> u32 {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_load(OFF)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].load(Ordering::Acquire)
        }
    }

    /// Overwrite this CPU's word (the reference's `this_cpu_write()`).
    #[inline]
    pub fn store(&self, v: u32) {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_store(OFF, v)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].store(v, Ordering::Release)
        }
    }

    /// Set bits in this CPU's word (the reference's `this_cpu_or()`;
    /// x86_64: one `lock or`).
    #[inline]
    pub fn or(&self, mask: u32) {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_or(OFF, mask)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].fetch_or(mask, Ordering::AcqRel);
        }
    }

    /// Clear bits in this CPU's word (the reference's
    /// `this_cpu_and()`; x86_64: one `lock and`).
    #[inline]
    pub fn and(&self, mask: u32) {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_and(OFF, mask)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].fetch_and(mask, Ordering::AcqRel);
        }
    }

    /// Add to this CPU's word, returning the old value (the reference's
    /// `this_cpu_add_return()`; x86_64: one `lock xadd`).
    #[inline]
    pub fn fetch_add(&self, v: u32) -> u32 {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_fetch_add(OFF, v)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].fetch_add(v, Ordering::AcqRel)
        }
    }

    /// Exchange this CPU's word, returning the old value (the
    /// reference's `this_cpu_xchg()`; x86_64: one `xchg`).
    #[inline]
    pub fn xchg(&self, v: u32) -> u32 {
        #[cfg(feature = "x86_64")]
        {
            crate::arch::arch_floor::x86_64::smp::this_cpu_word_xchg(OFF, v)
        }
        #[cfg(not(feature = "x86_64"))]
        {
            let p = pin();
            self.cells[p.cpu()].swap(v, Ordering::AcqRel)
        }
    }

    /// ANOTHER CPU's word (the reference's `per_cpu(pcp, cpu)` — a
    /// remote read of shared storage; Relaxed sample semantics on the
    /// generic path, plain load on x86_64's TSO). Returns 0 for an
    /// out-of-range CPU, the per-CPU banks' survive-and-report stance.
    #[inline]
    pub fn load_of(&self, cpu: usize) -> u32 {
        #[cfg(feature = "x86_64")]
        {
            if cpu < MAX_CPUS {
                crate::arch::x86_64::smp::per_cpu_word(OFF, cpu)
            } else {
                0
            }
        }
        #[cfg(not(feature = "x86_64"))]
        {
            if cpu < MAX_CPUS {
                self.cells[cpu].load(Ordering::Relaxed)
            } else {
                0
            }
        }
    }

    /// Overwrite ANOTHER CPU's word (`per_cpu(pcp, cpu) = v`); used by
    /// bring-up and resched-IPI paths that genuinely target a chosen
    /// CPU. Out-of-range CPU: ignored.
    #[inline]
    pub fn store_of(&self, cpu: usize, v: u32) {
        #[cfg(feature = "x86_64")]
        {
            if cpu < MAX_CPUS {
                crate::arch::x86_64::smp::per_cpu_word_store(OFF, cpu, v)
            }
        }
        #[cfg(not(feature = "x86_64"))]
        {
            if cpu < MAX_CPUS {
                self.cells[cpu].store(v, Ordering::Release)
            }
        }
    }
}

impl<const OFF: usize, const INIT: u32> Default for CpuWord<OFF, INIT> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}
