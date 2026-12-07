//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 SMP: per-CPU state (GS-based), AP bring-up through the real
//! mode trampoline at 0x8000 (SIPI), and boot-completion gating.
//!
//! ## GS discipline
//!
//! BOTH GS MSRs (IA32_GS_BASE and the IA32_KERNEL_GS_BASE shadow) carry
//! this CPU's [`PerCpu`] base, and they must always do: glibc keeps its
//! TLS on FS, so a NULL user GS was considered the correct ABI state —
//! but the trap/syscall entry paths pair SWAPGS on every user→kernel
//! transition (trap.S), and SWAPGS exchanges the two MSRs.  With the
//! shadow parked at 0, the kernel side of the first user-origin trap —
//! and of every trap after a kthread switch re-cleared the shadow —
//! ran with GS = 0: `%gs:PC_CPU_NUMBER` read the NULL page (the SeaBIOS
//! IVT word, cpu "0xff53"), `%gs:PC_KERNEL_STACK_TOP` handed out junk
//! stack tops, and the entry pushes landed wherever that junk pointed —
//! including the EARLY_TABLES static pool, whose first pages ARE the
//! live kernel root PDPT/PD.  Each push overwrote root page-table
//! entries (PDPT entry 510 = the kernel-text 1GB link) until instruction
//! fetch itself faulted → #DF cascade → machine freeze (par-forensics
//! lane, 2026-12-05: caught live with a gdbstub hardware watchpoint on
//! EARLY_TABLES[0]+4080; 7/8 CPUs captured in stub_14 with GS = 0, the
//! one healthy CPU carrying GS = its own PerCpu base).  With the shadow
//! carrying the kernel base, every SWAPGS — paired or mispaired — lands
//! GS back on the per-CPU area; the user continues to see the per-CPU
//! base as its GS exactly as before (glibc uses FS).
//!
//! ## AP bring-up (per CPU)
//!
//! 1. BSP parses the ACPI MADT (apic driver) and numbers CPUs, BSP=0.
//! 2. BSP copies the trampoline blob to 0x8000, builds trampoline page
//!    tables at 0x9000-0xBFFF (identity low 1GB + kernel upper half)
//!    and pokes the data block (stack, GS base, kernel entry).
//! 3. INIT-SIPI-SIPI through the local APIC ICR.
//! 4. The AP walks real mode → 32-bit → 64-bit on the trampoline tables,
//!    loads its GS base, publishes TRAMP_ACK (the cpu value it consumed —
//!    the BSP waits on this before the next iteration, so the shared
//!    scratch is never overwritten mid-consumption), and lands in
//!    [`ap_entry64`].
//! 5. `ap_entry64` switches to the kernel CR3, brings up its GDT/TSS/
//!    IDT/LAPIC, publishes `started`, and parks (HLT with IRQs on)
//!    until the BSP signals boot completion, then joins the scheduler.
//!
//! Per-CPU data follows the cache-line-partitioned discipline
//! (docs/development/rust-kernel-best-practices.md §1 + survey A1):
//! CPU-private fields and cross-CPU fields never share a line, and the
//! CPU publishes its own id inside the struct.


// The unsafe floor for this file lives in kernel/src/arch/unsafe.rs
// (named INV-contracted operations); this file is compiler-enforced safe.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};

use crate::arch::cpu::{rdmsr, wrmsr};
use crate::config::MAX_CPUS;
use crate::arch::arch_floor::x86_64::smp::SchedSlot;
use crate::sched::sched::PerCpuState;

// The trampoline blob (copied to physical 0x8000; see smp_trampoline.S).


// ============================================================================
// Per-CPU area — offsets are consumed by trap.S (PC_* asserts below)
// ============================================================================

