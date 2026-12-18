//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The non-fatal Oops path (Tranche 5's remaining bullet).
//!
//! The reference kernel's contract: a kernel fault that has no
//! exception-table fixup prints an `Oops` report — the faulting
//! instruction, the registers, the stack — taints the kernel
//! (`TAINT_DIE`, the `D` letter), and then POLICY decides what dies:
//!
//! - an oops in interrupt context, or with `panic_on_oops` set, is a
//!   full panic (Linux `oops_end`: `panic("Fatal exception in
//!   interrupt")` / `panic("Fatal exception")`);
//! - the idle task cannot die (`panic("Attempted to kill the idle
//!   task!")`);
//! - anything else faults inside SOME task's system call — the task is
//!   killed with SIGSEGV (`make_task_dead(SIGSEGV)`) and the machine
//!   keeps running.
//!
//! Until now every one of those faults took the whole machine down (a
//! KERNPANIC halt or `panic!`). The trade the reference makes and this
//! module adopts: the faulting task may hold locks when it dies, and
//! whatever it held stays held (the usual limp-wedge); in exchange the
//! other CPUs, the console, and every instrument keep working, so the
//! oops is diagnosable from a live system instead of a corpse. Hunts
//! that prefer the old loud halt boot `oops=panic`.
//!
//! Report shape: the first line and the die banner are the reference
//! kernel's, verbatim from Linux 5.15 (the Ubuntu 22.04 guest
//! generation) — `arch/riscv/mm/fault.c` `die_kernel_fault` /
//! `arch/x86/mm/fault.c` `show_fault_oops` for the head line,
//! `arch/{riscv,x86}/kernel/traps.c` `die()` for the banner, and
//! `show_regs_print_info` for the CPU/PID/Comm/Tainted context line.
//! The register rows follow the arch `__show_regs` layout from the
//! same source. A byte-exact transcript needs a live reference oops,
//! which this host cannot provoke — every line names its source in a
//! comment instead.
//!
//! Capture: the report stages into the pstore sink exactly like the
//! panic report (`arm_sink` before the first byte), and the record is
//! written into the reserved region as the reference's `dmesg` flavor
//! — `/sys/fs/pstore/dmesg-ramoops-0` after the reboot (the panic
//! record stays `console-ramoops-0`; a later panic overwrites either).

#![forbid(unsafe_code)]
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};

use crate::debug::backtrace::ConsoleWriter;
use crate::debug::taint;

/// What class of kernel fault produced the oops — selects the head
/// line's wording (the reference derives the same distinction from the
/// trap cause / fault address).
#[derive(Clone, Copy)]
pub enum Kind {
    /// A kernel page fault with no fixup entry. `addr` chooses the
    /// reference's wording: below one page it is a NULL pointer
    /// dereference, above it a paging request.
    PageFault { addr: u64 },
    /// Kernel-mode illegal instruction (no fixup class).
    IllegalInstruction,
    /// A kernel-mode exception the arch has no specific handler for
    /// (`cause` is the arch's trap-cause word, riscv64 scause).
    UnknownException { cause: u64 },
    /// Kernel-mode general protection fault (x86_64), with the
    /// processor's error code.
    GeneralProtection { error: u64 },
}

/// The oops counter — the `[#N]` in the die banner (Linux's
/// `die_counter`, per boot).
static OOPS_COUNT: AtomicU32 = AtomicU32::new(0);

