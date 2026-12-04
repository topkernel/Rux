//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Forensics edges — the hunt-era diagnostics' shared raw edges
//! (unsafe-slim round 5, lane L5).
//!
//! OWNERSHIP (the coordinator's framework-consolidation doctrine): every
//! raw stale-handle read the dfx hunt family performs routes through
//! THIS file. The modules that hunt (memwatch's fp-chain, the preempt/softirq
//! bracket diagnostics) stay in their own files; their raw pointer
//! discipline lives here, named and audited once.
//!
//! WHY THESE EDGES ARE RAW — the irreducibility argument (full proofs
//! in docs/architecture/safety-and-performance.md §5.1):
//!
//! The hunts exist BECAUSE a typed invariant was violated somewhere.
//! Their inputs are captured mid-corruption: a `*mut Task` frozen into
//! a diagnostic slot one tick ago may name a task that has since exited
//! and been freed (the census's stale-pid class); a `fp` chain value was
//! read out of memory the kernel does not own in any typed sense. NO
//! typed handle can prove a liveness that does not exist — demanding one
//! would make the diagnostic unable to report the very condition it
//! exists to catch. The reference kernel's equivalents (show_task's
//! stack scans, KASAN's quarantine walks, the hang-task checker's task
//! dereferences) are the same shape; there, the whole tree is TCB.
//!
//! Containment: every edge below is a READ of at most 16 bytes at an
//! address handed to us by a diagnostic producer; callers are gated by
//! their module's cmdline flag / tracepoint (release builds default
//! OFF); no edge is reachable from a hot path that is measured by the
//! perf gate with the gates disarmed.

use crate::process::task::Task;

/// Adopt a possibly-stale task handle as a shared view.
///
/// INV-FOR-1 (stale adoption): `task` came from a diagnostic slot
/// (census tick, IRQ-pair record, softirq bracket) that captured a
/// live `*mut Task`; the task MAY since have exited. The view is used
/// read-only for fields that are not torn down until the task struct's
/// final put (pid, comm, state, preempt_count) or best-effort (the
/// reader tolerates garbage). The reference's hang-task checker makes
/// the same trade (tasklist_lock does not pin a refcount for
/// sched_show_task's dereferences).
#[cfg(any(feature = "debug-dlspin", feature = "x86_64"))]
pub(crate) fn adopt_task(task: *const Task) -> Option<&'static Task> {
    if task.is_null() {
        return None;
    }
    // SAFETY: INV-FOR-1 — read-only view of a possibly-freed task; the
    // callers treat every field read as best-effort diagnostics.
    Some(unsafe { &*task })
}

/// Stale task pid read (INV-FOR-1; the commonest hunt line).
pub(crate) fn t_pid(task: *const Task) -> u32 {
    // SAFETY: INV-FOR-1 — pid is stable for the struct's lifetime and
    // never torn down before the final put.
    unsafe { (*task).pid() }
}

