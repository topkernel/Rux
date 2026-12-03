//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! `/proc/sysrq-trigger` — the Linux-compatible on-demand trigger.
//!
//! Linux exposes the SysRq command set to userspace through this file:
//! writing a single command character runs that command. The contract
//! (Documentation/admin-guide/sysrq.html):
//!
//! - only the FIRST character is handled, unless the write starts with
//!   an underscore, in which case every following character is a
//!   command (`echo _reisub > /proc/sysrq-trigger`);
//! - commands are case-sensitive;
//! - `h` prints the help text, and so does any UNLISTED key;
//! - the commands are available to administrative users regardless of
//!   the keyboard `sysrq` setting.
//!
//! The command set below is the upstream one. Commands Rux cannot
//! honour (virtual console, keyboard raw mode, hrtimer lists) print an
//! explicit "not supported" line instead of silently doing nothing —
//! a silent no-op would read as "the kernel has no such problem".

// (INV-SYSRQ-1: the sysrq diagnostic family — task words/stacks
// read through TaskBorrow/pins held across the print (the same
// short-borrow contract as INV-TASKREF-1); diagnostics only.)
#![forbid(unsafe_code)]
use crate::errno;

/// Execute one sysrq command. `cmd` is the command character.
fn run_command(cmd: u8) {
    match cmd {
        // Restart the machine immediately.
        b'b' => crate::process::reboot::force_reboot(),
        // Force a crash (a dump is created if crash dumping is configured).
        b'c' => {
            crate::println!("sysrq: crashing the kernel on request");
            panic!("sysrq 'c' — deliberate crash");
        }
        // Display every lock currently held — Linux's sysrq 'd' prints
        // the /proc/locks rows.
        b'd' => {
            let locks = crate::fs::procfs::locks::render();
            if locks.is_empty() {
                crate::println!("sysrq: no locks held");
            } else {
                crate::println!("{}", locks.trim_end());
            }
        }
        // Send SIGTERM to all processes except init.
        b'e' => signal_all_except_init(crate::signal::Signal::SIGTERM as i32),
        // Invoke the OOM killer.
        b'f' => {
            let killed = crate::mm::oom_kill::sysrq_oom_kill();
            crate::println!(
                "sysrq: OOM killer {}",
                if killed { "killed a process" } else { "found nothing to kill" }
            );
        }
        // Send SIGKILL to all processes except init (upstream sysrq-i;
        // 'e' is the SIGTERM twin).
        b'i' => signal_all_except_init(crate::signal::Signal::SIGKILL as i32),
        // Secure Access Key: kill the programs attached to the console.
        b'k' => {
            crate::println!("sysrq: SAK is not supported (no virtual console)");
        }
        // Display a stack backtrace for every active CPU.
        b'l' => dump_all_cpu_stacks(),
        // Write the current memory information to the console.
        b'm' => {
            let info = crate::fs::procfs::meminfo::generate();
            if let Ok(text) = core::str::from_utf8(&info) {
                crate::println!("{}", text);
            }
            crate::debug::memwatch::dump_mem();
        }
        // Make real-time tasks nice-able.
        b'n' => {
            crate::println!("sysrq: making RT tasks nice-able is not supported");
        }
        // Power the system off.
        b'o' => crate::process::reboot::force_power_off(),
        // Write the current registers and flags to the console.
        b'p' => crate::debug::backtrace::dump_regs_inline(),
        // Display the armed per-CPU high-resolution timer lists.
        b'q' => {
            crate::println!("sysrq: hrtimer lists are not supported");
        }
        // Disable keyboard raw mode (x86 console).
        b'r' => {
            crate::println!("sysrq: keyboard raw mode is not supported");
        }
        // Synchronize every mounted filesystem.
        b's' => {
            if let Err(e) = crate::fs::ext4::ext4_shutdown_sync() {
                crate::println!("sysrq: filesystem sync failed, err={}", e);
            } else {
                crate::println!("sysrq: filesystems synced");
            }
        }
        // Write the current task list and task information to the console.
        b't' => crate::debug::taskdump::dump_all_tasks("sysrq"),
        // reference sysrq 'l' — show a backtrace of all active CPUs
        // (NMI delivery exists only on x86_64 here, same as hardlockup)
        #[cfg(feature = "x86_64")]
        b'l' => {
            let me = crate::arch::cpu_id() as usize;
            let mut m = 0u64;
            for c in 0..crate::config::MAX_CPUS.min(64) {
                if c != me && crate::arch::smp::cpu_started(c) {
                    m |= 1u64 << c;
                }
            }
            crate::debug::nmi_backtrace::trigger_cpumask_backtrace(m);
        }
        // Remount all mounted filesystems read-only.
        b'u' => {
            crate::println!("sysrq: remounting read-only is not supported");
        }
        // Restore the framebuffer console forcibly.
        b'v' => {
            crate::println!("sysrq: framebuffer console restore is not supported");
        }
        // Display tasks stuck in uninterruptible/blocked state.
        b'w' => dump_blocked_tasks(),
        // Dump the ftrace buffer (the reference's sysrq-ftrace-dump:
        // "z — Dump the ftrace buffer"; kernel/trace/trace.c
        // sysrq_ftrace_dump -> ftrace_dump(DUMP_ALL) prints the ring
        // through the console — flood is the point: this is how a hung
        // machine shows its last function-call tail).
        b'z' => {
            crate::println!("sysrq: dumping the ftrace buffer");
            crate::println!("{}", crate::trace::render_trace());
        }
        // Architecture-specific (xmon / PMU registers / TLB dump).
        b'x' | b'y' => {
            crate::println!("sysrq: command '{}' is architecture-specific", cmd as char);
        }
        // Set the console log level (0-9).
        b'0'..=b'9' => {
            let level = cmd - b'0';
            crate::printk::set_console_loglevel(level);
            crate::println!("sysrq: console loglevel set to {}", level);
        }
        // 'h' and every unlisted key print the help text — the upstream
        // table has no 'R', so a write of 'R' prints the help here too,
        // exactly like Linux. (Kernel-log replay is /dev/kmsg + dmesg,
        // not a sysrq command.)
        _ => print_help(),
    }
}