/// GS-relative offsets used by assembly (trap.S `.set PC_*` mirrors).
pub const PC_CPU_NUMBER: usize = 0x00;
pub const PC_LAPIC_ID: usize = 0x04;
pub const PC_TSS_RSP0: usize = 0x08;
pub const PC_SYSCALL_SCRATCH: usize = 0x10;
/// Offset of this CPU's preempt count — the reference's
/// `pcpu_hot.preempt_count`. interrupt/preempt.rs reaches it with single
/// `%gs:`-relative instructions (`this_cpu` in that file).
pub const PC_PREEMPT_COUNT: usize = 0x18;
pub const PC_KERNEL_STACK_TOP: usize = 0x20;
pub const PC_CPU_ONLINE: usize = 0x28;
pub const PC_STARTED: usize = 0x2C;
/// GS-base authenticity magic (SCRIBBLE2): low dword mirrors the CPU
/// number, high dword is a fixed pattern.  Trap/syscall entries whose
/// %gs-relative read does not show the pattern know the ACTIVE GS base is
/// not a PerCpu slot and heal with SWAPGS before touching anything else.
/// A zero page (the classic user mapping at VA 0 that defeated the old
/// "cpu number < 64" heuristic) can never match.
pub const PC_MAGIC: usize = 0x30;
/// The high-dword pattern (0x52585258 = "RXRX").
pub const PC_MAGIC_HI: u32 = 0x5258_5258;
/// Per-CPU hardirq stack top-of-stack slot (reference pcpu_hot
/// .hardirq_stack_ptr): holds `IRQ stack base + IRQ_STACK_SIZE - 8`, i.e.
/// the last qword of the stack — `call_on_irqstack` parks the interrupted
/// RSP exactly there and `popq %rsp` recovers it (arch/unsafe.rs).
pub const PC_IRQ_STACK_PTR: usize = 0x38;
/// Per-CPU hardirq-stack-inuse flag (reference pcpu_hot
/// .hardirq_stack_inuse): set while this CPU executes an IRQ/system-vector
/// handler on its hardirq stack; entries that find it set run in place.
pub const PC_IRQ_STACK_INUSE: usize = 0x40;
/// Offset of this CPU's scheduler slot (INV-SCE-10): the `PerCpuState`
/// `{current, idle, stop}`. `current` is THE current-task identity
/// (INV-SCE-11); this CPU reads it with one `%gs:`-relative load
/// (`current_task_ptr`, the reference's
/// `this_cpu_read_stable(pcpu_hot.current_task)`).
pub const PC_SCHED_SLOT: usize = 0x48;
/// Offset of the `current` field of the scheduler slot (the first field
/// of `PerCpuState`, so it is also `PC_SCHED_SLOT`).
pub const PC_CURRENT_TASK: usize = PC_SCHED_SLOT;
/// Offset of this CPU's NEED_RESCHED word — the per-CPU reschedule flag
/// the whole machine touches (wake paths set it from task context,
/// every preempt-enable and irq-enable path tests it, the tick sets it
/// from hardirq). Form-2 word of INV-PCPU-4: one `%gs:` instruction
/// per access from this CPU (`crate::percpu::CpuWord<WORD_NEED_RESCHED>`).
pub const PC_NEED_RESCHED: usize = 0x60;
/// Offset of this CPU's SOFTIRQ_PENDING bitmask — raised from every
/// device IRQ handler and the tick, snapshotted at every irq-exit.
/// Form-2 word of INV-PCPU-4.
pub const PC_SOFTIRQ_PENDING: usize = 0x64;
/// Offset of this CPU's RCU dynticks counter (`RCU_DYNTICKS`) — the
/// context-tracking counter every rcu_is_watching() query (might_sleep
/// paths, NOHZ decisions) reads from task context, and every
/// irq/idle entry transition bumps from hardirq/idle context. Form-2
/// word of INV-PCPU-4.
pub const PC_RCU_DYNTICKS: usize = 0x68;

// ==================== Per-CPU hardirq stack (irq_64.c port) ====================
//
// The reference defines one page-aligned 16 KiB interrupt stack per CPU
// (DEFINE_PER_CPU_PAGE_ALIGNED(irq_stack_backing_store),
// IRQ_STACK_SIZE = PAGE_SIZE << IRQ_STACK_ORDER(2)) and points
// pcpu_hot.hardirq_stack_ptr at `base + IRQ_STACK_SIZE - 8`.  Device IRQ
// and system-vector handlers run there (run_irq_on_irqstack_cond /
// run_sysvec_on_irqstack_cond); traps keep the interrupted stack.  Rux
// mirrors this with a static page-aligned backing array (the reference's
// !CONFIG_VMAP_STACK variant — same layout, guard-page vmap comes with the
// task-stack VMAP_STACK work).

/// One CPU's hardirq stack: 16 KiB, page-aligned.
/// Reference: `struct irq_stack` (arch/x86/include/asm/irq_stack.h /
/// irq_64.c irq_stack_backing_store), size = PAGE_SIZE << 2.
pub const IRQ_STACK_SIZE: usize = 4096 << 2;

/// Reference `struct irq_stack`: raw backing bytes, page-aligned so the
/// top-of-stack slot (base + SIZE - 8) sits inside the last page.
#[repr(C, align(4096))]
pub struct IrqStackBacking(pub(crate) [u8; IRQ_STACK_SIZE]);

/// Per-CPU hardirq stack backing store (reference
/// `irq_stack_backing_store`).  Initialized once per CPU by
/// [`init_hardirq_stack_slot`] before that CPU can receive interrupts.
pub static IRQ_STACKS: [IrqStackBacking; MAX_CPUS] =
    [const { IrqStackBacking([0; IRQ_STACK_SIZE]) }; MAX_CPUS];

/// Point this CPU's `hardirq_stack_ptr` slot at its backing store's
/// top-of-stack qword (reference map_irq_stack: "Store actual TOS to
/// avoid adjustment in the hotpath").  Must run before the CPU can take
/// any external interrupt: BSP from [`init`], secondaries from
/// `start_secondaries` before the SIPI.
pub fn init_hardirq_stack_slot(cpu: usize) {
    let tos = (&IRQ_STACKS[cpu] as *const IrqStackBacking as usize) + IRQ_STACK_SIZE - 8;
    PER_CPU[cpu]
        .hardirq_stack_ptr
        .store(tos as u64, Ordering::Release);
}

/// hardirq_stack_ptr of a CPU (top-of-stack slot; 0 before init).
pub fn hardirq_stack_ptr_of(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        PER_CPU[cpu].hardirq_stack_ptr.load(Ordering::Relaxed)
    } else {
        0
    }
}