/// The report lock — `oops_begin()`/`oops_end()`'s `die_lock` protocol
/// (arch/x86/kernel/dumpstack.c):
///
/// ```c
/// if (!arch_spin_trylock(&die_lock)) {
///         if (cpu == die_owner)
///                 /* nested oops. should stop eventually */;
///         else
///                 arch_spin_lock(&die_lock);
/// }
/// die_nest_count++;
/// die_owner = cpu;
/// ```
///
/// One CPU prints at a time; a second CPU oopsing while the first
/// prints WAITS for it; only a fault nested on the owner CPU takes the
/// nested branch. Every trap-path report printer shares it: the
/// KERNPANIC raw dumps (x86_64, riscv64), the user-SIGSEGV forensics
/// and this report.
///
/// The Rux printers park the CPU on the nested branch — a fault inside
/// a report's own probing does not "stop eventually" here — and release
/// before parking, because a lock must not die with its owner. The old
/// shape was one global "entered" flag per printer that could not tell
/// the owner from another CPU: two processes faulting on two CPUs in
/// the same instant (avahi-daemon's parent and child, x86 Ubuntu
/// 2026-12-02) parked the second CPU forever in the halt loop — a CPU
/// lost to a diagnostic printer — and the oops flag was never cleared
/// on the task-dies path, so the next oops on any CPU parked too.
static DIE_LOCK: AtomicBool = AtomicBool::new(false);
static DIE_OWNER: AtomicIsize = AtomicIsize::new(-1);

/// Take the report lock; `true` = the calling CPU is the owner already
/// (the nested branch).
///
/// The owner runs with preemption off until `die_lock_exit` (the
/// reference holds `die_lock` from `oops_begin` to `oops_end` with
/// local interrupts off). The owner check keys on the CPU, so it is
/// only a nesting proof while the owner cannot be switched out: a
/// preempted owner left `DIE_OWNER` at this CPU, and the next task
/// faulting there took the nested branch and parked a healthy CPU for
/// good (three of five probe runs on 2026-12-18 lost a CPU to another
/// thread's ordinary segfault inside `user_segv_forensics`).
pub fn die_lock_enter() -> bool {
    let cpu = crate::arch::cpu_id() as isize;
    if DIE_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        if DIE_OWNER.load(Ordering::Relaxed) == cpu {
            return true;
        }
        // Another CPU is printing its report: wait for it.
        while DIE_LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }
    DIE_OWNER.store(cpu, Ordering::Relaxed);
    crate::interrupt::preempt::preempt_count_add(1);
    false
}

fn unlock_report_lock() {
    DIE_OWNER.store(-1, Ordering::Relaxed);
    DIE_LOCK.store(false, Ordering::Release);
}

/// Release the report lock (the `oops_end` half) and let the caller be
/// preempted again.
pub fn die_lock_exit() {
    unlock_report_lock();
    crate::interrupt::preempt::preempt_count_sub(1);
}

/// Is a CPU inside a crash report right now? (read-only; for tests
/// that check a printer released the lock on every exit path)
pub fn die_lock_held() -> bool {
    DIE_LOCK.load(Ordering::Acquire)
}

/// Release the report lock from the nested branch, which parks this
/// CPU for good. The outer entry's preemption count stays as it is: the
/// caller never reaches a scheduling point again.
pub fn die_lock_release_parking() {
    unlock_report_lock();
}

/// `panic_on_oops` — seeded from the `oops=panic` kernel parameter
/// (Linux panic.c's `oops_setup`) and writable at runtime through
/// `/proc/sys/kernel/panic_on_oops`. Default off, like the reference.
static PANIC_ON_OOPS: AtomicBool = AtomicBool::new(false);

/// Read the `oops=` kernel parameter once at boot (dfx init). Only
/// `oops=panic` is defined by the reference; any other value is
/// ignored, as upstream's `oops_setup` does.
pub fn init_from_cmdline() {
    if let Some(value) = crate::cmdline::get_param("oops") {
        if value.trim().eq_ignore_ascii_case("panic") {
            PANIC_ON_OOPS.store(true, Ordering::Release);
        }
    }
}

/// The live `panic_on_oops` value (the sysctl's read side).
pub fn panic_on_oops() -> bool {
    PANIC_ON_OOPS.load(Ordering::Acquire)
}

/// Set `panic_on_oops` (the sysctl's write side).
pub fn set_panic_on_oops(on: bool) {
    PANIC_ON_OOPS.store(on, Ordering::Release);
}