/// Send `sig` to every process except init (pid 1).
fn signal_all_except_init(sig: i32) {
    let mut sent = 0u32;
    crate::process::pid_hash::pid_hash_for_each_task(|task| {
        // SAFETY: the pid-hash walk hands out live task pointers.
        let pid =  (*task).pid() ;
        if pid > 1 {
            let _ = crate::signal::send_signal(pid, sig);
            sent += 1;
        }
    });
    crate::println!("sysrq: signal {} sent to {} tasks", sig, sent);
}

/// Display a stack backtrace for every active CPU (Linux sysrq 'l').
///
/// Rux has no per-CPU register capture, so the per-CPU view is the
/// current task of each CPU plus the kernel-text words on its stack —
/// the same shape the hung-task detector reports.
fn dump_all_cpu_stacks() {
    // The calling CPU's own backtrace, symbolized (Linux's 'l' prints
    // a backtrace per CPU; the other CPUs' stacks are scanned below).
    crate::debug::backtrace::dump_stack();
    let currents = crate::sched::sched::grq_diag_cpu_currents();
    for (cpu, (pid, is_idle, task)) in currents.iter().enumerate() {
        if task.is_null() {
            crate::println!("CPU{}: no current task", cpu);
            continue;
        }
        // SAFETY: per-CPU current task pointer, read-only diagnostics.
        let t: &crate::process::task::Task = crate::process::edges::borrow_task(*task);
        crate::println!(
            "CPU{}: pid={} state={:#x} on_cpu={} idle={}",
            cpu,
            pid,
            t.state().bits(),
            t.on_cpu() as u8,
            is_idle
        );
        print_task_stack_words(t);
    }
}

