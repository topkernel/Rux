//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! ptrace — process tracing (P1: strace/gdb foundation)
//!
//! Supported operations:
//! - PTRACE_TRACEME / PTRACE_ATTACH / PTRACE_DETACH
//! - PTRACE_PEEKTEXT / PEEKDATA / PEEKUSR (read target memory / registers
//!   through the TARGET's page tables — same discipline as procfs
//!   read_target_user_mm)
//! - PTRACE_POKETEXT / POKEDATA / POKEUSR
//! - PTRACE_GETREGSET / SETREGSET (NT_PRSTATUS) and the legacy
//!   GETREGS/SETREGS form. The register set is the one the tracer's ABI
//!   defines: on x86_64 `struct user_regs_struct` (27 × u64: the 21 frame
//!   words, fs_base, gs_base, ds, es, fs, gs); on riscv64 the first 32
//!   words of PtRegs (pc, ra, sp, gp, tp, t0..t6, s0..s11, a0..a7).
//! - PTRACE_CONT / PTRACE_SINGLESTEP. x86_64 steps with the trap flag
//!   (the #DB handler reports SIGTRAP). RISC-V has no hardware single-step:
//!   SINGLESTEP displaces the instruction at the tracee's epc with a
//!   temporary EBREAK and reports SIGTRAP from the trap handler, which
//!   restores the displaced instruction (see trap.rs handle_breakpoint).
//! - PTRACE_KILL, PTRACE_SETOPTIONS, PTRACE_GETSIGINFO / SETSIGINFO
//!
//! Explicitly out of scope: PTRACE_SYSCALL (syscall interception),
//! hardware watchpoints, PTRACE_SEIZE/LISTEN/INTERRUPT, multithreaded
//! attach (only the addressed thread is traced).
//!
//! Design notes:
//! - The tracee relationship is stored as `tracer_pid` on the tracee (not a
//!   raw Task pointer): a tracer that exits would leave a dangling pointer
//!   behind, while a stale pid is validated by every lookup.
//! - A traced task intercepts EVERY delivered signal (except SIGKILL) in
//!   do_signal(): instead of running the disposition it enters
//!   group-stop-like STOPPED state and wakes the tracer with SIGCHLD. The
//!   signal is dequeued into task.ptrace_siginfo so PTRACE_CONT(data=0)
//!   swallows it and CONT(data=sig) re-injects it.
//! - Tracee stops use the regular STOPPED state + stop_reported=false, so
//!   the existing wait4 WUNTRACED/WIFSTOPPED machinery reports them without
//!   modification (works when the tracer is the tracee's real parent — the
//!   TRACEME and fork+ATTACH usage patterns; ATTACH to an unrelated process
//!   stops the tracee but wait4 cannot reap it, matching no-reparent
//!   simplicity).

#![forbid(unsafe_code)]
use crate::process::task::Task;
use crate::signal::{SigInfo, Signal};
use crate::syscall::SyscallArgs;

// ==================== ptrace request numbers (asm-generic) ====================

pub const PTRACE_TRACEME: u32 = 0;
pub const PTRACE_PEEKTEXT: u32 = 1;
pub const PTRACE_PEEKDATA: u32 = 2;
pub const PTRACE_PEEKUSR: u32 = 3;
pub const PTRACE_POKETEXT: u32 = 4;
pub const PTRACE_POKEDATA: u32 = 5;
pub const PTRACE_POKEUSR: u32 = 6;
pub const PTRACE_CONT: u32 = 7;
pub const PTRACE_KILL: u32 = 8;
pub const PTRACE_SINGLESTEP: u32 = 9;
pub const PTRACE_GETREGS: u32 = 12;
pub const PTRACE_SETREGS: u32 = 13;
pub const PTRACE_ATTACH: u32 = 16;
pub const PTRACE_DETACH: u32 = 17;
pub const PTRACE_SETOPTIONS: u32 = 0x4200;
pub const PTRACE_GETSIGINFO: u32 = 0x4202;
pub const PTRACE_SETSIGINFO: u32 = 0x4203;
pub const PTRACE_GETREGSET: u32 = 0x4204;
pub const PTRACE_SETREGSET: u32 = 0x4205;

/// NT_PRSTATUS note type (elf.h).
pub const NT_PRSTATUS: u32 = 1;

/// Size of the general-purpose register set a tracer sees.
/// x86_64: the reference's `struct user_regs_struct`, 27 × u64 (the 21
/// frame words r15..ss, then fs_base, gs_base, ds, es, fs, gs).
/// riscv64 / aarch64: the first 32 words of the trap frame.
#[cfg(feature = "x86_64")]
pub const GREGSET_BYTES: usize = 27 * 8;
#[cfg(not(feature = "x86_64"))]
pub const GREGSET_BYTES: usize = 32 * 8;

/// EBREAK instruction encoding (used by PTRACE_SINGLESTEP on the
/// architectures without a trap flag).
#[cfg(not(feature = "x86_64"))]
pub const EBREAK_INSN: u64 = 0x0010_0073;