/// View a captured `&'static Location` key (the panic-location tables
/// the syscost family keys its histograms by).
///
/// INV-FOR-3 (location key): `key` was stored from a real
/// `core::panic::Location` reference (whose storage is the binary's
/// rodata, machine-lifetime); the table only ever stores such values.
pub(crate) fn location(key: usize) -> &'static core::panic::Location<'static> {
    // SAFETY: INV-FOR-3 — the stored value is a rodata-backed Location
    // reference; the relabel adds no lifetime the value lacks.
    unsafe { &*(key as *const core::panic::Location<'static>) }
}

// ---------------------------------------------------------------------------
// 2026-11-27 mainline consolidation: this file (git mv'd from
// forensics_edges.rs per the edges->unsafe.rs naming decision) is now
// the dfx subsystem's ONE audited unsafe file. The arms below absorbed
// the last inline unsafe of the hunt/diagnostic modules (backtrace,
// memwatch, taskdump, pstore,
// ledger, mmforensics, oops, hung_task,
// mod) — all sixteen now zero-unsafe with file-level forbid. Existing
// INV-FOR-1..3 contracts are unchanged; the arms reuse those families
// or extend them with new numbers.
// ---------------------------------------------------------------------------

use crate::process::task_ref::TaskBorrow;

// ---------------------------------------------------------------------------
// INV-FOR-1 arms: the stale-task diagnostic read family (raw Task field
// reads behind one edge each; the reads are stable-field or best-effort
// per the adopt_task contract above).
// ---------------------------------------------------------------------------

/// Adopt a possibly-stale task handle as the typed short-read borrow
/// (INV-FOR-1: same adoption contract as [`adopt_task`], delivered
/// through `TaskBorrow`'s read-only guard).
pub(crate) fn task_borrow(p: *mut Task) -> Option<TaskBorrow> {
    // SAFETY: INV-FOR-1 — possibly-stale diagnostic adoption; callers
    // treat every field read as best-effort.
    unsafe { TaskBorrow::from_raw(p) }
}


// ---------------------------------------------------------------------------
// INV-FOR-2 arms: the raw word/slice access family (volatile reads and
// writes at diagnostic addresses; results are treated as data).
// ---------------------------------------------------------------------------

/// Volatile u64 read at `addr` (INV-FOR-2 general arm: the caller has
/// already window-checked the address — kernel linear map / registered
/// guard region / live task page; at most 8 bytes, result is data).
///
/// NMI-FAULT-SAFE (stack-align, 2026-12-04): routed through an
/// extable-covered probe read instead of a raw volatile load.  On an
/// unmapped/torn address, the fault handler's `fixup_exception()`
/// finds the exception-table entry and redirects to the safe return —
/// the read never faults into a nested delivery that could kill the
/// machine from NMI/IF=0 context.  The caller's `== 0`
/// chain-terminator checks naturally stop the walk.  A genuine 0 at a
/// VALID address is indistinguishable from a faulted read, which is
/// correct for the diagnostic walks (both mean "stop").
///
/// TRI-ARCH (critscan, 2026-12-04): routed through the per-arch
/// `probe_read_kernel_qword` (extable cores in each arch's uaccess
/// layer) so riscv64 and aarch64 build and get the same fault safety —
/// the previous routing (`arch_floor::x86_64::mpk::nmi_probe_read_qword`)
/// broke the riscv64/aarch64 builds (no such floor item on those
/// arches).
pub(crate) fn diag_read_qword(addr: usize) -> u64 {
    // critscan resolution (2026-12-04): the tri-arch per-arch probe
    // supersedes both earlier routings — the x86 floor's
    // nmi_probe_read_qword AND the non-x86 raw-volatile fallback (which
    // had no fault safety at all).  Every arch now gets the
    // extable-covered probe.
    crate::arch::uaccess::probe_read_kernel_qword(addr).unwrap_or(0)
}

/// Volatile u64 write at `addr` (INV-FOR-2 write arm: the caller owns
/// the destination — a canary page before RO arming, the pstore region
/// this boot owns, or the deliberate selftest guard smash).
pub(crate) fn diag_write_qword(addr: *mut u64, v: u64) {
    // SAFETY: INV-FOR-2 — single volatile write of caller-owned memory.
    unsafe { core::ptr::write_volatile(addr, v) }
}

/// View `len` bytes at `p` as a slice (INV-FOR-2 slice arm: the caller
/// proved the range — the pstore region bounds, the cmdline blob). The
/// result is read-only diagnostic data.
pub(crate) fn diag_bytes<'a>(p: *const u8, len: usize) -> &'a [u8] {
    // SAFETY: INV-FOR-2 — the range [p, p+len) is live mapped memory
    /// per the caller's bound; the borrow is read-only.
    unsafe { &*core::ptr::slice_from_raw_parts(p, len) }
}

/// General raw-reference adoption (INV-FOR-3 general arm): `p` names
/// machine-lifetime storage whose type the caller proves (a Location
/// key in rodata, a page descriptor inside the mapped vmemmap span, the
/// interrupted frame CURRENT_PT_REGS points at). Null is the caller's
/// check — this edge mirrors the raw deref it replaces.
pub(crate) fn raw_ref<T>(p: *const T) -> &'static T {
    // SAFETY: INV-FOR-3 — machine-lifetime typed storage; the relabel
    /// adds no lifetime the value lacks.
    unsafe { &*p }
}

// ---------------------------------------------------------------------------
// INV-FOR-4: the register/CSR diagnostic read family (pure system
// register reads — no memory access beyond the caller's own stack
// buffer; valid in any context the reader already runs in).
// ---------------------------------------------------------------------------

/// The current frame-pointer register (`s0`/`rbp`/`x29`), raw read
/// (INV-FOR-4: pure register read, nomem/nostack).
///
/// inline(always) is LOAD-BEARING on x86_64 (see
/// backtrace::current_frame_pointer): the asm must execute in the
/// CAPTURE SITE's frame, or `mov rbp` returns this helper's own frame
/// base — a stack address the next call overwrites. riscv64/aarch64
/// are register-reads of callee-saved s0/x29 (the caller's frame
/// pointer) either way.
#[inline(always)]
pub(crate) fn fp_read_raw() -> u64 {
    let fp: u64;
    #[cfg(feature = "riscv64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mv {}, s0", out(reg) fp, options(nomem, nostack)) };
    #[cfg(feature = "x86_64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) fp, options(nomem, nostack)) };
    #[cfg(feature = "aarch64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mov {}, x29", out(reg) fp, options(nomem, nostack)) };
    #[cfg(not(any(feature = "riscv64", feature = "x86_64", feature = "aarch64")))]
    {
        fp = 0;
    }
    fp
}

/// The stack pointer at the capture site (INV-FOR-4 family, same
/// frame-context contract as [`fp_read_raw`]: the read must execute in
/// the capture site's own frame). Consumer: the SMP handoff forensics
/// print in ap_entry64 (idle-on-wrong-bootstack face).
#[cfg(feature = "x86_64")]
#[inline(always)]
pub(crate) fn sp_read_raw() -> u64 {
    let sp: u64;
    #[cfg(feature = "riscv64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mv {}, sp", out(reg) sp, options(nomem, nostack)) };
    #[cfg(feature = "x86_64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack)) };
    #[cfg(feature = "aarch64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack)) };
    #[cfg(not(any(feature = "riscv64", feature = "x86_64", feature = "aarch64")))]
    {
        sp = 0;
    }
    sp
}

/// Volatile 8-byte kernel-memory read (INV-FOR-4 family: a forensics
/// reader, never a data path). Consumer: hbpwatch prints the value the
/// watched word holds at the #DB hit. Contract: `addr` is a kernel
/// direct-mapped or image address the caller already justified.
#[cfg(feature = "x86_64")]
#[inline]
pub(crate) fn read_u64_raw(addr: usize) -> u64 {
    // SAFETY: INV-FOR-4 — single volatile load from the caller's address.
    unsafe { core::ptr::read_volatile(addr as *const u64) }
}

/// The calling function's return address, raw read (INV-FOR-4; on
/// x86_64 `[rbp+8]` — frame pointers are forced on). inline(always)
/// for the same frame-context reason as [`fp_read_raw`].
#[inline(always)]
pub(crate) fn caller_ra_read_raw() -> u64 {
    let ra: u64;
    #[cfg(feature = "riscv64")]
    // SAFETY: INV-FOR-4 — pure register read.
    unsafe { core::arch::asm!("mv {}, ra", out(reg) ra, options(nomem, nostack)) };
    #[cfg(feature = "x86_64")]
    // SAFETY: INV-FOR-4 — [rbp+8] is this function's return address.
    unsafe { core::arch::asm!("mov {}, [rbp + 8]", out(reg) ra, options(nomem, nostack)) };
    #[cfg(feature = "aarch64")]
    // SAFETY: INV-FOR-4 — [x29+8] is the LR slot.
    unsafe { core::arch::asm!("ldr {}, [x29, 8]", out(reg) ra, options(nomem, nostack)) };
    #[cfg(not(any(feature = "riscv64", feature = "x86_64", feature = "aarch64")))]
    {
        ra = 0;
    }
    ra
}

/// Unwind one frame (INV-FOR-2 arm on the frame words: `fp` was
/// validated by the caller — kernel range, 8-aligned; the two word
/// reads are the standard unwind operation).
///
/// PER-ARCH SAVED-PAIR LAYOUTS (panic-chain lane, 2026-12-01: the old
/// single [fp]/[fp+8] body ran the x86_64 shape on every arch; on
/// riscv64 that reads two words of the CALLER'S frame — locals and
/// spills — so the walk chased data: the "second slot is a .rodata
/// data word" bug class, a spilled format-string pointer passing the
/// old plausibility gate and every panic reporting zero caller
/// information. The layouts below were pinned against disassembled
/// prologues of the force-frame-pointers build):
///
/// - riscv64: `addi sp,sp,-N; sd ra,N-8(sp); sd s0,N-16(sp); addi
///   s0,sp,N` — the saved pair sits BELOW the frame top: [fp-8] = this
///   frame's return address, [fp-0x10] = the caller's s0. (Same shape
///   memwatch::walk_fp_chain_raw and root rawframes_line already
///   carry.)
/// - x86_64: `push rbp; mov rbp,rsp` — [fp] = caller's rbp, [fp+8] = ra.
/// - aarch64: `stp x29,x30,[sp,#-16]!; mov x29,sp` — [fp] = caller's
///   x29, [fp+8] = saved lr (the x86_64 shape).
#[inline]
pub(crate) fn unwind_frame_raw(fp: u64) -> Option<(u64, u64)> {
    #[cfg(feature = "riscv64")]
    {
        // SAFETY: INV-FOR-2 — caller-validated frame reads. [fp-8] and
        // [fp-0x10] are the saved ra/s0 pair INSIDE the frame that `fp`
        // tops (readable whenever fp passed the plausibility gate).
        let ret_addr = unsafe { *((fp - 8) as *const u64) };
        let next_fp = unsafe { *((fp - 0x10) as *const u64) };
        if ret_addr == 0 {
            return None;
        }
        Some((ret_addr, next_fp))
    }
    #[cfg(not(feature = "riscv64"))]
    {
        // SAFETY: INV-FOR-2 — caller-validated frame-pointer reads (the
        // two raw word loads are the unsafe ops; the zero test is safe).
        // x86_64 and aarch64 share the [fp]/[fp+8] shape.
        let ret_addr = unsafe { *((fp + 8) as *const u64) };
        let next_fp = unsafe { *(fp as *const u64) };
        if ret_addr == 0 {
            return None;
        }
        Some((ret_addr, next_fp))
    }
}

/// Spill the integer registers into a dump array (INV-FOR-4: balanced
/// stack scratch / register stores only, no memory reads).
#[cfg(feature = "aarch64")]
pub(crate) fn save_regs_raw(regs: &mut [u64; 31]) {
    // SAFETY: INV-FOR-4 — register stores into the caller's buffer.
    unsafe {
        core::arch::asm!(
            "str x0, [{buf}, #0]",
            "str x1, [{buf}, #8]",
            "str x2, [{buf}, #16]",
            "str x3, [{buf}, #24]",
            "str x4, [{buf}, #32]",
            "str x5, [{buf}, #40]",
            "str x6, [{buf}, #48]",
            "str x7, [{buf}, #56]",
            "str x8, [{buf}, #64]",
            "str x9, [{buf}, #72]",
            "str x10, [{buf}, #80]",
            "str x11, [{buf}, #88]",
            "str x12, [{buf}, #96]",
            "str x13, [{buf}, #104]",
            "str x14, [{buf}, #112]",
            "str x15, [{buf}, #120]",
            "str x16, [{buf}, #128]",
            "str x17, [{buf}, #136]",
            "str x18, [{buf}, #144]",
            "str x19, [{buf}, #152]",
            "str x20, [{buf}, #160]",
            "str x21, [{buf}, #168]",
            "str x22, [{buf}, #176]",
            "str x23, [{buf}, #184]",
            "str x24, [{buf}, #192]",
            "str x25, [{buf}, #200]",
            "str x26, [{buf}, #208]",
            "str x27, [{buf}, #216]",
            "str x28, [{buf}, #224]",
            "str x29, [{buf}, #232]",
            "str x30, [{buf}, #240]",
            buf = in(reg) regs.as_mut_ptr(),
            options(nostack)
        );
    }
}

/// riscv64 twin (INV-FOR-4).
#[cfg(feature = "riscv64")]
pub(crate) fn save_regs_raw(regs: &mut [u64; 31]) {
    // SAFETY: INV-FOR-4 — register stores into the caller's buffer.
    unsafe {
        core::arch::asm!(
            "sd ra,  0*8({buf})",
            "sd sp,  1*8({buf})",
            "sd gp,  2*8({buf})",
            "sd tp,  3*8({buf})",
            "sd t0,  4*8({buf})",
            "sd t1,  5*8({buf})",
            "sd t2,  6*8({buf})",
            "sd s0,  7*8({buf})",
            "sd s1,  8*8({buf})",
            "sd a0,  9*8({buf})",
            "sd a1, 10*8({buf})",
            "sd a2, 11*8({buf})",
            "sd a3, 12*8({buf})",
            "sd a4, 13*8({buf})",
            "sd a5, 14*8({buf})",
            "sd a6, 15*8({buf})",
            "sd a7, 16*8({buf})",
            "sd s2, 17*8({buf})",
            "sd s3, 18*8({buf})",
            "sd s4, 19*8({buf})",
            "sd s5, 20*8({buf})",
            "sd s6, 21*8({buf})",
            "sd s7, 22*8({buf})",
            "sd s8, 23*8({buf})",
            "sd s9, 24*8({buf})",
            "sd s10, 25*8({buf})",
            "sd s11, 26*8({buf})",
            "sd t3, 27*8({buf})",
            "sd t4, 28*8({buf})",
            "sd t5, 29*8({buf})",
            "sd t6, 30*8({buf})",
            buf = in(reg) regs.as_mut_ptr(),
            options(nostack)
        );
    }
}

/// x86_64 twin (INV-FOR-4): spill the callee-saved GPRs (rbx is
/// reserved in LLVM, so push/spill/pop is the reliable way to read it).
#[cfg(feature = "x86_64")]
pub(crate) fn save_regs_raw(regs: &mut [u64; 31]) {
    // SAFETY: INV-FOR-4 — the pushes are balanced by the rsp
    // adjustment; only this stack scratch area is touched.
    unsafe {
        core::arch::asm!(
            "push rbx", "push rbp", "push r12", "push r13", "push r14", "push r15",
            "mov {rbx_v}, [rsp + 5*8]",
            "mov {rbp_v}, [rsp + 4*8]",
            "mov {r12_v}, [rsp + 3*8]",
            "mov {r13_v}, [rsp + 2*8]",
            "mov {r14_v}, [rsp + 1*8]",
            "mov {r15_v}, [rsp + 0*8]",
            "add rsp, 6*8",
            rbx_v = out(reg) regs[0],
            rbp_v = out(reg) regs[1],
            r12_v = out(reg) regs[2],
            r13_v = out(reg) regs[3],
            r14_v = out(reg) regs[4],
            r15_v = out(reg) regs[5],
            options(preserves_flags)
        );
    }
}

/// Read the trap CSRs (sstatus/scause/stval/sepc) as a tuple
/// (INV-FOR-4: pure CSR reads, valid in any context).
#[cfg(feature = "riscv64")]
pub(crate) fn trap_regs_read_raw() -> (u64, u64, u64, u64) {
    let (sstatus, scause, stval, sepc): (u64, u64, u64, u64);
    // SAFETY: INV-FOR-4 — pure system-register reads.
    unsafe {
        core::arch::asm!(
            "csrr {0}, sstatus",
            "csrr {1}, scause",
            "csrr {2}, stval",
            "csrr {3}, sepc",
            out(reg) sstatus, out(reg) scause, out(reg) stval, out(reg) sepc,
            options(nomem, nostack)
        );
    }
    (sstatus, scause, stval, sepc)
}

/// aarch64 twin (esr_el1/elr_el1/far_el1/spsr_el1) (INV-FOR-4).
#[cfg(feature = "aarch64")]
pub(crate) fn trap_regs_read_raw() -> (u64, u64, u64, u64) {
    let (esr, elr, far, spsr): (u64, u64, u64, u64);
    // SAFETY: INV-FOR-4 — pure system-register reads.
    unsafe {
        core::arch::asm!(
            "mrs {0}, esr_el1",
            "mrs {1}, elr_el1",
            "mrs {2}, far_el1",
            "mrs {3}, spsr_el1",
            out(reg) esr, out(reg) elr, out(reg) far, out(reg) spsr,
            options(nomem, nostack)
        );
    }
    (esr, elr, far, spsr)
}

/// The per-CPU magic word at `gs:[PC_MAGIC]` (INV-FOR-4 gs-data arm: a
/// plain data read of the active GS base — exactly what the trap stubs
/// do; the misdirection canary).
#[cfg(feature = "x86_64")]
pub(crate) fn percpu_magic_read() -> u64 {
    let v: u64;
    // SAFETY: INV-FOR-4 — %gs:PC_MAGIC data read of this CPU's PerCpu.
    unsafe {
        core::arch::asm!(
            "mov {0}, qword ptr gs:[{1}]",
            out(reg) v,
            const crate::arch::x86_64::smp::PC_MAGIC,
            options(nomem, nostack, preserves_flags)
        );
    }
    v
}


// ---------------------------------------------------------------------------
// INV-FOR-6: the raw-console and report-buffer family (the panic/oops
// print path runs with locks down; putchar_no_lock's own contract is
// the caller's context).
// ---------------------------------------------------------------------------

/// One raw console byte (INV-FOR-6: no locking, no allocation — the
/// caller is the panic/oops/diagnostic print path, locks already down).
#[inline]
pub(crate) fn console_put_raw(b: u8) {
    // SAFETY: INV-FOR-6 — the no-lock console primitive's own contract:
    /// caller runs in the locked-down diagnostic context.
    unsafe { crate::console::putchar_no_lock(b) }
}

/// Store one PFN->site attribution byte in the memwatch page table
/// (INV-FOR-2 ppage arm: the table is memwatch's own heap allocation,
/// `idx < PPAGE_TABLE_ENTRIES` guaranteed by tracked_index).
#[inline]
pub(crate) fn ppage_site_store(
    table: *mut [core::sync::atomic::AtomicU8; super::memwatch::PPAGE_TABLE_ENTRIES],
    idx: usize,
    v: u8,
) {
    // SAFETY: INV-FOR-2 — live memwatch table, in-bounds index.
    unsafe { (*table)[idx].store(v, core::sync::atomic::Ordering::Relaxed) }
}

/// Load one PFN->site attribution byte (INV-FOR-2 ppage arm, shared).
#[inline]
pub(crate) fn ppage_site_load(
    table: *mut [core::sync::atomic::AtomicU8; super::memwatch::PPAGE_TABLE_ENTRIES],
    idx: usize,
) -> u8 {
    // SAFETY: INV-FOR-2 — live memwatch table, in-bounds index.
    unsafe { (*table)[idx].load(core::sync::atomic::Ordering::Relaxed) }
}

/// The kernel root's low-half population census (INV-FOR-2 pgtable-walk
/// arm: read-only walk of the live root page table and its mapped
/// non-leaf tables — the same lock-free diagnostic discipline as the
/// mmforensics walks; a racing table write costs a stale entry in a
/// print). Returns (l1 non-leaf, l0 non-leaf, user leaves, min_va,
/// max_va).
pub(crate) fn kroot_pollution_scan() -> (u64, u64, u64, u64, u64) {
    let mut l1n = 0u64;
    let mut l0n = 0u64;
    let mut min_va = u64::MAX;
    let mut max_va = 0u64;
    let mut user_leaves = 0u64;
    // SAFETY: INV-FOR-2 — read-only diagnostic walk of the kernel root
    // and its mapped sub-tables (get_page_table_virt's arch contract:
    // ppn names a mapped page-table frame). Only the reference adoptions
    // and the sub-table dereferences are unsafe; the PTE tests and the
    // counters are safe.
    let root_ptr = core::ptr::addr_of!(crate::arch::mm::mmu_init::ROOT_PAGE_TABLE);
    let root = unsafe { &*root_ptr };
    for i in 0..2usize {
        let pte2 = root.get(i);
        if !pte2.is_valid() || pte2.is_leaf() {
            continue;
        }
        l1n += 1;
        let t1 = unsafe { crate::arch::mm::mmu_init::get_page_table_virt(pte2.ppn() << 12) };
        if t1.is_null() {
            continue;
        }
        for j in 0..512usize {
            let pte1 = unsafe { (*t1).get(j) };
            if !pte1.is_valid() {
                continue;
            }
            let va = ((i as u64) << 30) | ((j as u64) << 21);
            if va < min_va {
                min_va = va;
            }
            if va + (1 << 21) > max_va {
                max_va = va + (1 << 21);
            }
            if pte1.is_leaf() {
                if pte1.is_user() {
                    user_leaves += 1;
                }
                continue;
            }
            l0n += 1;
            let t0 = unsafe { crate::arch::mm::mmu_init::get_page_table_virt(pte1.ppn() << 12) };
            if t0.is_null() {
                continue;
            }
            for k in 0..512usize {
                let pte0 = unsafe { (*t0).get(k) };
                if pte0.is_valid() && pte0.is_leaf() && pte0.is_user() {
                    user_leaves += 1;
                }
            }
        }
    }
    (l1n, l0n, user_leaves, min_va, max_va)
}

// ---------------------------------------------------------------------------
// INV-FOR-9: the page-descriptor diagnostic family.
// ---------------------------------------------------------------------------

/// One snapshot of a page descriptor's diagnostic fields (INV-FOR-9):
/// returns (refcount, on_freelist, reserved, anon, cow, mapped, lru).
/// The caller null-checked pfn_to_page upstream.
pub(crate) fn page_diag_read(
    page: *const super::super::mm::page_desc::Page,
) -> (i32, bool, bool, bool, bool, bool, bool) {
    use super::super::mm::page_desc::PageFlag;
    // SAFETY: INV-FOR-9 — in-span descriptor; the reference adoption is
    // the unsafe op, the flag loads that follow are safe (&Page methods).
    let p = unsafe { &*page };
    (
        p.refcount(),
        p.test_flag(PageFlag::OnFreelist),
        p.is_reserved(),
        p.is_anonymous(),
        p.is_cow(),
        p.is_mapped(),
        p.test_flag(PageFlag::Lru),
    )
}

/// One page-descriptor flag snapshot for the mmforensics capture report
/// (INV-FOR-9 capture arm): returns (refcount, mapcount, order, mapped,
/// type-as-u32, mapping, index) — the tuple the desc: line prints. The
/// named-flag bits are read via [`page_diag_flags`].
pub(crate) fn page_diag_words(
    page: *const super::super::mm::page_desc::Page,
) -> (i32, i32, u32, bool, u32, usize, usize) {
    // SAFETY: INV-FOR-9 — in-span descriptor, read-only snapshot (the
    // reference adoption is the unsafe op).
    let p = unsafe { &*page };
    (
        p.refcount(),
        p.mapcount(),
        p.order() as u32,
        p.is_mapped(),
        p.page_type() as u32,
        p.mapping() as usize,
        p.index(),
    )
}

/// The named flag bits of one descriptor (INV-FOR-9 capture arm): 8
/// bools in mmforensics' print order (OnFreelist, OnPcp, Lru, Anonymous,
/// Dirty, UpToDate, Reserved, Active).
pub(crate) fn page_diag_flags(
    page: *const super::super::mm::page_desc::Page,
) -> [bool; 8] {
    use super::super::mm::page_desc::PageFlag;
    // SAFETY: INV-FOR-9 — in-span descriptor, read-only snapshot (the
    // reference adoption is the unsafe op).
    let p = unsafe { &*page };
    [
        p.test_flag(PageFlag::OnFreelist),
        p.test_flag(PageFlag::OnPcp),
        p.test_flag(PageFlag::Lru),
        p.test_flag(PageFlag::Anonymous),
        p.test_flag(PageFlag::Dirty),
        p.test_flag(PageFlag::UpToDate),
        p.test_flag(PageFlag::Reserved),
        p.test_flag(PageFlag::Active),
    ]
}

// ---------------------------------------------------------------------------
// INV-FOR-10: the dfx page-table diagnostic read (the ONE audited
// PageTableWalker edge for the dfx family — moved from debug/mod.rs's
// walk_read; INV-DFXWALK-1: `root` is the diagnosed task's own mm root
// and the read is read-only through the linear map).
// ---------------------------------------------------------------------------

/// Read one `T: Copy` through a task's page tables (INV-FOR-10).
#[cfg(feature = "dfx-futex-trace")]
pub(crate) fn dfx_walk_read_raw<T: Copy>(root: u64, va: u64) -> Option<T> {
    use crate::arch::mm::memory_layout::{phys_to_virt, PhysAddr};
    use crate::arch::mm::mm_ops::PageTableWalker;
    // SAFETY: INV-FOR-10 — the backend walk is the arch contract
    // (caller holds the address space), and the linear map covers all
    // of RAM for a read-only diagnostic access.
    let (ppn, _) = unsafe { PageTableWalker::walk(root, va) }?;
    let base = phys_to_virt(PhysAddr((ppn << 12) as u64));
    // SAFETY: INV-FOR-10 — in-frame offset read of the diagnosed
    // address space.
    Some(unsafe {
        core::ptr::read_volatile((base.as_usize() + (va & 0xfff) as usize) as *const T)
    })
}

// ---------------------------------------------------------------------------
// INV-FOR-11: the pstore ramoops capture family (the dying boot's
// bounded copy into the reserved, mapped, owned region).
// ---------------------------------------------------------------------------

/// Write the pstore record into the ramoops region: bounded copies of
/// the identity head and the sink bytes, the printk ring tail formatted
/// straight into the remaining space, then the header with magic LAST.
/// Returns the record length (INV-FOR-11: the region is reserved RAM
/// owned by this dying boot — the other CPUs are already stopped or on
/// their way; a racing capture at worst interleaves bytes — the record
/// is a forensic artifact, not a protocol).
pub(crate) fn pstore_capture_write(
    virt: *mut u8,
    kind: u32,
    head: &[u8],
    sink_bytes: &[u8],
) -> usize {
    use core::ptr::copy_nonoverlapping;
    use super::pstore::{RecordHeader, PSTORE_RAM_SIZE, MAGIC, VERSION};
    let hdr_size = core::mem::size_of::<RecordHeader>();
    // SAFETY: INV-FOR-11 — dying-boot-owned reserved region; bounded
    // writes below never pass `limit`. Only the pointer arithmetic
    // (ptr::add), the raw copies/slice adoption and the volatile header
    // stores are unsafe; the budget math and the closure plumbing are
    // safe.
    let budget = PSTORE_RAM_SIZE - hdr_size;
    let limit = virt.addr() + hdr_size + budget;
    let mut dst = unsafe { virt.add(hdr_size) };
    let mut write = |src: &[u8]| {
        let take = src.len().min(limit - dst.addr());
        unsafe { copy_nonoverlapping(src.as_ptr(), dst, take) };
        dst = unsafe { dst.add(take) };
    };

    // 1. The identity head.
    write(head);

    // 2. The staged report — the static sink, pre-reconstructed
    // ring-wise by the caller (atomic loads).
    write(b"--- report (as printed) ---\n");
    write(sink_bytes);

    // 3. The console tail, formatted straight into the region's
    // remaining space (try-lock inside — a stopped CPU may hold the
    // printk ring; the panic path must never wait).
    if dst.addr() < limit {
        let tail = unsafe { core::slice::from_raw_parts_mut(dst, limit - dst.addr()) };
        let n = crate::printk::ring_tail_into(tail);
        dst = unsafe { dst.add(n) };
    }
    let length = dst.addr() - virt.addr() - hdr_size;

    // Header last-word-first: everything but the magic now, magic
    // LAST — a crash inside this function must not leave a record
    // the next boot would trust halfway.
    let hdr = virt as *mut RecordHeader;
    unsafe {
        core::ptr::write_volatile(&mut (*hdr).version, VERSION);
        core::ptr::write_volatile(
            &mut (*hdr).jiffies,
            crate::drivers::timer::get_jiffies() as u32,
        );
        core::ptr::write_volatile(&mut (*hdr).kind, kind);
        core::ptr::write_volatile(&mut (*hdr)._reserved, [0; 2]);
        core::ptr::write_volatile(&mut (*hdr).length, length as u32);
        core::ptr::write_volatile(&mut (*hdr).magic, MAGIC);
    }
    length
}

// ---------------------------------------------------------------------------
// INV-FOR-1/2 extension arms.
// ---------------------------------------------------------------------------