/// Print the kernel-text words found on a task's kernel stack.
fn print_task_stack_words(task: &crate::process::task::Task) {
    #[cfg(feature = "x86_64")]
    extern "C" {
        static __stext: u8;
        static __etext: u8;
    }
    #[cfg(not(feature = "x86_64"))]
    extern "C" {
        static _stext: u8;
        static _etext: u8;
    }
    #[cfg(feature = "x86_64")]
    let lo = core::ptr::addr_of!(__stext) as u64;
    #[cfg(feature = "x86_64")]
    let hi = core::ptr::addr_of!(__etext) as u64;
    #[cfg(not(feature = "x86_64"))]
    let lo = core::ptr::addr_of!(_stext) as u64;
    #[cfg(not(feature = "x86_64"))]
    let hi = core::ptr::addr_of!(_etext) as u64;

    let sp = task.thread().sp;
    if (sp >> 48) != 0xffff || (sp & 7) != 0 || sp <= 0x1000 {
        crate::println!("  (no kernel stack: sp={:#x})", sp);
        return;
    }
    let base = sp as *const u64;
    crate::println!("  sp={:#x} text:", sp);
    let mut shown = 0;
    for k in 0..80 {
        // SAFETY: diagnostic read within the task's own kernel stack.
        let v = crate::fs::edges::volatile_read_at(base, k);
        if v >= lo && v < hi && (v & 1) == 0 {
            crate::println!("    {:#x}", v);
            shown += 1;
            if shown >= 8 {
                break;
            }
        }
    }
    if shown == 0 {
        crate::println!("    (no kernel-text words on the stack)");
    }
}

/// Display tasks stuck in uninterruptible/blocked state (Linux sysrq 'w').
fn dump_blocked_tasks() {
    let mut count = 0u32;
    crate::process::pid_hash::pid_hash_for_each_task(|task| {
        // SAFETY: the pid-hash walk hands out live task pointers.
        let t: &crate::process::task::Task =  &*task ;
        let state = t.state().bits();
        // TASK_UNINTERRUPTIBLE / TASK_KILLABLE / TASK_NOLOAD: the states
        // a task can sit in while blocked on I/O.
        const BLOCKED_STATES: u32 = (1 << 1) | (1 << 7) | (1 << 9);
        if state & BLOCKED_STATES != 0 && t.pid() != 0 {
            count += 1;
            crate::println!(
                "blocked: pid={} state={:#x} on_cpu={} ti_cpu={}",
                t.pid(),
                state,
                t.on_cpu() as u8,
                t.ti_cpu()
            );
            print_task_stack_words(t);
        }
    });
    if count == 0 {
        crate::println!("sysrq: no blocked tasks");
    }
}

/// The SysRq help text (Linux's 'h' command).
fn print_help() {
    crate::println!("SysRq : HELP");
    crate::println!("sysrq: b       - reboot");
    crate::println!("sysrq: c       - crash");
    crate::println!("sysrq: d       - display every lock currently held");
    crate::println!("sysrq: e       - SIGTERM to all processes except init");
    crate::println!("sysrq: f       - invoke the OOM killer");
    crate::println!("sysrq: h       - show this help");
    crate::println!("sysrq: i       - SIGKILL to every process except init");
    crate::println!("sysrq: l       - stack backtrace for every active CPU");
    crate::println!("sysrq: m       - memory information");
    crate::println!("sysrq: p       - current registers and flags");
    crate::println!("sysrq: s       - sync every mounted filesystem");
    crate::println!("sysrq: t       - task list and task information");
    crate::println!("sysrq: w       - tasks stuck in uninterruptible state");
    crate::println!("sysrq: 0-9     - set the console log level");
    crate::println!("sysrq: _cmd    - run several commands in sequence");
}