/// The user area a tracer reads through PTRACE_PEEKUSR, in bytes. Its
/// first GREGSET_BYTES are the register set. On x86_64 the reference's
/// `struct user` (asm/user_64.h) goes on with the FP state and the
/// segment fields to u_debugreg[8] at offset 848 and ends at 928: the
/// debug registers are read and written there (`get_debugreg`,
/// `set_debugreg`), and a request past the end is EIO.
#[cfg(feature = "x86_64")]
pub const USER_SIZE: usize = 928;
#[cfg(not(feature = "x86_64"))]
pub const USER_SIZE: usize = GREGSET_BYTES;

/// offsetof(struct user, u_debugreg[0]) on x86_64.
#[cfg(feature = "x86_64")]
const U_DEBUGREG: usize = 848;
/// DR6 with no trap latched: the reference's DR6_RESERVED.
#[cfg(feature = "x86_64")]
const DR6_RESERVED: u64 = 0xffff_0ff0;
/// The bits of DR7 the processor reserves (10 to 15, and 32 and up). A
/// write of DR7 is decoded without them; the register keeps the value as
/// it was written (the reference's DR_CONTROL_RESERVED).
#[cfg(feature = "x86_64")]
const DR_CONTROL_RESERVED: u64 = 0xffff_ffff_0000_fc00;

const EPERM: i64 = 1;
const ESRCH: i64 = 3;
const EIO: i64 = 5;
const EFAULT: i64 = 14;
const EINVAL: i64 = 22;

// ==================== permission helpers ====================

/// ptrace_may_access (minimal): same-uid credentials or CAP_SYS_PTRACE.
pub fn ptrace_may_access(target_cred: &crate::process::task::Cred) -> bool {
    if let Some(cur) = crate::sched::current() {
        // SAFETY: current is the running task; cred() is immutable.
        let cred = crate::process::edges::borrow_task(cur as *mut Task).cred();
        if cred.euid == 0
            || cred.euid == target_cred.euid
            || cred.uid == target_cred.uid
        {
            return true;
        }
    }
    crate::security::capable(crate::security::CAP_SYS_PTRACE)
}

// ==================== target memory access ====================

/// Read one word of target user memory at `addr`.
///
/// If the page is not present, a read fault is driven on the TARGET's mm
/// first (this is what makes PEEKTEXT work on demand-paged, not-yet-loaded
/// text). Returns None when the address is unmapped/unreadable.
pub fn read_target_word(task: *mut Task, addr: u64) -> Option<u64> {
    use crate::arch::mm::{phys_to_virt, PhysAddr};

    // Word must not straddle a page boundary (simplification: callers peek
    // aligned instruction/data words).
    if addr & 0o7 != 0 {
        return None;
    }
    let page_fault_addr = addr & !0xFFFu64;

    // task is pinned by the caller (sys_ptrace) for the call.
    {
        let mm = crate::process::edges::borrow_task(task).address_space_arc()?;

        if crate::process::edges::ptrace_translate(&mm, page_fault_addr).is_none() {
            // Fault the page in through the target's mm (file-backed VMAs
            // are filled from their pinned File, anonymous ones zeroed).
            let r = crate::arch::mm::handle_mm_fault(
                &mm,
                crate::arch::mm::VirtAddr::new(page_fault_addr),
                crate::arch::mm::FaultFlags::READ,
            );
            if !matches!(
                r,
                crate::arch::mm::MmFaultResult::Handled
            ) {
                return None;
            }
        }

        let (phys, page_len) = crate::process::edges::ptrace_translate(&mm, addr)?;
        let off = (addr & (page_len - 1)) as usize;
        if off + 8 > page_len as usize {
            return None;
        }
        // Kernel linear map of a user page of the target
        // (INV-PROC-PTRACE-MEM-1).
        Some(crate::process::edges::ptrace_read_word(
            phys_to_virt(PhysAddr::new(phys + off as u64)).0 as usize,
        ))
    }
}

/// Write one word into target user memory at `addr`.
///
/// The write goes through the kernel linear mapping, so it bypasses the
/// target PTE write permission (this is exactly what a debugger needs to
/// plant breakpoints in R+X text). Flushes the D-cache-coherent TLB/I-cache
/// afterwards so the tracee sees the new bytes.
pub fn write_target_word(task: *mut Task, addr: u64, value: u64) -> bool {
    use crate::arch::mm::{phys_to_virt, PhysAddr};

    if addr & 0o7 != 0 {
        return false;
    }
    let page_fault_addr = addr & !0xFFFu64;

    // task is pinned by the caller (sys_ptrace) for the call.
    {
        let mm = match crate::process::edges::borrow_task(task).address_space_arc() {
            Some(m) => m,
            None => return false,
        };

        if crate::process::edges::ptrace_translate(&mm, page_fault_addr).is_none() {
            let r = crate::arch::mm::handle_mm_fault(
                &mm,
                crate::arch::mm::VirtAddr::new(page_fault_addr),
                crate::arch::mm::FaultFlags::READ,
            );
            if !matches!(r, crate::arch::mm::MmFaultResult::Handled) {
                return false;
            }
        }

        let (phys, page_len) = match crate::process::edges::ptrace_translate(&mm, addr) {
            Some(v) => v,
            None => return false,
        };
        let off = (addr & (page_len - 1)) as usize;
        if off + 8 > page_len as usize {
            return false;
        }
        // Kernel linear map of a user page of the target
        // (INV-PROC-PTRACE-MEM-1).
        crate::process::edges::ptrace_write_word(
            phys_to_virt(PhysAddr::new(phys + off as u64)).0 as usize,
            value,
        );
        // Coherent ordering: make the store visible before any fetch on
        // any hart (text writes — POKETEXT breakpoints).
        crate::process::edges::ptrace_flush_icache(addr);
        true
    }
}

