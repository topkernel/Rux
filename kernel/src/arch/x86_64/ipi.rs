//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 IPIs over the local APIC: dedicated vectors per IPI type
//! (instead of the riscv64 twin's bitmap multiplexer — the x86 IDT has
//! plenty of vectors and skipping the pending-bit handshake halves the
//! delivery latency), plus the CSD (call-single-data) queue machinery
//! for `smp_call_function` and the TLB shootdown.
//!
//! IPI types and vectors:
//! - RESCHEDULE (0xE2): set need_resched on the target
//! - CALL_FUNCTION (0xE1): drain the CSD queue on the target
//! - TLB_FLUSH (0xE3): full non-global flush (CR3 reload) on the target
//! - STOP (0xE4): halt the target permanently (panic path)
//! - IRQ_WORK (0xE5): reserved (no users yet)


// The unsafe floor for this file lives in kernel/src/arch/unsafe.rs
// (named INV-contracted operations); this file is compiler-enforced safe.
#![forbid(unsafe_code)]

use crate::list::ListHead;
use crate::sync::spinlock::Spinlock;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::config::MAX_CPUS;

// ============================================================================
// Vectors (IDT stubs registered by trap.rs; LOCAL_TIMER=0xE0 is the
// APIC driver's)
// ============================================================================

pub const VECTOR_CALL_FUNCTION: u64 = 0xE1;
pub const VECTOR_RESCHEDULE: u64 = 0xE2;
pub const VECTOR_TLB_FLUSH: u64 = 0xE3;
pub const VECTOR_STOP: u64 = 0xE4;
pub const VECTOR_IRQ_WORK: u64 = 0xE5;
pub const VECTOR_APIC_ERROR: u64 = 0xE6;

pub const IPI_FIRST: u64 = VECTOR_CALL_FUNCTION;
pub const IPI_LAST: u64 = VECTOR_APIC_ERROR;

// ============================================================================
// IPI types (interface parity with the riscv64 twin)
// ============================================================================

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum IpiType {
    Reschedule,
    CallFunction,
    Stop,
    IrqWork,
    TlbFlush,
}

impl IpiType {
    pub(crate) fn vector(self) -> u64 {
        match self {
            IpiType::Reschedule => VECTOR_RESCHEDULE,
            IpiType::CallFunction => VECTOR_CALL_FUNCTION,
            IpiType::Stop => VECTOR_STOP,
            IpiType::IrqWork => VECTOR_IRQ_WORK,
            IpiType::TlbFlush => VECTOR_TLB_FLUSH,
        }
    }
}

// ============================================================================
// Send
// ============================================================================

/// Send an IPI of the given type to the target CPU.  Safe to call from
/// any context; no-op when the target is offline or the APIC is down.
pub fn send_ipi_type(target: usize, ipi_type: IpiType) {
    if target >= MAX_CPUS {
        return;
    }
    let lapic = crate::drivers::intc::apic::lapic_id(target);
    if lapic == u32::MAX {
        return;
    }
    // OH boot lane 2026-11-12: TlbFlush send counter — the shootdown
    // volume the mm_cpumask filter exists to shrink, finally countable
    // from /proc/interrupts (user mandate: if it affects performance,
    // measure it).
    if matches!(ipi_type, IpiType::TlbFlush) {
        TLB_IPI_SENT.fetch_add(1, Ordering::Relaxed);
    }
    crate::drivers::intc::apic::send_ipi(lapic, ipi_type.vector() as u8);
}

/// Total TLB-shootdown IPIs sent since boot (x86; one per IPI, any
/// path).  Exposed as the TLB row of /proc/interrupts.
pub static TLB_IPI_SENT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Send Reschedule IPI (interface parity with the twin).
pub fn send_reschedule_ipi(target_cpu: usize) {
    send_ipi_type(target_cpu, IpiType::Reschedule);
}