/// Print the Linux-shaped Oops report and apply the policy.
/// Never returns.
///
/// `regs_dump` renders the FAULTING trap frame — the register rows in
/// the arch `__show_regs` layout — not a `save_regs()` artifact (the
/// trap printers' SR-PROBE lesson: the panic register dump shows the
/// printer's own frame, which is exactly what an oops must not do).
#[cold]
pub fn oops(kind: Kind, regs_dump: &dyn Fn(&mut ConsoleWriter)) -> ! {
    // Latch first: recursion inside the report parks here instead of
    // nesting forever.
    if die_lock_enter() {
        die_lock_release_parking();
        // INV-FOR-6 raw-console edge (panic path, locks down).
    let mut put = |b: u8| crate::debug::forensics_edges::console_put_raw(b);
        for &b in b"trap: oops re-entered during report; halting\n" {
            put(b);
        }
        // R11 (the parked-CPU interrupt strand): park with interrupts
        // DISABLED — an IF=1 park wakes on the next timer tick and runs
        // scheduler_tick on top of this broken report context, which can
        // acquire the runqueue lock and wedge inside it (fr7's stranded
        // GRQ holder). The reference shape is panic_smp_self_stop: a
        // dead CPU never takes interrupts again.
        crate::arch::cpu::disable_irq();
        loop {
            crate::arch::cpu::wfi();
        }
    }

    // The die banner's counter, and the D taint, are added before the
    // report prints (Linux die() adds TAINT_DIE before show_regs), so
    // the report's own "Tainted:" line carries the D.
    let n = OOPS_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    taint::add_taint(taint::TaintFlags::DIE);

    // Stage every report byte for the pstore record, like the panic
    // handler does FIRST (one relaxed load per byte on every other
    // boot).
    crate::debug::pstore::arm_sink();

    {
        let mut w = ConsoleWriter::new();

        // ---- head line: the reference's, per arch and kind ----
        match kind {
            Kind::PageFault { addr } => {
                let what = if addr < 4096 {
                    "NULL pointer dereference"
                } else {
                    "paging request"
                };
                #[cfg(feature = "riscv64")]
                let _ = write!(
                    w,
                    "Unable to handle kernel {} at virtual address {:x}\n",
                    what, addr
                );
                #[cfg(feature = "x86_64")]
                let _ = write!(w, "BUG: unable to handle kernel {} at {:x}\n", what, addr);
            }
            Kind::IllegalInstruction => {
                // riscv do_trap_error's banner string ("Oops - illegal
                // instruction"); x86 reports illegal instructions through
                // the same die("Oops") path as faults, and prints the kind
                // from the trap nr line below.
                #[cfg(feature = "riscv64")]
                let _ = w.write_str("Oops - illegal instruction\n");
                #[cfg(feature = "x86_64")]
                let _ = w.write_str("BUG: kernel illegal instruction\n");
            }
            Kind::UnknownException { cause } => {
                #[cfg(feature = "riscv64")]
                let _ = write!(w, "Oops - unhandled exception, scause={:#x}\n", cause);
                #[cfg(feature = "x86_64")]
                let _ = write!(w, "BUG: unhandled kernel exception, vector={:#x}\n", cause);
            }
            Kind::GeneralProtection { .. } => {
                // die("general protection fault", ...): the head line is
                // the banner below, with the processor's error code.
            }
        }

        // ---- die banner: die()'s "%s [#%d]" (riscv) / __die's
        // "%s: %04lx [#%d] PREEMPT SMP" (x86). The x86 error-code word
        // has no Rux counterpart on the non-#PF kinds; 0000 prints.
        #[cfg(feature = "riscv64")]
        let _ = write!(w, "Oops [#{}]\n", n);
        #[cfg(feature = "x86_64")]
        match kind {
            Kind::GeneralProtection { error } => {
                let _ = write!(
                    w,
                    "general protection fault: {:04x} [#{}] PREEMPT SMP\n",
                    error, n
                );
            }
            _ => {
                let _ = write!(w, "Oops: 0000 [#{}] PREEMPT SMP\n", n);
            }
        }

        // ---- context line: show_regs_print_info ----
        let cpu = crate::arch::cpu_id();
        let (pid, comm): (u64, &[u8]) = match crate::sched::current() {
            Some(t) => {
                // SAFETY: current() returned a live task pointer; pid()
                // and comm() are plain reads.
                (t.pid() as u64, t.comm() as &[u8])
            }
            None => (0, b"swapper".as_slice()),
        };
        let mut taint_buf = [0u8; 16];
        taint::taint_string(&mut taint_buf);
        let tainted = core::str::from_utf8(&taint_buf).unwrap_or("?");
        let _ = write!(w, "CPU: {} PID: {} Comm: {} Tainted: {}\n", cpu, pid, comm_str(comm), tainted);

        // ---- the faulting frame (arch __show_regs rows) ----
        regs_dump(&mut w);
    }

    // ---- Call Trace (the shared symbolized walker; prints its own
    // header) ----
    crate::debug::backtrace::dump_stack();

    // ---- footer (the reference's dump_stack end marker) ----
    {
        let mut w = ConsoleWriter::new();
        let _ = w.write_str("---[ end trace 0000000000 ]---\n");
    }

    // ---- policy: Linux oops_end / make_task_dead ----
    // gw2/fm5 (oh-launch round 6): EVERY arm of this policy either parks
    // the CPU (the panic!s) or runs the dying task's exit (do_exit) —
    // and the fault that brought us here may have struck INSIDE a GRQ
    // section whose lock word would then strand (the permanent wedge;
    // fm5: the first dumper parked via panic! holding the runqueue and
    // 487 DEADLOCK rows piled). Release it NOW, before any arm: the
    // interrupted section is abandoned by every arm below, later GRQ
    // use on the dying path acquires fresh, and the terminal switch's
    // own release becomes a no-op (the tracker is already clear).
    // grq-lock-1st: the GRQ crime scene BEFORE the release — the site
    // stamp and the holder's own stack name the operation the fault
    // struck. IPI-free by construction (the holder has IRQs off).
    crate::sched::sched::grq_dump_holder("oops");
    crate::sched::sched::terminal_release_grq_if_held();
    // die_lock stays HELD through the fatal arms (x86 Ubuntu 2026-12-03):
    // three timer softirqs faulted on the same tick; the first CPU
    // finished its report, released the lock and started its panic
    // report, and the second CPU's oops report printed straight through
    // it character by character — both unreadable. The fatal arms never
    // return, so the lock is simply never released: the next oopsing CPU
    // spins in die_lock_enter with interrupts off (it cannot take the
    // Stop IPI either way) and the first CPU's panic report prints
    // alone. The reference gets the same single-writer report from the
    // console lock (every report byte goes through it). Only the
    // recoverable arm releases the lock — that CPU keeps running.
    if crate::interrupt::preempt::in_interrupt() {
        panic!("Fatal exception in interrupt");
    }
    if panic_on_oops() {
        panic!("Fatal exception");
    }
    match crate::sched::current() {
        // No current task (early boot) or the idle task: there is no
        // task to kill — the machine dies (make_task_dead's guards).
        None => panic!("Attempted to kill the idle task!"),
        Some(t) => {
            // SAFETY: current() returned a live task pointer.
            let pid = t.pid();
            if pid == 0 {
                panic!("Attempted to kill the idle task!");
            }
            // Recoverable: the faulting task dies with SIGSEGV and the
            // machine keeps running. The oops record goes to the pstore
            // region here (a policy-escalated oops does not: the panic
            // handler writes its own console record right after, and
            // the staged sink bytes — the oops report — ride inside it).
            die_lock_exit();
            crate::debug::pstore::oops_capture(n);
            crate::process::exit::do_exit(-(crate::signal::Signal::SIGSEGV as i32));
        }
    }
}

/// Render a task comm as printable text (the reference prints comm with
/// "%.20s" — printable bytes, truncated; a comm with embedded control
/// bytes prints masked rather than corrupting the line).
fn comm_str(comm: &[u8]) -> &str {
    // comm fields are NUL-padded; stop at the first NUL like a C string.
    let end = comm.iter().position(|&b| b == 0).unwrap_or(comm.len());
    let bytes = &comm[..end.min(20)];
    match core::str::from_utf8(bytes) {
        Ok(s) => s,
        Err(_) => "?(invalid utf8)",
    }
}