#[repr(C)]
#[repr(align(64))]
pub struct PerCpu {
    // --- line 0: asm-visible scalars ---
    /// This CPU's number (0 = BSP). Published before the CPU runs Rust.
    pub cpu_number: AtomicU32,
    /// LAPIC id (diagnostics; set at bring-up).
    pub lapic_id: AtomicU32,
    /// Kernel stack top mirror of TSS.rsp0 — syscall_entry reads this
    /// through %gs (TSS.rsp0 itself serves interrupt entries).
    pub tss_rsp0: AtomicU64,
    /// User-RSP stash for syscall_entry (TSS.sp2 role, per-CPU).
    pub syscall_scratch: AtomicU64,

    // --- line 0 (cont.): CPU-private ---
    /// This CPU's preempt count — the reference's
    /// `pcpu_hot.preempt_count`. Every access from this CPU is ONE
    /// `%gs:`-relative instruction (interrupt/preempt.rs): the previous
    /// two-step form (read the CPU number, index a per-CPU array with
    /// it) let an interrupt between the two instructions preempt the
    /// task to another CPU, and the second instruction then hit the OLD
    /// CPU's word — an `in_interrupt()` that disagreed with the count
    /// printed on the same panic line, and a repair that zeroed another
    /// CPU's live count.
    pub preempt_count: AtomicI32,
    /// Keeps `kernel_stack_top` at its asm-pinned offset.
    _pad_preempt_count: u32,
    /// Kernel stack top for TSS.rsp0 (private)
    pub kernel_stack_top: AtomicU64,

    // --- cross-CPU tail ---
    /// Published once at startup (0 = offline)
    pub cpu_online: AtomicU32,
    /// Started-secondary wait flag (SIPI handshake)
    pub started: AtomicU32,
    /// Authenticity magic (see PC_MAGIC): {pattern, cpu_number}.
    pub magic: AtomicU64,
    /// Hardirq stack top-of-stack slot (PC_IRQ_STACK_PTR): base + SIZE - 8.
    /// Written once per CPU before interrupts are enabled.
    pub hardirq_stack_ptr: AtomicU64,
    /// Hardirq-stack-inuse flag (PC_IRQ_STACK_INUSE): a handler is running
    /// on this CPU's hardirq stack — nested IRQ entries run in place.
    pub hardirq_stack_inuse: AtomicBool,
    _pad_inuse: [u8; 7],
    /// This CPU's scheduler slot (INV-SCE-10). It lives in the per-CPU
    /// area — the storage D-38 left in a plain array — so that the
    /// current-task identity (INV-SCE-11) is ONE `%gs:`-relative load
    /// away for the CPU that runs the task: the reference's
    /// `pcpu_hot.current_task`. The old form read the CPU number and
    /// then indexed the array with it, two instructions with interrupts
    /// enabled in between; with the global run queue a preempted task
    /// resumes on another CPU two times out of three, and the second
    /// instruction then returned THAT CPU's current task as "current".
    /// Remote CPUs (diagnostics, the GRQ-held slot writers) index the
    /// same storage by CPU number through `per_cpu_slot`.
    pub(crate) sched: SchedSlot,
    /// This CPU's reschedule flag (PC_NEED_RESCHED): the form-2 word of
    /// `crate::percpu::CpuWord<WORD_NEED_RESCHED>` — one `%gs:` instruction
    /// per this-CPU access. Was a `[AtomicBool; MAX_CPUS]` row indexed by a
    /// CPU number read in a separate instruction (the two-step family).
    pub need_resched: AtomicU32,
    /// This CPU's softirq pending bitmask (PC_SOFTIRQ_PENDING): the form-2
    /// word of `crate::percpu::CpuWord<WORD_SOFTIRQ_PENDING>`.
    pub softirq_pending: AtomicU32,
    /// This CPU's RCU dynticks counter (PC_RCU_DYNTICKS): the form-2 word
    /// of `crate::percpu::CpuWord<WORD_RCU_DYNTICKS>`.
    pub rcu_dynticks: AtomicU32,
    /// Keeps the asm-pinned offsets above intact and the 0x80 stride.
    _pad: [u8; 20],
}

impl PerCpu {
    pub(crate) const fn new() -> Self {
        PerCpu {
            cpu_number: AtomicU32::new(0),
            lapic_id: AtomicU32::new(u32::MAX),
            tss_rsp0: AtomicU64::new(0),
            syscall_scratch: AtomicU64::new(0),
            preempt_count: AtomicI32::new(0),
            _pad_preempt_count: 0,
            kernel_stack_top: AtomicU64::new(0),
            cpu_online: AtomicU32::new(0),
            started: AtomicU32::new(0),
            magic: AtomicU64::new(0),
            hardirq_stack_ptr: AtomicU64::new(0),
            hardirq_stack_inuse: AtomicBool::new(false),
            _pad_inuse: [0; 7],
            sched: SchedSlot::new(PerCpuState::new()),
            need_resched: AtomicU32::new(0),
            softirq_pending: AtomicU32::new(0),
            rcu_dynticks: AtomicU32::new(crate::sync::rcu::RCU_DYNTICKS_IDX),
            _pad: [0; 20],
        }
    }

    /// Arm this slot's authenticity magic (cpu embedded, pattern on top).
    pub(crate) fn arm_magic(&self, cpu: usize) {
        let m = ((PC_MAGIC_HI as u64) << 32) | cpu as u64;
        self.magic.store(m, Ordering::Release);
    }
}

/// The BSP uses slot 0; SIPI secondaries take 1..MAX_CPUS
pub static PER_CPU: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];