/// Broadcast a TLB-flush IPI to every OTHER started CPU.
///
/// The remote handler performs a full non-global flush (INVPCID
/// all-contexts with PCID on, CR3 reload otherwise), so there is no
/// per-page state to race with and nothing to coalesce.  Fire-and-forget:
/// the caller must have flushed its own TLB entry(ies) locally (the mm
/// callers pair this with invlpg/flush_tlb).
pub fn flush_tlb_others(_start: u64, _end: u64) {
    let me = crate::arch::cpu_id() as usize;
    for cpu in 0..MAX_CPUS {
        if cpu != me && crate::arch::smp::cpu_started(cpu) {
            send_ipi_type(cpu, IpiType::TlbFlush);
        }
    }
}

/// Mask-filtered TLB shootdown (Linux flush_tlb_mm shape, OH boot lane
/// 2026-11-12): IPI only the CPUs that have EVER loaded this mm's root
/// (`MmStruct::tlb_cpu_mask`, grow-only) instead of broadcasting to
/// every started CPU. The remote handler is unchanged (full non-global
/// flush), so semantics are identical to the broadcast minus the IPIs
/// to CPUs that cannot hold this mm's translations. A single-threaded
/// process munmapping on its only-ever CPU sends ZERO IPIs (the local
/// flush covers it); a 3-CPU thread group sends 2 instead of 7.
///
/// `mask` bits beyond MAX_CPUS are ignored (ANDed with started CPUs).
pub fn flush_tlb_others_mm(mask: u64, _start: u64, _end: u64) {
    let me = crate::arch::cpu_id() as usize;
    // CPUs not started can neither hold entries nor receive IPIs.
    let mut targets = mask & started_cpu_mask();
    if targets & !(1u64 << me) == 0 {
        // Self/nothing — the caller's local flush covers this CPU.
        return;
    }
    while targets != 0 {
        let cpu = targets.trailing_zeros() as usize;
        targets &= targets - 1;
        if cpu < MAX_CPUS && cpu != me {
            send_ipi_type(cpu, IpiType::TlbFlush);
        }
    }
}

/// Bitmask of started CPUs (bit i set = CPU i started).
pub(crate) fn started_cpu_mask() -> u64 {
    let mut mask = 0u64;
    for cpu in 0..MAX_CPUS.min(64) {
        if crate::arch::smp::cpu_started(cpu) {
            mask |= 1u64 << cpu;
        }
    }
    mask
}

// ============================================================================
// TLB-flush epoch (fork-frag lane, 2026-11-17)
// ============================================================================

/// Per-CPU count of COMPLETED TLB-flush IPIs (incremented at the END of
/// the VECTOR_TLB_FLUSH handler, after the full non-global flush).
///
/// This is the ack side of the deferred page-table-free protocol
/// (mmu_init::pt_pending_*): `flush_tlb_others_mm` is fire-and-forget,
/// so "IPIs sent" does not mean "remote caches invalidated". A CPU whose
/// epoch advanced past a recorded snapshot has, at some point after that
/// snapshot, executed a full non-global flush on this address space's
/// behalf — its stale paging-structure-cache entries for ANY mm are
/// therefore gone. Combined with queueing the free only AFTER the PMD
/// entry was cleared, an epoch advance proves no hardware walk on that
/// CPU can still reach the freed leaf table.
pub static TLB_FLUSH_EPOCH: [AtomicU64; MAX_CPUS] =
    [const { AtomicU64::new(0) }; MAX_CPUS];

/// Snapshot of the current epoch of every CPU (taken before/while
/// queueing a deferred table free).
pub fn tlb_epoch_snapshot() -> [u64; MAX_CPUS] {
    let mut snaps = [0u64; MAX_CPUS];
    for cpu in 0..MAX_CPUS {
        snaps[cpu] = TLB_FLUSH_EPOCH[cpu].load(Ordering::Acquire);
    }
    snaps
}

/// The remote-CPU set a deferred table free must wait on: every started
/// CPU in `mask` except `self` (the queueing CPU flushes locally before
/// the munmap syscall returns — see the protocol comment in
/// mmu_init::unmap-emptied-table free path).
pub fn tlb_remote_targets(mask: u64) -> u64 {
    let me = crate::arch::cpu_id() as usize;
    mask & started_cpu_mask() & !(1u64 << me)
}

