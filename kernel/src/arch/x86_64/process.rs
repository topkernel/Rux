//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 process/thread arch hooks: exec entry state, thread flush.
//! (fork/copy_thread is generic — process/fork.rs writes the child's
//! frame at `Task::pt_regs()` = stack_top - 168 and sets
//! thread.callee.ret_addr = ret_from_fork, thread.sp = frame address.)


// The unsafe floor for this file lives in kernel/src/arch/unsafe.rs
// (named INV-contracted operations); this file is compiler-enforced safe.
#![forbid(unsafe_code)]

use crate::arch::pt_regs::PtRegs;

/// Initial register state for a new user program (execve).
///
/// - rip = entry point, rsp = user stack top
/// - argument registers cleared (argc/argv/envp arrive on the stack,
///   per the x86-64 SysV ABI initial-process layout)
/// - cs/ss = user selectors (0x33 / 0x2b) so iretq returns to CPL 3
/// - rflags = 0x202: reserved bit 1 (must be 1) + IF (user runs with
///   interrupts enabled)
#[inline]
pub fn start_thread(regs: &mut PtRegs, pc: u64, sp: u64) {
    regs.rip = pc;
    regs.rsp = sp;

    regs.rax = 0;
    regs.rdi = 0;
    regs.rsi = 0;
    regs.rdx = 0;
    regs.rcx = 0;
    regs.r10 = 0;
    regs.r8 = 0;
    regs.r9 = 0;
    regs.r11 = 0;
    regs.rbx = 0;
    regs.rbp = 0;
    regs.r12 = 0;
    regs.r13 = 0;
    regs.r14 = 0;
    regs.r15 = 0;

    regs.cs = super::trap::USER_CS;
    regs.ss = super::trap::USER_DS;
    regs.rflags = 0x202;

    // No pending syscall rollback on a fresh image. orig_rax = -1: the
    // reference's orig_ax convention marks the frame "not in a
    // syscall" (the /proc/[pid]/syscall nr source; 0 would read as
    // syscall 0 = read).
    regs.orig_rax = u64::MAX;
}
/// Reset the FPU and TLS state on exec (the twin's flush_thread):
///
/// Collected into `arch::arch_floor` (INV-ARCH-PROCESS-6): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub 
fn flush_thread() {


                  if let Some(current) = crate::sched::current() {
                      // Typed handle — we are the only context that can touch our
                      // own thread state here.
                      {
                          let thread = current.thread_mut();
                          thread.mark_fpu_clean();
                          thread.fs_base = 0;
                          thread.gs_base = 0;

                          // Drop the LIVE FS base too: without this the next
                          // context-switch-out would resurrect the old image's TLS
                          // pointer from the MSR (the twin's live-FS=Off discipline,
                          // x86 form: the exec'ing image has no TLS until
                          // set_thread_area/arch_prctl installs one).
                          //
                          // GS discipline note: the ACTIVE GS base (0xC0000101) is the
                          // CPU's per-CPU pointer (smp.rs) and must NEVER be cleared
                          // from task context.  The SWAPGS shadow (0xC0000102) must
                          // NEVER hold a task/user value either: the user→kernel
                          // entry paths SWAPGS-install the shadow as the ACTIVE
                          // kernel GS base, and a zero (or user) shadow made the
                          // kernel run with GS = 0 — the NULL page as the per-CPU
                          // area (cpu "0xff53" from the IVT, junk kernel_stack_top,
                          // trap frames pushed into the EARLY_TABLES pool = the
                          // live kernel root tables; the ub2404 systemd-assembly
                          // freeze, par-forensics 2026-12-05).  The exec'ing image
                          // has no user TLS until set_thread_area/arch_prctl
                          // installs one, and user TLS lives on FS on this port —
                          // so there is nothing to clear here: leave the shadow at
                          // the per-CPU base.
                          // SAFETY: cached-mirror clear (the live per-CPU GS at
                          // 0xC0000101 is untouched — see the note above).

                              crate::arch::x86_64::cpu::wrmsr(0xC000_0100, 0); // MSR_FS_BASE


                          // LAZY FPU: the live registers still hold the OLD image's
                          // state. Mark them stale (CR0.TS) so the first FP use of the
                          // new image traps into the clean restore above.
                          // SAFETY: single CR0 bit set.
                          crate::arch::x86_64::cpu::stts();
                      }
                  }

}

// ============================================================================
// arch_prctl(2) — x86_64-only syscall (nr 158)
// ============================================================================