/// Cross-CPU-safe read of one CPU's hardirq-stack-inuse flag
/// (pcpu_hot.hardirq_stack_inuse).  Unit-test diagnostic accessor
/// (p2_own_stack_switch): a stuck-set flag after the own-stack switch
/// test means the mark/clear pair leaked.
pub fn hardirq_stack_inuse_flag(cpu: usize) -> bool {
    if cpu >= MAX_CPUS {
        return false;
    }
    PER_CPU[cpu].hardirq_stack_inuse.load(Ordering::Acquire)
}

// Pin the asm-visible offsets to the actual struct layout.
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, cpu_number) == PC_CPU_NUMBER);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, lapic_id) == PC_LAPIC_ID);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, tss_rsp0) == PC_TSS_RSP0);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, syscall_scratch) == PC_SYSCALL_SCRATCH);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, preempt_count) == PC_PREEMPT_COUNT);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, kernel_stack_top) == PC_KERNEL_STACK_TOP);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, cpu_online) == PC_CPU_ONLINE);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, started) == PC_STARTED);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, magic) == PC_MAGIC);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, hardirq_stack_ptr) == PC_IRQ_STACK_PTR);
pub(crate) const _: () =
    assert!(core::mem::offset_of!(PerCpu, hardirq_stack_inuse) == PC_IRQ_STACK_INUSE);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, sched) == PC_SCHED_SLOT);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, need_resched) == PC_NEED_RESCHED);
pub(crate) const _: () =
    assert!(core::mem::offset_of!(PerCpu, softirq_pending) == PC_SOFTIRQ_PENDING);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpu, rcu_dynticks) == PC_RCU_DYNTICKS);
pub(crate) const _: () = assert!(core::mem::offset_of!(PerCpuState, current) == 0);
/// The per-CPU stride every `%gs:` base and the tools assume (0x80).
pub(crate) const _: () = assert!(core::mem::size_of::<PerCpu>() == 0x80);

// ============================================================================
// GS base management
// ============================================================================

pub(crate) const MSR_GS_BASE: u32 = 0xC000_0101;
pub(crate) const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;
/// Point this CPU's GS MSRs at its PerCpu slot — BOTH of them.
///
/// The IA32_KERNEL_GS_BASE shadow previously parked at 0 (the "user GS
/// is NULL" reading of the ABI).  The trap/syscall entry paths pair
/// SWAPGS on every user→kernel transition, and SWAPGS exchanges the two
/// MSRs: a zero shadow made the kernel side of those entries run with
/// GS = 0 — the NULL page as the per-CPU area (cpu "0xff53" from the
/// IVT, junk kernel_stack_top) — and the resulting wild traps pushed
/// pt_regs into the EARLY_TABLES pool, i.e. the live kernel root
/// tables.  With the shadow carrying the kernel base, any SWAPGS —
/// paired or mispaired — lands GS back on the per-CPU area.  The user
/// keeps seeing the per-CPU base as its GS (its ABI state is
/// unchanged: glibc uses FS; arch_prctl(ARCH_SET_GS) keeps tracking
/// thread.gs_base without installing it, which matches the previous
/// behavior where installing it corrupted the kernel view).
///
/// Collected into `arch::arch_floor` (INV-ARCH-SMP-25): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub
fn load_per_cpu_base(cpu: usize) {


                                 let base = &PER_CPU[cpu] as *const PerCpu as u64;
                                 // SAFETY: WRMSR of the GS base MSRs with a kernel .bss
                                 // address; both values are valid in any context that runs
                                 // kernel code.

                                     wrmsr(MSR_GS_BASE, base);
                                     wrmsr(MSR_KERNEL_GS_BASE, base);

                                 // Publish the same base in the offset table trap.S
                                 // paranoid_entry reads without %gs (the FSGSBASE
                                 // form installs %gs from it).
                                 crate::arch::arch_floor::x86_64::trap::x86_per_cpu_offset[cpu]
                                     .store(base, Ordering::Release);


}

// ============================================================================
// Boot-completion gate (interface parity with the riscv64 twin)
// ============================================================================

pub(crate) static BOOT_COMPLETE: AtomicBool = AtomicBool::new(false);

/// BSP signal: secondaries may join the scheduler.
pub fn signal_boot_complete() {
    BOOT_COMPLETE.store(true, Ordering::Release);
}

pub fn is_boot_complete() -> bool {
    BOOT_COMPLETE.load(Ordering::Acquire)
}

// ============================================================================
// Init / status
// ============================================================================

/// BSP early init: GS base + slot 0.  Called as the FIRST statement of
/// rust_main, before anything can read the per-CPU area.
///
/// NOTE: no LAPIC register access here — 0xFEE00000 lives in the 4GB
/// hole, outside the boot stub's identity map (0..2GB); the lapic_id
/// field is filled by the intc driver's init, after the device mapping
/// exists.
pub fn init() {
    load_per_cpu_base(0);
    PER_CPU[0].cpu_number.store(0, Ordering::Release);
    PER_CPU[0].cpu_online.store(1, Ordering::Release);
    PER_CPU[0].started.store(1, Ordering::Release);
    PER_CPU[0].arm_magic(0);
    // Hardirq stack slot (irq_init_percpu_irqstack(0) shape): set before
    // this CPU can take any external interrupt.
    init_hardirq_stack_slot(0);
}