/// True when every target CPU in `targets` has completed a full TLB
/// flush after `snaps` was taken.
pub fn tlb_epochs_advanced(targets: u64, snaps: &[u64; MAX_CPUS]) -> bool {
    let mut t = targets;
    while t != 0 {
        let cpu = t.trailing_zeros() as usize;
        t &= t - 1;
        if cpu >= MAX_CPUS {
            continue;
        }
        if TLB_FLUSH_EPOCH[cpu].load(Ordering::Acquire) <= snaps[cpu] {
            return false;
        }
    }
    true
}

// ============================================================================
// Receive / dispatch (called from trap.rs with the IPI vector)
// ============================================================================
/// Dispatch a received IPI vector.  Called from interrupt context.
///
/// Collected into `arch::arch_floor` (INV-ARCH-IPI-24): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
/// The panic-path Stop IPI parks the cpu forever; BEFORE parking, the
/// interrupted context is snapshotted here (indexed by cpu) so the frozen
/// machine stays diagnosable — the reference's nmi_shootdown saves each
/// cpu's processor state before stop; without it the Stop IPI destroys
/// the only evidence of what the stopped cpu was doing (every
/// panic-freeze capture used to show only the park loop).
#[repr(C)]
pub struct StopCpuState {
    pub saved: AtomicU64,
    pub rip: AtomicU64,
    pub rsp: AtomicU64,
    pub rbp: AtomicU64,
    pub rflags: AtomicU64,
    pub cs: AtomicU64,
    pub ss: AtomicU64,
    pub gpr: [AtomicU64; 14], // rax rbx rcx rdx rsi rdi rbp r8..r15
    pub cr3: AtomicU64,
}

pub static STOP_CPU_STATE: [StopCpuState; MAX_CPUS] = [const {
    StopCpuState {
        saved: AtomicU64::new(0),
        rip: AtomicU64::new(0),
        rsp: AtomicU64::new(0),
        rbp: AtomicU64::new(0),
        rflags: AtomicU64::new(0),
        cs: AtomicU64::new(0),
        ss: AtomicU64::new(0),
        gpr: [const { AtomicU64::new(0) }; 14],
        cr3: AtomicU64::new(0),
    }
}; MAX_CPUS];

/// SAFETY: the Stop arm runs on the target cpu with the live interrupted
/// frame; the slot is this cpu's alone (indexed by cpu_id) — single
/// writer, Relaxed stores suffice.
pub fn stop_cpu_state_capture(regs: &crate::arch::pt_regs::PtRegs, cpu: usize) {
    if cpu >= MAX_CPUS {
        return;
    }
    let slot = &STOP_CPU_STATE[cpu];
    slot.gpr[0].store(regs.rax, Ordering::Relaxed);
    slot.gpr[1].store(regs.rbx, Ordering::Relaxed);
    slot.gpr[2].store(regs.rcx, Ordering::Relaxed);
    slot.gpr[3].store(regs.rdx, Ordering::Relaxed);
    slot.gpr[4].store(regs.rsi, Ordering::Relaxed);
    slot.gpr[5].store(regs.rdi, Ordering::Relaxed);
    slot.gpr[6].store(regs.rbp, Ordering::Relaxed);
    slot.gpr[7].store(regs.r8, Ordering::Relaxed);
    slot.gpr[8].store(regs.r9, Ordering::Relaxed);
    slot.gpr[9].store(regs.r10, Ordering::Relaxed);
    slot.gpr[10].store(regs.r11, Ordering::Relaxed);
    slot.gpr[11].store(regs.r12, Ordering::Relaxed);
    slot.gpr[12].store(regs.r13, Ordering::Relaxed);
    slot.gpr[13].store(regs.r15, Ordering::Relaxed);
    slot.rip.store(regs.rip, Ordering::Relaxed);
    slot.rsp.store(regs.rsp, Ordering::Relaxed);
    slot.rbp.store(regs.rbp, Ordering::Relaxed);
    slot.rflags.store(regs.rflags, Ordering::Relaxed);
    slot.cs.store(regs.cs, Ordering::Relaxed);
    slot.ss.store(regs.ss, Ordering::Relaxed);
    slot.cr3.store(crate::arch::cpu::read_cr3(), Ordering::Relaxed);
    slot.saved.store(1, Ordering::Release);
}