/// process_vm_readv/writev core: copy `len` bytes between a KERNEL buffer
/// `kbuf` and the TARGET task's user address `remote` (`to_remote` picks
/// the direction). Returns the number of bytes moved for this call; a
/// short count means the first unmapped/protected page stopped the copy.
/// Err(EFAULT) when nothing at all could be moved (bad start address,
/// PROT_NONE VMA, or a fault-in that did not resolve).
///
/// Shares the PEEK/POKE machinery: translate() walks the target's page
/// table, absent pages fault in through the target's own mm (demand-paged
/// text works), and the data path is the kernel linear map. The VMA
/// permission gate runs FIRST for every page: a PROT_NONE mapping keeps
/// a present V-only PTE (see handle_mm_fault), so the page walk alone
/// would happily copy through it.
pub fn process_vm_copy(
    task: *mut Task,
    remote: u64,
    kbuf: *mut u8,
    len: usize,
    to_remote: bool,
) -> Result<usize, i32> {
    use crate::arch::mm::{phys_to_virt, PhysAddr};

    if len == 0 {
        return Ok(0);
    }
    // task is pinned by the caller for the whole call; the mm Arc keeps
    // the address space alive even if the target exits mid-copy.
    let mm = match crate::process::edges::borrow_task(task).address_space_arc() {
        Some(m) => m,
        None => return Err(14), // EFAULT: kernel-thread style target
    };

    let mut done = 0usize;
    let mut r = remote;
    let mut k = kbuf;
    let mut remaining = len;
    while remaining > 0 {
        // VMA gate: the covering mapping must permit this direction.
        let vma = mm.find_vma(crate::mm::page::VirtAddr::new(r as usize));
        let permitted = match vma.as_ref() {
            Some(v) => {
                if to_remote {
                    v.flags().is_writable()
                } else {
                    v.flags().is_readable()
                }
            }
            None => false,
        };
        if !permitted {
            break;
        }
        let page = r & !0xFFFu64;
        // SAFETY: translate only reads the target's page tables.
        if crate::process::edges::ptrace_translate(&mm, page).is_none() {
            let fl = if to_remote {
                crate::arch::mm::FaultFlags::WRITE
            } else {
                crate::arch::mm::FaultFlags::READ
            };
            let res = crate::arch::mm::handle_mm_fault(
                &mm,
                crate::arch::mm::VirtAddr::new(page),
                fl,
            );
            if !matches!(res, crate::arch::mm::MmFaultResult::Handled) {
                break;
            }
        }
        // SAFETY: translate only reads the target's page tables.
        let (phys, page_len) = match crate::process::edges::ptrace_translate(&mm, r) {
            Some(v) => v,
            None => break,
        };
        let off = (r & (page_len - 1)) as usize;
        let chunk = core::cmp::min(remaining, page_len as usize - off);
        // dst points into the kernel linear map of the target's user
        // page; kbuf is a kernel buffer supplied by the caller
        // (INV-PROC-PTRACE-MEM-1).
        let lin = phys_to_virt(PhysAddr::new(phys + off as u64)).0 as *mut u8;
        crate::process::edges::ptrace_copy_chunk(lin, k, chunk, to_remote);
        r += chunk as u64;
        k = k.wrapping_add(chunk);
        done += chunk;
        remaining -= chunk;
    }
    if done == 0 {
        return Err(14); // EFAULT
    }
    Ok(done)
}

// ==================== gregset access ====================

// ==================== debug registers (x86_64) ====================

/// The debug registers of a task as ptrace keeps them: `u_debugreg[8]`.
#[cfg(feature = "x86_64")]
pub type DebugRegs = [core::sync::atomic::AtomicU64; 8];

/// u_debugreg[n] as PTRACE_PEEKUSR answers it (the reference's
/// ptrace_get_debugreg): an address register holds what was written to it,
/// or 0; there is no DR4 or DR5 and both read 0; DR6 holds what was
/// written, with its reserved bits when nothing was; DR7 holds what was
/// written.
#[cfg(feature = "x86_64")]
pub(crate) fn get_debugreg(dr: &DebugRegs, n: usize) -> u64 {
    use core::sync::atomic::Ordering;
    match n {
        0..=3 => dr[n].load(Ordering::Acquire),
        6 => dr[6].load(Ordering::Acquire) ^ DR6_RESERVED,
        7 => dr[7].load(Ordering::Acquire),
        _ => 0,
    }
}