/// (interface parity — per-CPU interrupt stacks are IST/TSS on x86)
pub fn init_per_cpu_intr_stacks() {}

/// Number of CPUs online (started flag set).
pub fn num_started_cpus() -> usize {
    PER_CPU.iter().filter(|c| c.started.load(Ordering::Acquire) == 1).count()
}

pub fn cpu_started(cpu: usize) -> bool {
    cpu < MAX_CPUS && PER_CPU[cpu].started.load(Ordering::Acquire) == 1
}

/// Is this the boot CPU? (x86 numbering: BSP is always CPU 0.)
pub fn is_boot_hart() -> bool {
    crate::arch::cpu_id() == 0
}
/// Current CPU number via GS (used by trap.S and mod::cpu_id).
///
/// Collected into `arch::arch_floor` (INV-ARCH-SMP-24): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub fn gs_cpu_id() -> u64 {
    crate::arch::arch_floor::x86_64::smp::gs_cpu_id()
}

/// Current CPU number (interface parity with the riscv64 twin — generic
/// code calls `arch::smp::cpu_id`).
#[inline]
pub fn cpu_id() -> u64 {
    gs_cpu_id()
}

// ---- current-task identity (D-38: DERIVED READS of the single source) ----
//
// The x86_64 CPU identity has ONE storage: the scheduler's per-CPU slot
// `PerCpuState.current` (the `sched::edges::PER_CPU` static, INV-SCE-10/11).
// The former second storage — the arch slot `PER_CPU[cpu].current_task` —
// is retired (the field is reserved padding now): its unpaired writers were
// the dual-slot desync class (the P0 silent-child-hang root cause), and
// with the storage gone the class is unrepresentable. There is NO setter
// here by construction: the only sanctioned writers of the identity are the
// scheduler's own (the __schedule pick, republish_current_after_abort,
// publish_cpu_identity's heal writers, and the boot/bring-up idle
// publishes) — all of them write the sched slot.

/// This CPU's current task: ONE `%gs:`-relative load of the scheduler
/// slot's `current` field — the reference's
/// `this_cpu_read_stable(pcpu_hot.current_task)`. One instruction is
/// atomic with respect to preemption. (The former form read the CPU
/// number and indexed the slot array with it; an interrupt between the
/// two instructions could move the task to another CPU, and the index
/// then named the old CPU's slot.)
#[inline]
pub fn current_task_ptr() -> u64 {
    crate::arch::arch_floor::x86_64::smp::this_cpu_current_task()
}

/// CPU `cpu`'s scheduler slot, addressed by CPU number (INV-SCE-10):
/// for another CPU, for bring-up, and for this CPU's own writes in the
/// IRQs-off switch window. This CPU's *reads* of `current` go through
/// `current_task_ptr`.
#[inline]
pub(crate) fn per_cpu_slot(cpu: usize) -> *mut PerCpuState {
    PER_CPU[cpu.min(MAX_CPUS - 1)].sched.get()
}

/// This CPU's preempt count (the reference's
/// `raw_cpu_read_4(pcpu_hot.preempt_count)`): one `%gs:`-relative load.
#[inline]
pub fn preempt_count_read() -> i32 {
    crate::arch::arch_floor::x86_64::smp::this_cpu_preempt_count_read()
}

/// Add `val` to this CPU's preempt count (the reference's
/// `raw_cpu_add_4(pcpu_hot.preempt_count, val)`): one `lock addl`.
#[inline]
pub fn preempt_count_add(val: i32) {
    crate::arch::arch_floor::x86_64::smp::this_cpu_preempt_count_add(val)
}

/// Overwrite this CPU's preempt count (the reference's
/// `preempt_count_set`): one `%gs:`-relative store.
#[inline]
pub fn preempt_count_store(v: i32) {
    crate::arch::arch_floor::x86_64::smp::this_cpu_preempt_count_store(v)
}

/// CPU `cpu`'s preempt count (a remote CPU's sample; Relaxed).
pub fn preempt_count_of(cpu: usize) -> i32 {
    if cpu < MAX_CPUS {
        PER_CPU[cpu].preempt_count.load(Ordering::Relaxed)
    } else {
        0
    }
}

// ==================== Form-2 per-CPU words (INV-PCPU-4) ====================
//
// The generic single-instruction edge behind `crate::percpu::CpuWord`.
// `off` is one of the PC_* word offsets above, passed as a const from
// the token's type parameter, so each instantiation compiles to ONE
// `%gs:[off]` instruction (the reference's this_cpu_read/write/or/and/
// xchg on a per-CPU word). Remote CPUs index the same storage through
// PER_CPU by number (the reference's per_cpu(pcp, cpu)).

/// This CPU's 32-bit per-CPU word at `off`: one `%gs:`-relative load.
#[inline]
pub fn this_cpu_word_load(off: usize) -> u32 {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_load(off)
}

/// Overwrite this CPU's 32-bit per-CPU word at `off`: one `%gs:` store.
#[inline]
pub fn this_cpu_word_store(off: usize, v: u32) {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_store(off, v)
}

/// Set bits in this CPU's word at `off`: one `lock or`.
#[inline]
pub fn this_cpu_word_or(off: usize, mask: u32) {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_or(off, mask)
}

/// Clear bits in this CPU's word at `off`: one `lock and`.
#[inline]
pub fn this_cpu_word_and(off: usize, mask: u32) {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_and(off, mask)
}