pub 
fn handle_ipi_vector(vector: u64, regs: &crate::arch::pt_regs::PtRegs) {


                                                                       match vector {
                                                                           VECTOR_RESCHEDULE => {
                                                                               // Only set the flag.  Calling schedule() here (IRQs off)
                                                                               // could deadlock on the runqueue lock the same way the
                                                                               // riscv64 twin documents; the trap-exit path reschedules.
                                                                               crate::sched::set_need_resched();
                                                                           }
                                                                           VECTOR_CALL_FUNCTION => csd_flush_queue(),
                                                                           VECTOR_TLB_FLUSH => {
                                                                               // Full non-global flush of the CURRENT address space: no
                                                                               // kernel PTEs carry the GLOBAL bit, so this covers
                                                                               // everything the local invlpg/flush_tlb covered. With PCID
                                                                               // active the CR3 reload would only reach the CURRENT PCID's
                                                                               // entries, so the flush is INVPCID all-contexts (every PCID
                                                                               // on this CPU) — the shootdown callers invalidate mappings
                                                                               // that may be cached under any mm's PCID.
                                                                               if crate::arch::mm::asid::pcid_enabled() {
                                                                                   // SAFETY: type 3 ignores the descriptor content and is
                                                                                   // valid regardless of the current CR3.

                                                                                       crate::arch::x86_64::cpu::invpcid(
                                                                                           crate::arch::x86_64::cpu::INVPCID_ALL_NON_GLOBAL,
                                                                                           0,
                                                                                           0,
                                                                                       )
                                                                                   ;
                                                                               } else {
                                                                                   // SAFETY: reloading the current CR3 with PCID off.
                                                                                    crate::arch::cpu::write_cr3(crate::arch::cpu::read_cr3()) ;
                                                                               }
                                                                               // (fork-frag lane) Flush COMPLETED: publish the epoch advance
                                                                               // that releases deferred page-table frees waiting on this CPU
                                                                               // (see TLB_FLUSH_EPOCH above).
                                                                               let cpu = crate::arch::cpu_id() as usize;
                                                                               if cpu < MAX_CPUS {
                                                                                   TLB_FLUSH_EPOCH[cpu].fetch_add(1, Ordering::Release);
                                                                               }
                                                                           }
                                                                           VECTOR_STOP => {
                                                                               // The interrupted context was snapshotted
                                                                               // by stop_cpu_state_capture() before
                                                                               // handle_ipi_vector. Park forever.
                                                                               crate::arch::cpu::disable_irq();
                                                                               // HLT parks this CPU forever (panic path).
                                                                               crate::arch::cpu::wfi();
                                                                           },
                                                                           VECTOR_IRQ_WORK => {
                                                                               // The reference's IRQ-work vector; this tree
                                                                               // has no irq-work queue users yet.
                                                                           }
                                                                           VECTOR_APIC_ERROR => {
                                                                               // The reference's sysvec_error_interrupt:
                                                                               // the local APIC's ESR self-report (bad
                                                                               // ICR writes, illegal vectors). The body
                                                                               // lives with the other LVT programming.
                                                                               crate::drivers::intc::apic::esr_error_handler();
                                                                           }
                                                                           _ => {}
                                                                       }

}

// ============================================================================
// smp_call_function (CSD queues — port of the riscv64 twin)
// ============================================================================

/// Callback data for cross-CPU function calls.
///
/// Allocated on the caller's heap, linked into the target CPU's
/// callback queue, and completed via the `done` flag.
#[repr(C)]
pub struct CallSingleData {
    /// Callback function
    pub func: fn(*mut core::ffi::c_void),
    /// Opaque argument
    pub info: *mut core::ffi::c_void,
    /// Intrusive list link
    pub list: ListHead,
    /// Completion flag — set to true by target CPU after callback runs
    pub done: AtomicBool,
}