// ============================================================================
// /proc/sys/kernel/sysrq — the mask (the reference's __sysrq_enabled).
//
// Reference semantics (Documentation/admin-guide/sysrq.rst):
//   0  = disable every SysRq function;
//   1  = enable all functions (the mainline default,
//        CONFIG_MAGIC_SYSRQ_DEFAULT_ENABLE = 1);
//   >1 = a per-function-class bitmask (include/linux/sysrq.h):
//        0x0002 loglevel, 0x0004 keyboard (SAK/unraw), 0x0008 dumps
//        (tasks/regs/mem/timers/locks/backtraces), 0x0010 sync,
//        0x0020 remount-ro, 0x0040 signalling (e/i/f), 0x0080
//        boot/poweroff, 0x0100 nice-RT.
// A masked-off operation prints the reference's "SysRq: This sysrq
// operation is disabled." line. Unlisted keys fall to the help text
// without a mask check (the reference's table lookup fails first).
static SYSRQ_MASK: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// Read-back for the sysctl.
pub fn mask_value() -> u32 {
    SYSRQ_MASK.load(core::sync::atomic::Ordering::Relaxed)
}

/// Sysctl write side: the raw mask (0/1/bitmask, no range validation —
/// the reference proc handler is an unconstrained int and 1 keeps its
/// "all" meaning on read-back).
pub fn set_mask_value(v: u32) {
    SYSRQ_MASK.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// Does the current mask allow the operation class `bit`?
#[inline]
fn sysrq_allows(bit: u32) -> bool {
    let v = mask_value();
    v == 1 || (v != 0 && v & bit != 0)
}

/// The per-command enable_mask, the upstream sysrq_key_table values
/// (include/linux/sysrq.h SYSRQ_ENABLE_*). `None` for keys with no
/// upstream table entry (they print help, ungated).
fn enable_mask(cmd: u8) -> Option<u32> {
    match cmd {
        b'0'..=b'9' => Some(0x0002),                 // SYSRQ_ENABLE_LOG
        b'r' | b'k' => Some(0x0004),                 // SYSRQ_ENABLE_KEYBOARD
        b'c' | b'd' | b'l' | b'm' | b'p' | b'q' | b't' | b'w' | b'x' | b'y' | b'z' => {
            Some(0x0008)                             // SYSRQ_ENABLE_DUMP
        }
        b's' => Some(0x0010),                        // SYSRQ_ENABLE_SYNC
        b'u' => Some(0x0020),                        // SYSRQ_ENABLE_REMOUNT
        b'e' | b'f' | b'i' => Some(0x0040),          // SYSRQ_ENABLE_SIGNAL
        b'b' | b'o' => Some(0x0080),                 // SYSRQ_ENABLE_BOOT
        b'n' => Some(0x0100),                        // SYSRQ_ENABLE_RTNICE
        _ => None,
    }
}

/// Write handler for `/proc/sysrq-trigger`.
pub fn write_trigger(buf: &[u8]) -> i32 {
    let text = match core::str::from_utf8(buf) {
        Ok(t) => t.trim(),
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    if text.is_empty() {
        // The guest's `echo c > file` writes the command and the trailing
        // newline as SEPARATE write() calls: the empty second write is a
        // no-op, not an error.
        return buf.len() as i32;
    }
    if let Some(rest) = text.strip_prefix('_') {
        // Several commands in sequence: the underscore prefix is Linux's
        // way of saying "every following character is a command".
        for cmd in rest.bytes() {
            gated_run(cmd);
        }
    } else {
        // Otherwise only the first character is handled.
        gated_run(text.as_bytes()[0]);
    }
    buf.len() as i32
}

/// One command with the kernel.sysrq mask check (the reference's
/// __handle_sysrq check_mask step: a table entry whose enable_mask the
/// mask does not cover prints the disabled line instead of running).
fn gated_run(cmd: u8) {
    match enable_mask(cmd) {
        Some(bit) if !sysrq_allows(bit) => {
            crate::println!("SysRq: This sysrq operation is disabled.");
        }
        _ => run_command(cmd),
    }
}