/// Exchange this CPU's word at `off`, returning the old value: one `xchg`.
#[inline]
pub fn this_cpu_word_xchg(off: usize, v: u32) -> u32 {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_xchg(off, v)
}

/// Add to this CPU's word at `off`, returning the old value: one `lock xadd`.
#[inline]
pub fn this_cpu_word_fetch_add(off: usize, v: u32) -> u32 {
    crate::arch::arch_floor::x86_64::smp::this_cpu_word_fetch_add(off, v)
}

/// Remote read of the RCU dynticks counter (arch/x86_64 form-2 word).
#[inline]
pub fn rcu_dynticks_of(cpu: usize) -> u32 {
    per_cpu_word(PC_RCU_DYNTICKS, cpu)
}

/// Remote read of the 32-bit word at `off` in CPU `cpu`'s per-CPU area
/// (the reference's `per_cpu(pcp, cpu)`; a shared-storage load — the
/// caller owns the cross-CPU read semantics, same as any
/// `PER_CPU[cpu].field` read).
#[inline]
pub fn per_cpu_word(off: usize, cpu: usize) -> u32 {
    // SAFETY (in the floor): `off` is bounds-checked there; one aligned
    // u32 load of the per-CPU static, mapped and live.
    crate::arch::arch_floor::x86_64::smp::per_cpu_word(off, cpu)
}

/// Remote store of the 32-bit word at `off` in CPU `cpu`'s per-CPU area.
#[inline]
pub fn per_cpu_word_store(off: usize, cpu: usize, v: u32) {
    // SAFETY (in the floor): as `per_cpu_word`.
    crate::arch::arch_floor::x86_64::smp::per_cpu_word_store(off, cpu, v)
}

/// Read ANOTHER CPU's current-task identity (diagnostic; cross-CPU reads
/// accept mid-flight values, INV-SCE-10 read side — the pick publishes
/// under the GRQ and the switch window is IRQs-off, so a mid-switch read
/// names the picked task).
#[inline]
pub fn current_task_ptr_of(cpu: usize) -> u64 {
    if cpu < crate::config::MAX_CPUS {
        crate::sched::sched::cpu_state(cpu).current as u64
    } else {
        0
    }
}

// ============================================================================
// Trampoline
// ============================================================================

/// Trampoline physical base (Linux-real-mode-trampoline convention).
pub(crate) const TRAMP_PHYS: usize = 0x8000;
/// Trampoline blob size (see smp_trampoline.S layout: end at org 0x0F00).
pub(crate) const TRAMP_SIZE: usize = 0x0F00;

// Data-block org offsets inside the trampoline (smp_trampoline.S).
pub(crate) const TRAMP_GDTR_BASE: usize = 0x0E42; // u32 gdtr base (after the u16 limit)
pub(crate) const TRAMP_PML4: usize = 0x0E50; // u32 trampoline PML4 PA
pub(crate) const TRAMP_CPU: usize = 0x0E54; // u32 cpu number
pub(crate) const TRAMP_STACK: usize = 0x0E58; // u64 stack top VA
pub(crate) const TRAMP_GSBASE: usize = 0x0E60; // u64 GS base VA
pub(crate) const TRAMP_ENTRY: usize = 0x0E68; // u64 ap_entry64 VA
pub(crate) const TRAMP_KCR3: usize = 0x0E70; // u64 kernel CR3 (diagnostics)
/// u32 consume-ack (torn-handoff fix): the AP stores the cpu value it
/// loaded here after all four handoff words are consumed; the BSP
/// polls this before advancing to the next bring-up iteration.
/// Sentinel 0 = no ack yet (the loop starts at cpu 1).
pub(crate) const TRAMP_ACK: usize = 0x0E78;
pub(crate) const TRAMP_FAR16_PM32: usize = 0x0E80; // u16 org-offset of pm32
pub(crate) const TRAMP_FAR64_LONG: usize = 0x0E88; // u32 LINEAR offset of long64

/// Trampoline page tables: PML4 at 0x9000, PDPT at 0xA000, PD at 0xB000
/// (identity-map the first 1GB with 2MB leaves).
pub(crate) const TRAMP_PML4_PHYS: usize = 0x9000;
pub(crate) const TRAMP_PDPT_PHYS: usize = 0xA000;
pub(crate) const TRAMP_PD_PHYS: usize = 0xB000;

pub(crate) const PDE_P: u64 = 1 << 0;
pub(crate) const PDE_RW: u64 = 1 << 1;
pub(crate) const PDE_PS: u64 = 1 << 7;

extern "C" {
    static __ap_trampoline_start: u8;
    static __ap_trampoline_end: u8;
}

/// SMP boot stack size (interface parity with the riscv64 twin).
pub const STACK_SIZE: usize = crate::config::SMP_BOOT_STACK_SIZE;

#[repr(align(16))]
pub(crate) struct BootStack(pub(crate) [u8; STACK_SIZE]);