/// Whether DR7 can hold `val` for the address registers in `dr` (the
/// reference's ptrace_write_dr7 through its breakpoints): an enabled
/// breakpoint needs a type the processor has, an execute breakpoint is
/// one byte, and a data breakpoint is 1, 2, 4 or 8 bytes. The control
/// bits of a breakpoint are looked at when it is enabled or when its
/// address was written.
#[cfg(feature = "x86_64")]
fn dr7_is_valid(dr: &DebugRegs, val: u64) -> bool {
    use core::sync::atomic::Ordering;
    let data = val & !DR_CONTROL_RESERVED;
    for i in 0..4 {
        let enabled = (data >> (2 * i)) & 0x3 != 0;
        let written = dr[i].load(Ordering::Acquire) != 0;
        if !enabled && !written {
            continue;
        }
        // Per breakpoint: two bits of type at 16 + 4 * i, then two of length.
        let control = (data >> (16 + 4 * i)) & 0xf;
        let (len, kind) = (control & 0xc, control & 0x3);
        let ok = match kind {
            0 => len == 0, // execute: one byte
            1 | 3 => true, // write, or read and write
            _ => false,    // 2: I/O, which the processor does not have
        };
        if !ok {
            return false;
        }
    }
    true
}

/// The value a tracer writes to u_debugreg[n] of a traced task (the
/// reference's ptrace_set_debugreg): 0, or -EINVAL and -EIO. A breakpoint
/// address must be a user address: the reference registers the breakpoint
/// for user space only and answers EINVAL. DR6 is taken as it comes. A DR7
/// that fails `dr7_is_valid` leaves the register as it was. There is no
/// DR4 and no DR5.
#[cfg(feature = "x86_64")]
pub(crate) fn set_debugreg(dr: &DebugRegs, n: usize, val: u64) -> i64 {
    use core::sync::atomic::Ordering;
    match n {
        0..=3 => {
            if val >= crate::arch::x86_64::mm::memory_layout::TASK_SIZE as u64 {
                return -EINVAL;
            }
            dr[n].store(val, Ordering::Release);
            0
        }
        6 => {
            dr[6].store(val ^ DR6_RESERVED, Ordering::Release);
            0
        }
        7 => {
            if !dr7_is_valid(dr, val) {
                return -EINVAL;
            }
            dr[7].store(val, Ordering::Release);
            0
        }
        _ => -EIO,
    }
}

// ==================== stop / notify machinery ====================

/// Stop a traced task for its tracer: enter STOPPED, record the stop
/// signal + siginfo, wake the tracer with SIGCHLD.
///
/// Called from the tracee's own context (do_signal / trap handler), so the
/// trap frame is quiescent once the task schedules away. The stop PARKS
/// the task (schedule loop) until the tracer resumes it (PTRACE_CONT /
/// DETACH) or a signal arrives — Linux ptrace_stop() discipline.
///
/// `task` is the current (about to stop) task.
pub fn ptrace_stop(task: *mut Task, sig: i32, info: SigInfo) {
    use crate::process::task::TaskState;

    // task is current (INV-PROC-BORROW-1's current-task arm).
    {
        let t = crate::process::edges::borrow_task_mut(task);
        t.set_ptrace_siginfo(info);
        t.set_stop_signal(sig);
        t.stop_reported().store(false, core::sync::atomic::Ordering::Release);
        t.set_state(TaskState::new(TaskState::STOPPED));
        // Every trap clears the stop an attach asked for (the reference
        // clears JOBCTL_TRAP_STOP here, after the task is traced): the
        // tracer that waits in its attach goes by the wake below.
        t.set_ptrace_trap_stop(false);

        let tracer_pid = t.tracer_pid();
        if tracer_pid != 0 {
            // Tracer visibility. SIGCHLD alone is NOT reliable: its default
            // disposition is SIG_IGN (send_signal discards it for tracers
            // without a handler), so the waitqueue wake below is the real
            // notifier — it unblocks a tracer parked in wait4/waitid
            // exactly like the exit path's wake_group_chldexit.
            let _ = crate::signal::send_signal(tracer_pid, Signal::SIGCHLD as i32);
            if let Some(tr) = crate::process::task_ref::TaskRef::lookup(tracer_pid) {
                crate::process::exit::wake_group_chldexit(&tr);
                crate::signal::signal_wake_up(tr.as_ptr());
            }
        }
        // Park in the stop until resumed. The old code only set
        // need_resched and relied on the (disabled) trap-exit preemption
        // check, so a traced task never actually stopped.
        crate::signal::park_stopped_task(task);
    }
}

/// Withdraw the stop an attach asked of `task`, and wake a tracer that
/// waits in its attach for it (the reference clears JOBCTL_TRAP_STOP and
/// JOBCTL_TRAPPING when a continue, a fatal signal or the tracer's death
/// comes first, or when the tracer resumes the task).
pub(crate) fn clear_trap_stop(task: *mut Task) {
    let t = crate::process::edges::borrow_task(task);
    if !t.ptrace_trap_stop() {
        return;
    }
    let tracer_pid = t.tracer_pid();
    t.set_ptrace_trap_stop(false);
    drop(t);
    if let Some(tr) = crate::process::task_ref::TaskRef::lookup(tracer_pid) {
        crate::process::exit::wake_group_chldexit(&tr);
        crate::signal::signal_wake_up(tr.as_ptr());
    }
}