impl CallSingleData {
    pub const fn new() -> Self {
        Self {
            func: |_| {},
            info: core::ptr::null_mut(),
            list: ListHead::new(),
            done: AtomicBool::new(false),
        }
    }
}

/// Per-CPU callback queues. Each target CPU drains its own queue.
pub(crate) static mut CSD_QUEUES: [ListHead; MAX_CPUS] = {
    const INIT: ListHead = ListHead::new();
    [INIT; MAX_CPUS]
};

/// Per-CPU writer lock for CSD queue (protects list_add_tail).
pub(crate) static CSD_LOCKS: [Spinlock<()>; MAX_CPUS] = [const { Spinlock::new(()) }; MAX_CPUS];
/// Initialize CSD queues. Called once during boot.
///
/// Collected into `arch::arch_floor` (INV-ARCH-IPI-21): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub(crate) fn csd_init() {
    crate::arch::arch_floor::x86_64::ipi::csd_init()
}

/// Call a function on a remote CPU and wait for completion.
///
/// Safe to call under BKL. The caller must ensure `func` is safe to
/// execute on the target CPU with the given `info` argument.
pub fn smp_call_function(
    target: usize,
    func: fn(*mut core::ffi::c_void),
    info: *mut core::ffi::c_void,
) {
    if target >= MAX_CPUS {
        return;
    }

    let current_cpu = crate::arch::cpu_id() as usize;
    if target == current_cpu {
        // Local call — execute directly
        func(info);
        return;
    }

    let mut csd = Box::new(CallSingleData {
        func,
        info,
        list: ListHead::new(),
        done: AtomicBool::new(false),
    });

    csd_fire(target, &mut csd.list as *mut ListHead);

    // Wait for completion. Perf gate (2026-10-20): this used to be a
    // pure spin — and with no kernel preemption, a caller waiting on a
    // target CPU stuck in a long preempt-disabled section (e.g. fork's
    // COW page-table walk) monopolized ITS OWN CPU too, so one walk on
    // CPU-A plus one membarrier on CPU-B froze BOTH. Yielding here is
    // safe: the csd is Box-pinned (not stack), nothing holds the CSD
    // lock at this point, and the memory stays valid until done is
    // observed (sleeping tasks keep their frames; the Box frees below).
    while !csd.done.load(Ordering::Acquire) {
        crate::sched::cond_resched();
        core::hint::spin_loop();
    }

    // csd_flush_queue() has already run the callback, set done=true,
    // and detached the queue. The csd.list pointers may still reference
    // other nodes in the detached list, but ListHead has no Drop impl,
    // so dropping the Box simply deallocates the CallSingleData.
}
/// Enqueue a CSD on the target's queue and fire the CALL_FUNCTION IPI.
///
/// Collected into `arch::arch_floor` (INV-ARCH-IPI-20): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub(crate) fn csd_fire(target: usize, csd_list: *mut ListHead) {
    crate::arch::arch_floor::x86_64::ipi::csd_fire(target, csd_list)
}
/// Bounded diagnostic cross-CPU call — the frozen-CPU truth probe form
///
/// Collected into `arch::arch_floor` (INV-ARCH-IPI-19): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub fn smp_call_function_timeout( target: usize, func: fn(*mut core::ffi::c_void), info: *mut core::ffi::c_void, max_ms: u64, ) -> bool {
    crate::arch::arch_floor::x86_64::ipi::smp_call_function_timeout(target, func, info, max_ms)
}
/// Drain the per-CPU CSD queue (CALL_FUNCTION IPI handler).
///
/// Collected into `arch::arch_floor` (INV-ARCH-IPI-18): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub(crate) fn csd_flush_queue() {
    crate::arch::arch_floor::x86_64::ipi::csd_flush_queue()
}

// ============================================================================
// Initialization
// ============================================================================

/// Initialize IPI support (CSD queues; vectors are wired in trap.rs).
pub fn init() {
    csd_init();
}