// Codes per asm/prctl.h (verified against the host header).
pub(crate) const ARCH_SET_GS: u64 = 0x1001;
pub(crate) const ARCH_SET_FS: u64 = 0x1002;
pub(crate) const ARCH_GET_FS: u64 = 0x1003;
pub(crate) const ARCH_GET_GS: u64 = 0x1004;
pub(crate) const MSR_FS_BASE: u32 = 0xC000_0100;
// MSR_KERNEL_GS_BASE (0xC000_0102) is intentionally never written from
// task context: the SWAPGS shadow must stay pinned to this CPU's
// per-CPU base (smp.rs load_per_cpu_base) — see ARCH_SET_GS above.
/// arch_prctl(code, addr) — TLS base management. glibc/musl startup calls
///
/// Collected into `arch::arch_floor` (INV-ARCH-PROCESS-5): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub 
fn sys_arch_prctl(args: crate::syscall::SyscallArgs) -> i64 {


                                                            let code = args[0];
                                                            let addr = args[1];

                                                            let Some(current) = crate::sched::current() else {
                                                                return -crate::errno::constants::ESRCH as i64;
                                                            };

                                                            match code {
                                                                ARCH_SET_FS => {
                                                                    if addr >= 1 << 47 {
                                                                        return -crate::errno::constants::EFAULT as i64;
                                                                    }
                                                                    // SAFETY: current is the running task; we are the only context
                                                                    // that may touch our own thread state.

                                                                        let thread = (*current).thread_mut();
                                                                        thread.fs_base = addr;
                                                                        thread.set_tp(addr);
                                                                        crate::arch::x86_64::cpu::wrmsr(MSR_FS_BASE, addr);

                                                                    0
                                                                }
                                                                ARCH_GET_FS => {
                                                                    // SAFETY: read-only access to the current task's thread state.
                                                                    let fs =  (*current).thread().fs_base ;
                                                                    // SAFETY: writes one userspace word at a validated pointer.
                                                                    let ok = 
                                                                        crate::arch::uaccess::put_user(addr as *mut u64, fs)
                                                                    ;
                                                                    if ok { 0 } else { -crate::errno::constants::EFAULT as i64 }
                                                                }
                                                                ARCH_SET_GS => {
                                                                    // Reference do_arch_prctl_common: a GS base
                                                                    // at or above TASK_SIZE_MAX is -EPERM.  The
                                                                    // bound is what makes "a negative GS base
                                                                    // is the kernel's" true without FSGSBASE
                                                                    // (trap.S paranoid_entry relies on it).
                                                                    if addr >= crate::arch::x86_64::mm::memory_layout::TASK_SIZE as u64 {
                                                                        return -crate::errno::constants::EPERM as i64;
                                                                    }
                                                                    // SAFETY: see ARCH_SET_FS.

                                                                        (*current).thread_mut().gs_base = addr;
                                                                        // GS install note (par-forensics 2026-12-05): the
                                                                        // SWAPGS shadow (MSR_KERNEL_GS_BASE) must stay
                                                                        // pinned to this CPU's per-CPU base — staging the
                                                                        // user addr there made the next user-origin SWAPGS
                                                                        // install GS = addr (a user VA) as the ACTIVE
                                                                        // kernel GS base, sending every %gs: per-CPU read
                                                                        // to user memory and the entry pushes into the
                                                                        // EARLY_TABLES pool (the live kernel root tables).
                                                                        // thread.gs_base keeps tracking the requested value
                                                                        // for ARCH_GET_GS; the live GS view stays pinned to
                                                                        // the per-CPU area (user TLS lives on FS on this
                                                                        // port).

                                                                    0
                                                                }
                                                                ARCH_GET_GS => {
                                                                    // SAFETY: read-only access to the current task's thread state.
                                                                    let gs =  (*current).thread().gs_base ;
                                                                    // SAFETY: writes one userspace word at a validated pointer.
                                                                    let ok = 
                                                                        crate::arch::uaccess::put_user(addr as *mut u64, gs)
                                                                    ;
                                                                    if ok { 0 } else { -crate::errno::constants::EFAULT as i64 }
                                                                }
                                                                _ => -crate::errno::constants::EINVAL as i64,
                                                            }

}

/// ioperm(2) — x86_64 native nr 173. The reference maintains a per-task
/// I/O permission bitmap consulted by user-mode port instructions. Rux
/// runs user mode without port-I/O facilities, so the bitmap has nothing
/// to gate; the syscall CONTRACT surface is what callers probe (LTP
/// ioperm01, legacy hw tools): CAP_SYS_RAWIO for permission, EINVAL when
/// [from, from+num) leaves the 0..0x10000 port space, 0 otherwise.
/// History: implemented in 4081cf356, lost in a later dispatch refactor;
/// the fallthrough era answered via generic getppid (positive pid read
/// as success by LTP's `rc != -1` check — a fake PASS), and the
/// native-table sweep (a1dce23b7) closed the fallthrough with ENOSYS,
/// which exposed the loss as ioperm01 FAIL. This restores the contract.
pub fn sys_ioperm(args: crate::syscall::SyscallArgs) -> i64 {
    let from = args[0];
    let num = args[1];
    if !crate::security::capable(crate::security::CAP_SYS_RAWIO) {
        return -crate::errno::constants::EPERM as i64;
    }
    if (from + num) > 0x10000 || (from + num) < from {
        return -crate::errno::constants::EINVAL as i64;
    }
    0
}

/// iopl(2) — x86_64 native nr 172. Same contract surface: levels 0..=3
/// accepted (0 = normal, 3 = all ports), anything else EINVAL; requires
/// CAP_SYS_RAWIO. No EFLAGS.IOPL switch exists to perform.
pub fn sys_iopl(args: crate::syscall::SyscallArgs) -> i64 {
    let level = args[0] as i32;
    if !crate::security::capable(crate::security::CAP_SYS_RAWIO) {
        return -crate::errno::constants::EPERM as i64;
    }
    if !(0..=3).contains(&level) {
        return -crate::errno::constants::EINVAL as i64;
    }
    0
}