/// R87 (stale-rsp0 feeder, oh-launch round 10): the address range of the
/// static per-CPU boot stacks. The idle tasks run on these stacks — their
/// tops lie OUTSIDE the kernel-heap range that x86_update_rsp0's
/// corruption screen accepts, so every switch to idle silently kept the
/// PREVIOUS task's rsp0 (the dying task's top staying installed while its
/// stack was freed and recycled — the live-stack foreign-content writer
/// fr3 caught with STACKFREE-LIVE-RSP0). The screen now accepts this
/// range explicitly.
pub fn ap_boot_stacks_range() -> (usize, usize) {
    let base = AP_BOOT_STACKS.as_ptr() as usize;
    (base, base + STACK_SIZE * MAX_CPUS)
}
/// Write into the trampoline copy at low memory through the linear map.
///
/// Collected into `arch::arch_floor` (INV-ARCH-SMP-22): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub(crate) fn tramp_write(off: usize, bytes: &[u8]) {
    crate::arch::arch_floor::x86_64::smp::tramp_write(off, bytes)
}

pub(crate) fn tramp_write_u64(off: usize, v: u64) {
    tramp_write(off, &v.to_le_bytes());
}

pub(crate) fn tramp_write_u32(off: usize, v: u32) {
    tramp_write(off, &v.to_le_bytes());
}

pub(crate) fn tramp_write_u16(off: usize, v: u16) {
    tramp_write(off, &v.to_le_bytes());
}

/// Read a u32 from the trampoline copy (the consume-ack poll twin of
/// [`tramp_write_u32`]; see TRAMP_ACK).
///
/// Collected into `arch::arch_floor` (INV-ARCH-SMP-22) like the write
/// twin; this safe wrapper keeps the original call path.
pub(crate) fn tramp_read_u32(off: usize) -> u32 {
    crate::arch::arch_floor::x86_64::smp::tramp_read_u32(off)
}

/// The consume-ack wait (torn-handoff fix): poll TRAMP_ACK until the
/// waking AP has published the cpu value it loaded from the scratch.
/// The BSP must not advance to the next bring-up iteration — i.e. must
/// not overwrite TRAMP_CPU/TRAMP_STACK/TRAMP_GSBASE/TRAMP_ENTRY —
/// before this returns, or a vCPU stalled mid-trampoline under host
/// load reads a torn combination (stack from iteration N, identity
/// from iteration M) and seats that CPU on a foreign boot stack
/// permanently (the oh5 panic face: CPU5's idle executing in slot 3).
/// Sentinel 0 = not consumed (the loop starts at cpu 1).
fn wait_tramp_ack(cpu: usize, spins: u64) -> bool {
    for _ in 0..spins {
        if tramp_read_u32(TRAMP_ACK) == cpu as u32 {
            return true;
        }
        core::hint::spin_loop();
    }
    tramp_read_u32(TRAMP_ACK) == cpu as u32
}
/// Copy the trampoline blob to 0x8000 and build its page tables.
///
/// Collected into `arch::arch_floor` (INV-ARCH-SMP-21): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub(crate) fn setup_trampoline(kernel_cr3: u64) {
    crate::arch::arch_floor::x86_64::smp::setup_trampoline(kernel_cr3)
}

/// Linear-map VA of a low physical address.
pub(crate) fn tramp_va(phys: usize) -> usize {
    crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(phys as u64),
    )
    .as_usize()
}

// ============================================================================
// Secondary bring-up (BSP side)
// ============================================================================

/// Bring up secondary CPUs via INIT-SIPI-SIPI.  Must run after the
/// scheduler pre-created the idle tasks and after the APIC driver is
/// initialized; degrades to a no-op without a MADT/APIC.
pub fn start_secondaries() {
    let discovered = crate::drivers::intc::apic::cpu_count();
    if discovered <= 1 || !crate::drivers::intc::apic::ready() {
        crate::print_status(
            "smp",
            "single CPU (no APIC/MADT secondaries)",
            true,
        );
        return;
    }

    let kernel_cr3 = crate::arch::cpu::read_cr3();
    setup_trampoline(kernel_cr3);

    let target = discovered.min(MAX_CPUS);
    let mut expected = 1usize;
    let mut failures = 0usize;

    for cpu in 1..target {
        let lapic = crate::drivers::intc::apic::lapic_id(cpu);
        if lapic == u32::MAX {
            continue;
        }

        // Reset the slot and poke the per-CPU truth + trampoline data.
        PER_CPU[cpu].cpu_number.store(cpu as u32, Ordering::Release);
        PER_CPU[cpu].lapic_id.store(lapic, Ordering::Release);
        PER_CPU[cpu].started.store(0, Ordering::Release);
        PER_CPU[cpu].cpu_online.store(0, Ordering::Release);
        PER_CPU[cpu].arm_magic(cpu);
        // Hardirq stack slot before the AP runs (irq_init_percpu_irqstack
        // shape): the slot is ready before the first SIPI, so any interrupt
        // the AP can take finds the stack pointer already installed.
        init_hardirq_stack_slot(cpu);

        // Clear the consume-ack BEFORE publishing this iteration's
        // handoff words, so a stale ack from a previous iteration can
        // never satisfy this iteration's wait (sentinel 0 = no ack).
        tramp_write_u32(TRAMP_ACK, 0);

        let stack_top = AP_BOOT_STACKS[cpu].0.as_ptr() as usize + STACK_SIZE;
        tramp_write_u32(TRAMP_CPU, cpu as u32);
        tramp_write_u64(TRAMP_STACK, stack_top as u64);
        tramp_write_u64(
            TRAMP_GSBASE,
            &PER_CPU[cpu] as *const PerCpu as u64,
        );

        // INIT assert -> SIPI -> SIPI (MP spec bring-up sequence).
        crate::drivers::intc::apic::send_init(lapic);
        crate::drivers::intc::apic::delay_ms(10);
        crate::drivers::intc::apic::send_sipi(lapic, (TRAMP_PHYS >> 12) as u8);
        // Consume-ack FIRST (torn-handoff fix): the trampoline stores
        // TRAMP_ACK only after loading cpu/stack/gsbase/entry, so once
        // this returns, the AP is fully done with the shared scratch
        // and the next iteration's overwrites cannot tear a late AP's
        // read. The spec's second SIPI and the started waits follow.
        if !wait_tramp_ack(cpu, 2_000_000) {
            crate::drivers::intc::apic::send_sipi(lapic, (TRAMP_PHYS >> 12) as u8);
        }
        wait_tramp_ack(cpu, 2_000_000);
        // Spec allows up to 200us before the second SIPI; the bounded
        // spin also covers slow TCG APs racing to set `started`.
        if !wait_started(cpu, 2_000_000) {
            crate::drivers::intc::apic::send_sipi(lapic, (TRAMP_PHYS >> 12) as u8);
        }
        if wait_started(cpu, 200_000_000) {
            expected += 1;
        } else {
            failures += 1;
            crate::println!("smp: CPU {} (lapic {:#x}) failed to start", cpu, lapic);
        }
    }

    let online = num_started_cpus();
    // Post-bring-up affinity refresh (see Task::refresh_default_affinity_to_online).
    crate::process::task::Task::refresh_default_affinity_to_online();
    if failures == 0 {
        crate::print_status(
            "smp",
            &alloc::format!("{} CPU{} online", online, if online > 1 { "s" } else { "" }),
            online == expected,
        );
    } else {
        crate::print_status(
            "smp",
            &alloc::format!("{} CPUs online, {} SIPI failure(s)", online, failures),
            false,
        );
    }

    smp_selftest();
}