/// The tracer (the running task) sleeps until the task it attached to
/// while that task was stopped is stopped for it (the reference's
/// wait_on_bit on JOBCTL_TRAPPING, killable). ptrace_stop clears the
/// request and wakes the child-exit queue of the tracer; so does
/// clear_trap_stop. A task that died, or a fatal signal for the tracer,
/// ends the wait. A tracer without a child-exit queue does not wait.
fn wait_for_trap_stop(tracer: *mut Task, target: *mut Task) {
    let Some(me) = crate::sched::current() else {
        return;
    };
    let Some(queue) = me.chldexit_queue() else {
        return;
    };
    loop {
        {
            let t = crate::process::edges::borrow_task(target);
            let gone = !t.ptrace_trap_stop() || t.state().is_dead();
            drop(t);
            if gone || crate::signal::fatal_signal_pending() {
                return;
            }
        }
        queue.prepare_to_wait(tracer, false, true);
        // Re-check after registering (the lost-wakeup discipline).
        let gone = {
            let t = crate::process::edges::borrow_task(target);
            let gone = !t.ptrace_trap_stop() || t.state().is_dead();
            drop(t);
            gone
        };
        if gone {
            queue.finish_wait(tracer);
            return;
        }
        // R54: re-arm IRQs across the schedule so timers and IPIs reach
        // this CPU.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
        queue.finish_wait(tracer);
    }
}

// ==================== syscall entry ====================

/// sys_ptrace — main dispatcher.
pub fn sys_ptrace(args: SyscallArgs) -> i64 {
    let request = args[0] as u32;
    let pid = args[1] as u32;
    let addr = args[2];
    let data = args[3];

    // SAFETY: sched::current() returns the running task or None.
    let current = match crate::sched::current() {
        Some(c) => c as *mut Task,
        None => return -ESRCH,
    };
    // SAFETY: dereferenced below only after null check.
    let my_pid = crate::process::edges::borrow_task(current as *mut Task).pid();

    // ---- PTRACE_TRACEME: no target lookup ----
    if request == PTRACE_TRACEME {
        if pid != 0 {
            return -EINVAL;
        }
        // Linux: a task that is already being traced may not TRACEME again
        // (LTP ptrace03 "process which is already been traced" expects EPERM).
        // SAFETY: tracer_pid is an atomic field.
        if crate::process::edges::borrow_task(current as *mut Task).tracer_pid() != 0 {
            return -EPERM;
        }
        // Future stops of THIS task are reported to its real parent.
        // SAFETY: parent_ptr returns the real parent or None; the
        // parent link is a live task (tree discipline, INV-PROC-BORROW-1).
        let ppid = crate::process::edges::borrow_task(current as *mut Task).parent_ptr().map(|p| crate::process::edges::borrow_task_shared(p).pid()).unwrap_or(0);
        if ppid == 0 {
            return -ESRCH;
        }
        // SAFETY: tracer_pid is an atomic field.
        crate::process::edges::borrow_task(current as *mut Task).set_tracer_pid(ppid);
        return 0;
    }

    // ---- all other requests operate on a pinned target ----
    // SAFETY: pinned lookup keeps the Task alive until task_put below.
    let target = crate::process::pid_hash::pid_hash_lookup_pinned(pid);
    if target.is_null() {
        return -ESRCH;
    }
    let ret = dispatch_request(current, my_pid, target, request, addr, data);
    // SAFETY: release the pin taken above.
    crate::process::task::Task::task_put(target);
    ret
}

/// The result of a peek request (`PTRACE_PEEKTEXT`, `PTRACE_PEEKDATA`,
/// `PTRACE_PEEKUSER`): the word goes to the tracer's buffer through `store`
/// and the request's result is 0. The reference returns `put_user(word, data)`
/// (`generic_ptrace_peekdata`, the x86 `ptrace_peekusr`).
///
/// The word itself is never the result. The tracer's libc reads a result in
/// -4095..-1 as -errno, so a word such as a saved -1 on the traced stack came
/// back as a failed read, and a debugger stopped its stack walk there. A
/// buffer that is null or cannot be written is EFAULT; a word that cannot be
/// read is EIO.
pub(crate) fn peek_result(word: Option<u64>, data: u64, store: impl FnOnce(usize, u64) -> bool) -> i64 {
    match word {
        Some(word) => {
            if data == 0 || !crate::arch::uaccess::access_ok(data as usize, 8) {
                return -EFAULT;
            }
            if store(data as usize, word) {
                0
            } else {
                -EFAULT
            }
        }
        None => -EIO,
    }
}

fn dispatch_request(
    _current: *mut Task,
    my_pid: u32,
    target: *mut Task,
    request: u32,
    addr: u64,
    data: u64,
) -> i64 {
    use crate::arch::uaccess_safe as ua;
    use crate::arch::uaccess::access_ok;

    // SAFETY: target is pinned for the whole call.
    let is_stopped = crate::process::edges::borrow_task(target).state().contains(crate::process::task::TaskState::STOPPED);

    if request == PTRACE_ATTACH {
        if target == _current {
            return -EPERM;
        }
        // SAFETY: cred is immutable.
        let cred = crate::process::edges::borrow_task(target).cred().clone();
        if !ptrace_may_access(&cred) {
            return -EPERM;
        }
        let cur_tracer = crate::process::edges::borrow_task(target).tracer_pid();
        if cur_tracer != 0 && cur_tracer != my_pid {
            return -EPERM; // already traced by someone else
        }
        {
            let t = crate::process::edges::borrow_task(target);
            // SAFETY: atomics.
            t.set_tracer_pid(my_pid);
            // Stop the tracee: queue SIGSTOP — do_signal() sees tracer_pid set
            // and routes it to ptrace_stop instead of the default stop.
            // SAFETY: pending set is lock-protected.
            t.pending.add(Signal::SIGSTOP as i32);
            // A task that is stopped already leaves its stop for a trace
            // stop, whatever its signal mask holds (the reference's
            // JOBCTL_TRAP_STOP): without the request a task that has
            // SIGSTOP blocked would sleep on, and the tracer's next
            // request would find nothing stopped.
            if is_stopped {
                t.set_ptrace_trap_stop(true);
            }
        }
        crate::signal::signal_wake_up(target);
        if is_stopped {
            // The reference's JOBCTL_TRAPPING: the attach returns once the
            // task is stopped for its tracer, so the next request of the
            // tracer finds it stopped (LTP ptrace08 and ptrace10 attach to
            // a task that raised SIGSTOP and write its registers at once;
            // the first write answered ESRCH).
            wait_for_trap_stop(_current, target);
        }
        return 0;
    }

    // Everything else requires the caller to be the configured tracer.
    if crate::process::edges::borrow_task(target).tracer_pid() != my_pid {
        return -ESRCH;
    }

    match request {
        PTRACE_DETACH => {
            // Resume and forget the tracing relationship.
            let sig = data as i32;
            if sig >= 1 && sig <= 64 && sig != Signal::SIGKILL as i32 {
                // SAFETY: pending set is lock-protected.
                crate::process::edges::borrow_task(target).pending.add(sig);
            }
            {
                let t = crate::process::edges::borrow_task(target);
                t.set_tracer_pid(0);
                t.set_ptrace_options(0);
                t.set_ptrace_trap_stop(false);
                t.clear_single_step();
            }
            #[cfg(feature = "x86_64")]
            if is_stopped {
                // A step still pending at detach must not fire without a
                // tracer: drop the trap flag this request's SINGLESTEP set.
                let regs = crate::process::edges::borrow_task(target).pt_regs();
                if !regs.is_null() {
                    let at = regs as usize + core::mem::offset_of!(crate::arch::pt_regs::PtRegs, rflags);
                    let flags = crate::process::edges::ptrace_read_word(at);
                    crate::process::edges::ptrace_write_word(at, flags & !crate::arch::x86_64::pt_regs::EFLAGS_TF);
                }
            }
            if is_stopped {
                crate::signal::signal_wake_up(target);
            }
            0
        }

        PTRACE_CONT | PTRACE_SINGLESTEP => {
            if !is_stopped {
                return -ESRCH;
            }
            clear_trap_stop(target);
            // Re-inject the stashed signal when data names one.
            let sig = data as i32;
            if sig >= 1 && sig <= 64 {
                // SAFETY: pending set is lock-protected.
                crate::process::edges::borrow_task(target).pending.add(sig);
                // Mark it for direct delivery so do_signal does not
                // re-intercept it into another trace stop.
                // SAFETY: atomics.
                crate::process::edges::borrow_task(target).set_ptrace_sigdeliver(sig as u32);
            }
            // Clear the stashed stop info: it has been consumed.
            // SAFETY: lock-protected field.
            crate::process::edges::borrow_task(target).clear_ptrace_siginfo();

            // Pinned + stopped target has a quiescent frame
            // (INV-PROC-FRAME-1's read arm).
            let regs = crate::process::edges::borrow_task(target).pt_regs();
            if regs.is_null() {
                return -EIO;
            }
            #[cfg(feature = "x86_64")]
            {
                // The reference's user_enable_single_step() /
                // user_disable_single_step(): the trap flag in the saved
                // rflags makes the next instruction trap with #DB, which
                // handle_debug reports as SIGTRAP. A flag set by
                // PTRACE_SINGLESTEP is cleared again by the next CONT or
                // DETACH; the pending-step flag of the software step
                // records that this request set it (address 0).
                use crate::arch::x86_64::pt_regs::EFLAGS_TF;
                let at = regs as usize + core::mem::offset_of!(crate::arch::pt_regs::PtRegs, rflags);
                let step_by_us = || {
                    let t = crate::process::edges::borrow_task(target);
                    t.single_step_active() && t.single_step_addr() == 0
                };
                if request == PTRACE_SINGLESTEP {
                    let flags = crate::process::edges::ptrace_read_word(at);
                    crate::process::edges::ptrace_write_word(at, flags | EFLAGS_TF);
                    crate::process::edges::borrow_task(target).arm_single_step(0, 0);
                } else if step_by_us() {
                    let flags = crate::process::edges::ptrace_read_word(at);
                    crate::process::edges::ptrace_write_word(at, flags & !EFLAGS_TF);
                    crate::process::edges::borrow_task(target).clear_single_step();
                }
                crate::arch::cpu::isb();
            }
            #[cfg(not(feature = "x86_64"))]
            {
                if request == PTRACE_SINGLESTEP {
                    // Displace the instruction at epc with EBREAK; the trap
                    // handler reports SIGTRAP and restores it.
                    let epc = crate::process::edges::frame_ref(regs).instruction_pointer();
                    match read_target_word(target, epc) {
                        Some(word) => {
                            crate::process::edges::borrow_task(target).arm_single_step(epc, word);
                            if !write_target_word(target, epc, EBREAK_INSN) {
                                crate::process::edges::borrow_task(target).clear_single_step();
                                return -EIO;
                            }
                        }
                        None => return -EIO,
                    }
                }
            }
            crate::signal::signal_wake_up(target);
            0
        }

        PTRACE_KILL => {
            // Historical alias: deliver a SIGKILL to the tracee.
            clear_trap_stop(target);
            // SAFETY: pending set is lock-protected.
            crate::process::edges::borrow_task(target).pending.add(Signal::SIGKILL as i32);
            crate::signal::signal_wake_up(target);
            0
        }

        PTRACE_PEEKTEXT | PTRACE_PEEKDATA => {
            if !is_stopped {
                return -ESRCH;
            }
            // access_ok-validated inside peek_result; write_user is the
            // exception-table copy path.
            peek_result(read_target_word(target, addr), data, |at, word| {
                ua::write_user(at, word)
            })
        }

        PTRACE_POKETEXT | PTRACE_POKEDATA => {
            if !is_stopped {
                return -ESRCH;
            }
            if write_target_word(target, addr, data) {
                0
            } else {
                -EIO
            }
        }

        PTRACE_PEEKUSR => {
            if !is_stopped {
                return -ESRCH;
            }
            if addr % 8 != 0 || addr as usize >= USER_SIZE {
                return -EIO;
            }
            let i = addr as usize;
            let mut word = 0u64;
            if i < GREGSET_BYTES {
                // Pinned + stopped; frame quiescent
                // (INV-PROC-PTRACE-GREG-1). The word is read from the register
                // set as the tracer sees it: on x86_64 fs_base and gs_base are
                // not in the trap frame.
                let mut buf = [0u8; GREGSET_BYTES];
                if !crate::process::edges::ptrace_read_gregset(target, &mut buf) {
                    return -EIO;
                }
                word = u64::from_ne_bytes(buf[i..i + 8].try_into().unwrap());
            }
            // x86_64, the rest of `struct user`: u_debugreg, one word of
            // the eight. A tracer reads DR6 after every single-step stop
            // to tell a watchpoint hit from the step, and reports an
            // error for the whole stop when the read fails.
            #[cfg(feature = "x86_64")]
            if i >= U_DEBUGREG {
                word = get_debugreg(&crate::process::edges::borrow_task(target).ptrace_dr, (i - U_DEBUGREG) / 8);
            }
            peek_result(Some(word), data, |at, word| ua::write_user(at, word))
        }

        PTRACE_POKEUSR => {
            if !is_stopped {
                return -ESRCH;
            }
            if addr % 8 != 0 {
                return -EIO;
            }
            let i = addr as usize;
            if i >= USER_SIZE {
                return -EIO;
            }
            // x86_64, u_debugreg: the debug registers. The words of
            // `struct user` between the register set and them are not
            // written (the reference answers EIO there too).
            #[cfg(feature = "x86_64")]
            if i >= GREGSET_BYTES {
                return if i >= U_DEBUGREG {
                    set_debugreg(&crate::process::edges::borrow_task(target).ptrace_dr, (i - U_DEBUGREG) / 8, data)
                } else {
                    -EIO
                };
            }
            // Pinned + stopped; frame quiescent
            // (INV-PROC-PTRACE-GREG-1). Read the set, replace the one word,
            // write it back: the frame is never indexed past its own size.
            let mut buf = [0u8; GREGSET_BYTES];
            if !crate::process::edges::ptrace_read_gregset(target, &mut buf) {
                return -EIO;
            }
            let i = addr as usize;
            buf[i..i + 8].copy_from_slice(&data.to_ne_bytes());
            if !crate::process::edges::ptrace_write_gregset(target, &buf) {
                return -EIO;
            }
            crate::arch::cpu::isb();
            0
        }

        PTRACE_GETREGS | PTRACE_GETREGSET => {
            if !is_stopped {
                return -ESRCH;
            }
            let mut buf = [0u8; GREGSET_BYTES];
            // Pinned + stopped; frame quiescent (INV-PROC-PTRACE-GREG-1).
            if !crate::process::edges::ptrace_read_gregset(target, &mut buf) {
                return -EIO;
            }
            if request == PTRACE_GETREGS {
                // data points at a user_regs_struct of GREGSET_BYTES. An
                // address the tracer cannot reach is EFAULT (the reference's
                // copy_regset_to_user).
                if data == 0 || !access_ok(data as usize, GREGSET_BYTES) {
                    return -EFAULT;
                }
                // access_ok-validated; exception-table copy.
                if ua::copy_out(data as usize, &buf) != 0 {
                    return -EIO;
                }
                0
            } else {
                // GETREGSET: addr = NT_* type (only NT_PRSTATUS here),
                // data = struct iovec { base, len } in user memory. The
                // reference copies min(len, register set size) and reports
                // the copied length.
                if addr != NT_PRSTATUS as u64 {
                    return -EIO;
                }
                // An unreadable iovec or buffer is EFAULT (the reference's
                // copy_iovec_from_user / copyout_to_user).
                if data == 0 || !access_ok(data as usize, 16) {
                    return -EFAULT;
                }
                // Validated iovec reads via read_user.
                let base = ua::read_user::<u64>(data as usize).unwrap_or(0);
                let len = ua::read_user::<u64>(data as usize + 8).unwrap_or(0);
                if base == 0 || len == 0 {
                    return -EIO;
                }
                let n = (len as usize).min(GREGSET_BYTES);
                if !access_ok(base as usize, n) {
                    return -EFAULT;
                }
                // access_ok-validated; exception-table copy.
                if ua::copy_out(base as usize, &buf[..n]) != 0 {
                    return -EIO;
                }
                let _ = ua::write_user(data as usize + 8, n as u64);
                0
            }
        }

        PTRACE_SETREGS | PTRACE_SETREGSET => {
            if !is_stopped {
                return -ESRCH;
            }
            let mut buf = [0u8; GREGSET_BYTES];
            // An unreadable source is EFAULT (the reference's
            // copy_regset_from_user).
            let (src, len) = if request == PTRACE_SETREGS {
                if data == 0 || !access_ok(data as usize, GREGSET_BYTES) {
                    return -EFAULT;
                }
                (data, GREGSET_BYTES as u64)
            } else {
                if addr != NT_PRSTATUS as u64 {
                    return -EIO;
                }
                if data == 0 || !access_ok(data as usize, 16) {
                    return -EFAULT;
                }
                // Validated iovec reads via read_user.
                let base = ua::read_user::<u64>(data as usize).unwrap_or(0);
                let len = ua::read_user::<u64>(data as usize + 8).unwrap_or(0);
                if base == 0 || len == 0 {
                    return -EIO;
                }
                (base, len)
            };
            let n = (len as usize).min(GREGSET_BYTES);
            if !access_ok(src as usize, n) {
                return -EFAULT;
            }
            // access_ok-validated; exception-table copy.
            if ua::copy_in(&mut buf[..n], src as usize) != 0 {
                return -EIO;
            }
            if !crate::process::edges::ptrace_write_gregset(target, &buf[..n]) {
                return -EIO;
            }
            0
        }

        PTRACE_GETSIGINFO => {
            // data points at a 128-byte siginfo_t. An address the tracer
            // cannot reach is EFAULT (the reference's copy_siginfo_to_user).
            if data == 0 || !access_ok(data as usize, core::mem::size_of::<SigInfo>()) {
                return -EFAULT;
            }
            // SAFETY: lock-protected field read.
            let info = crate::process::edges::borrow_task(target).ptrace_siginfo();
            match info {
                Some(i) => {
                    // Validated; exception-table copy (bytes_of owns the
                    // value-to-bytes view).
                    if ua::copy_out(
                        data as usize,
                        crate::safety::bytes::bytes_of(&i),
                    ) != 0 {
                        return -EIO;
                    }
                    0
                }
                None => -EINVAL,
            }
        }

        PTRACE_SETSIGINFO => {
            // An address the tracer cannot reach is EFAULT (the
            // reference's copy_siginfo_from_user).
            if data == 0 || !access_ok(data as usize, core::mem::size_of::<SigInfo>()) {
                return -EFAULT;
            }
            // Validated read into a local zeroed siginfo (copy_in_t
            // owns the typed user read).
            let mut info: SigInfo = crate::process::edges::zeroed_siginfo();
            if ua::copy_in_t(&mut info, data as usize) != 0 {
                return -EIO;
            }
            crate::process::edges::borrow_task(target).set_ptrace_siginfo(info);
            0
        }

        PTRACE_SETOPTIONS => {
            // Options are recorded (minimal): no option changes behavior
            // yet beyond O_EXITKILL-style bookkeeping.
            // SAFETY: atomic field.
            crate::process::edges::borrow_task(target).set_ptrace_options(data);
            0
        }

        // PTRACE_SEIZE / LISTEN / INTERRUPT / GETFPREGS / syscall tracing:
        // not implemented — report EIO like Linux does for unsupported
        // requests on this architecture.
        _ => -EIO,
    }
}