/// Boot-time SMP smoke test (cheap, always on): one CSD round trip to
/// every AP (exercises the CALL_FUNCTION IPI vector + CSD queue +
/// completion handshake) and one TLB-flush broadcast (TLB_FLUSH vector
/// on every CPU — full local CR3 reload).
pub(crate) fn smp_selftest() {
    if num_started_cpus() < 2 {
        return;
    }
    static REMOTE_BUMPS: AtomicU64 = AtomicU64::new(0);
    static REMOTE_TICKS: AtomicU64 = AtomicU64::new(0);
    fn bump(_arg: *mut core::ffi::c_void) {
        // Executed ON the remote CPU: snapshot this CPU's timer-IRQ
        // counter as proof the per-CPU LAPIC timer ticks there.
        let cpu = crate::arch::cpu_id() as usize;
        REMOTE_TICKS.fetch_add(
            crate::fs::procfs::interrupts::timer_count(cpu),
            Ordering::SeqCst,
        );
        REMOTE_BUMPS.fetch_add(1, Ordering::SeqCst);
    }

    let me = crate::arch::cpu_id() as usize;
    let mut targets = 0usize;
    for cpu in 0..MAX_CPUS {
        if cpu != me && cpu_started(cpu) {
            crate::arch::ipi::smp_call_function(cpu, bump, core::ptr::null_mut());
            targets += 1;
        }
    }
    let bumps = REMOTE_BUMPS.load(Ordering::Acquire);

    // Fire-and-forget TLB flush broadcast: exercises the remote vector
    // and the CR3-reload handler on every peer.
    crate::arch::ipi::flush_tlb_others(0, 0);

    crate::print_status(
        "smp",
        &alloc::format!(
            "IPI selftest {}/{} calls, {} remote ticks",
            bumps, targets, REMOTE_TICKS.load(Ordering::Acquire)
        ),
        bumps == targets as u64,
    );
}

/// Bounded spin until `cpu` publishes its started flag.
pub(crate) fn wait_started(cpu: usize, spins: u64) -> bool {
    for _ in 0..spins {
        if PER_CPU[cpu].started.load(Ordering::Acquire) == 1 {
            return true;
        }
        core::hint::spin_loop();
    }
    PER_CPU[cpu].started.load(Ordering::Acquire) == 1
}

// ============================================================================
// AP entry (runs on the AP, on its boot stack, GS already set)
// ============================================================================

// Collected-unsafe re-exports: the unsafe floor for these names lives in
// kernel/src/arch/unsafe.rs (INV-ARCH-*); these keep the original paths.
// INV-ARCH note: ap_entry64 moved to arch::arch_floor::x86_64::smp (naked
// trampoline — no wrapper; this re-export keeps the original
// path and fn identity).
pub(crate) use crate::arch::arch_floor::x86_64::smp::ap_entry64;
pub(crate) use crate::arch::arch_floor::x86_64::smp::AP_BOOT_STACKS;

// RETIRED (D-38, dualslot-elim): set_current_task_ptr_at — this was the
// pairing half of publish_cpu_identity — the heal writers ran on the
// healing cpu and had to keep the arch slot and the sched slot in
// lockstep. With the identity single-sourced in the sched slot
// (INV-SCE-11) there is no second storage to pair: the heal writers
// write the sched slot directly and this setter is DELETED so no future
// unpaired writer can exist. The riscv64/aarch64 stubs of this name
// remain (they are documented no-ops beside the tp-register identity).
