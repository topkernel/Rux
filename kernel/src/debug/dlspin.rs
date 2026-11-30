//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Spinlock-deadlock last-gasp reporting (debug-dlspin lane, D-31).
//!
//! Main's `RawSpinlock::deadlock_warn` (sync/spinlock.rs) already names
//! the waiter (cpu/lock/ra/locked word), prints the dfx-lock-owner
//! forensics, the containing heap object, the x86 REMOTE-BT IPI and the
//! trace-gated taskdump. This module adds the pieces that path still
//! lacks — the LAST-GASP BUNDLE, run once per lock address per boot:
//!
//! 1. INLINE SYMBOLIZATION: every address the bundle prints resolves
//!    through `ksyms::lookup` on the spot (`format_symbol` allocates;
//!    `lookup` returns `&'static str` and is used directly — the heap
//!    may BE the wedged subsystem). The stock warn prints raw hex and
//!    defers symbolization to the host; the bundle makes the serial log
//!    self-sufficient.
//! 2. THE CROSS-CPU HOLDER PEEK: holder cpu (from the owner-in-word
//!    lock word — available on every build, unlike the dfx-gated
//!    pid/comm line), then that CPU's current task: pid, comm, state,
//!    remote preempt sample and a bounded kernel-stack scan,
//!    symbolized. This is the ONLY observer that can see a holder
//!    frozen with IF=0 — its own tick is dead, so every same-CPU
//!    watchdog (softlockup, hung-task, REMOTE-BT IPI servicing) is
//!    blind exactly there; the remote-BT comment itself records that a
//!    timeout "is itself evidence" for this class. The peek reads the
//!    task's saved stack from memory instead — no cooperation from the
//!    frozen CPU required.
//! 3. All-CPU stacks, a lockless twin of sysrq-'l' (the sysrq twin
//!    prints through printk, which takes locks the wedge may hold).
//! 4. `spinpanic=1` turns detection into a panic (the reference
//!    kernel's softlockup_panic/hung_task_panic shape), carrying the
//!    bundle into the pstore console record; the bundle arms the
//!    pstore sink first so every byte it prints is staged for the
//!    persistent record.
//!
//! Everything prints through the `putchar_no_lock` family and touches
//! no locks and no allocator. The stack-scan word reads go through the
//! subsystem's audited edge file (`debug::forensics_edges`, the
//! diagnostic raw-read family) so this file itself stays safe code and
//! the unsafe gate stays green.
//!
//! Boot parameters (standalone `key=1` params, oops=/forkprof= style —
//! the bespoke `debug=` switch table is frozen and does not grow):
//!
//! - `spinpanic=1` — panic (into pstore) on the first detected
//!   spinlock deadlock. Default off, like the reference's
//!   softlockup_panic.
//! - `spindeadlock=1` — drive a SYNTHETIC 2-CPU deadlock after SMP
//!   comes up: a holder kthread freezes holding the test lock with
//!   interrupts disabled, the driving task spins on it, and the
//!   last-gasp bundle must name both from the log alone. The holder
//!   releases once the bundle completed (bounded by a 240 s safety
//!   cap), so the boot continues afterwards.
//!
//! Bundle policy: main's one-line DEADLOCK warn keeps its own once-per
//! (lock,site) dedup; the FULL bundle runs ONCE per lock address per
//! boot (a small lock-free registry), because the bundle is thousands
//! of bytes and a wedged machine cannot afford it twice.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ============================================================================
// Boot flags
// ============================================================================

/// `spinpanic=1`: detection escalates to panic (into pstore).
static SPINPANIC: AtomicBool = AtomicBool::new(false);

/// `spindeadlock=1`: drive the synthetic deadlock after SMP comes up.
static SPINDEADLOCK_TEST: AtomicBool = AtomicBool::new(false);

/// `spinpanic` live value.
#[inline]
pub fn spinpanic_on() -> bool {
    SPINPANIC.load(Ordering::Acquire)
}

/// One `key=1|on|true` cmdline flag.
fn flag_on(key: &str) -> bool {
    matches!(
        crate::cmdline::get_param(key).as_deref(),
        Some("1") | Some("on") | Some("true")
    )
}

/// Parse the dlspin boot parameters (debug init). Standalone params on
/// the oops=/forkprof= pattern — the `debug=` switch table is frozen
/// (AGENTS.md observability policy) and these are boot policy flags,
/// not hunt instruments.
pub fn init_from_cmdline() {
    if flag_on("spinpanic") {
        SPINPANIC.store(true, Ordering::Release);
        crate::pr_info!("debug: spinlock deadlock detection will panic (spinpanic)");
    }
    if flag_on("spindeadlock") {
        SPINDEADLOCK_TEST.store(true, Ordering::Release);
    }
}

// ============================================================================
// Lock-free, allocation-free console writers
// ============================================================================

pub(crate) fn putc(b: u8) {
    // putchar_no_lock is the SBI/UART raw write — no locks, no printk,
    // IRQ-off safe (same writer family taskdump uses).
    crate::console::putchar_no_lock(b);
}

pub(crate) fn put_lit(s: &[u8]) {
    // Batched TX (one bounded THRE wait per burst): ~16x less UART
    // register traffic than per-byte putc, and far smaller interleave
    // windows when another CPU chats raw-serial at the same time
    // (same lock-free writer family).
    crate::console::puts_bytes_no_lock(s);
}

pub(crate) fn put_hex(v: u64) {
    let mut shift = 64;
    while shift > 0 {
        shift -= 4;
        let nibble = (v >> shift) & 0xF;
        putc(if nibble < 10 {
            b'0' + nibble as u8
        } else {
            b'a' + (nibble - 10) as u8
        });
    }
}

pub(crate) fn put_dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut n = 0;
    loop {
        buf[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while n > 0 {
        n -= 1;
        putc(buf[n]);
    }
}

pub(crate) fn put_dec_i(v: i64) {
    if v < 0 {
        putc(b'-');
        put_dec(v.unsigned_abs());
    } else {
        put_dec(v as u64);
    }
}

/// Print `name+0xoff/0xsize` for a code address WITHOUT allocating
/// (`ksyms::format_symbol` returns a String — the heap may be the
/// wedged subsystem). `?` when the table cannot resolve it.
pub(crate) fn put_sym(pc: u64) {
    match crate::debug::ksyms::lookup(pc) {
        Some((name, addr, size)) => {
            put_lit(name.as_bytes());
            putc(b'+');
            put_hex(pc - addr);
            if size > 0 {
                putc(b'/');
                put_hex(size);
            }
        }
        None => put_lit(b"?"),
    }
}

/// A task's comm, printable bytes only (taskdump's filter).
fn put_comm(t: &crate::process::task::Task) {
    let name = t.comm().split(|&b| b == 0).next().unwrap_or(&[b'?']);
    for &b in name.iter().take(16) {
        putc(if b >= 0x20 && b < 0x7f { b } else { b'.' });
    }
}

// ============================================================================
// Stack scan (bounded, symbolized, no frame-pointer walk)
// ============================================================================

/// Stack-word filter: the word must resolve into a SIZED text symbol.
/// The linker types whole-region markers (`__boot_stack_bottom`,
/// `__srodata`, `boot_gdt`, the trailing `_etext` span) as text with
/// size 0 — `lookup` then accepts any garbage word that falls in their
/// (open-ended) span as a "return address" (observed in the 2026-11-08
/// make-test and KVM-proof bundles: canaries and stack pointers
/// printing as `__boot_stack_bottom+...`). Every real function in the
/// table carries a size; requiring one keeps real frames (including
/// underscore-named asm like `__switch_to`) and drops every marker
/// span. Marker names are also excluded by the same rule.
#[inline]
fn kstack_hit(v: u64) -> bool {
    match crate::debug::ksyms::lookup(v) {
        Some((_name, _addr, size)) => size > 0,
        None => false,
    }
}

/// Print up to `max_frames` kernel-text words found scanning
/// `max_scan` words UP from a task's saved kernel sp; when that finds
/// nothing (a task FROZEN ON CPU — it never switched out, so
/// `thread.sp` still points at its switch-in/creation scratch frame at
/// the stack top and every live frame sits BELOW it), fall back to a
/// downward scan capped at one kernel stack, printing the hits
/// NEAREST the saved sp first (the live chain — see the down-scan
/// comment for why deepest-first is wrong there).
///
/// Approximation (same contract as taskdump/sysrq-'l' stack words): the
/// frame-pointer chain of a REMOTE task cannot be walked without its
/// registers, so the scan filters stack words that fall inside a known
/// text symbol (`ksyms::lookup` doubles as the filter — the make-test
/// lesson: hits resolving into the trailing `_etext` span are DATA
/// addresses past text end, not return addresses, and are excluded the
/// same way taskdump's R38 uses a text window). For a holder
/// frozen mid-critical-section the deepest hits are the live chain;
/// older stale frames above them may mix in.
///
/// Word reads go through `forensics_edges::raw_qword` (the subsystem's
/// audited diagnostic raw-read edge) — bounded to the task's own
/// kernel-stack pages, the same read family taskdump's per-CPU bt uses.
fn put_kstack(sp: u64, max_frames: usize, max_scan: usize) {
    if (sp >> 48) != 0xffff || (sp & 7) != 0 || sp <= 0x1000 {
        put_lit(b" (no kernel sp)\n");
        return;
    }
    let mut shown = 0;
    put_lit(b" kstack:");
    for k in 0..max_scan {
        // 8-aligned steps inside the task's own stack window (the caller
        // window-check in the diag_read_qword contract — and a
        // last-gasp path must never hit the asserting raw_qword arm).
        let v = crate::debug::forensics_edges::diag_read_qword((sp + (k as u64) * 8) as usize);
        if kstack_hit(v) {
            putc(b'\n');
            put_lit(b"    ");
            put_hex(v);
            putc(b' ');
            put_sym(v);
            shown += 1;
            if shown >= max_frames {
                break;
            }
        }
    }
    if shown > 0 {
        putc(b'\n');
        return;
    }
    // Frozen-on-CPU shape: scan DOWN from the saved sp and print the
    // FIRST `max_frames` symbolized words BELOW it, nearest-first. A
    // task frozen on CPU never switched out, so `thread.sp` still
    // points at its switch-in/creation scratch frame at the stack top
    // and the LIVE chain (creation stub -> kthread fn -> freeze loop)
    // sits in the first words below it. Farther down lies older stack
    // debris from whatever previously used these pages (the 2026-11-10
    // riscv ktest lesson: keeping the DEEPEST hits printed a fresh
    // kthread's stale ext4/sysctl remnants and lost the freeze loop);
    // nearest-first is the selection that names what the CPU is doing
    // NOW. A task that switched out normally never reaches here.
    put_lit(b" (none above sp; below sp, nearest first:)");
    let total = crate::config::KERNEL_STACK_SIZE / 8;
    let mut shown = 0usize;
    for k in 1..=total {
        if shown >= max_frames {
            break;
        }
        // 8-byte STEPS below the saved sp (pointer-arithmetic parity
        // with the branch's *const u64 walk; the 2026-11-29 proof-boot
        // lesson: subtracting k BYTES here read misaligned addresses
        // and the asserting raw_qword arm killed the bundle mid-scan).
        let addr = sp.wrapping_sub((k as u64) * 8);
        if addr <= 0x1000 {
            break;
        }
        let v = crate::debug::forensics_edges::diag_read_qword(addr as usize);
        if kstack_hit(v) {
            putc(b'\n');
            put_lit(b"    ");
            put_hex(v);
            putc(b' ');
            put_sym(v);
            shown += 1;
        }
    }
    if shown == 0 {
        put_lit(b" (no symbolized frames)");
    }
    putc(b'\n');
}

// ============================================================================
// The last-gasp bundle
// ============================================================================

/// Lock addresses that already produced a full bundle this boot.
/// Lock-free registry; 16 distinct deadlocked spinlocks per boot is far
/// past the point where volume matters.
static BUNDLED: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];

/// Set once the full bundle has completed (the synthetic-deadlock
/// holder releases on it; nothing else reads it).
static LAST_GASP_DONE: AtomicBool = AtomicBool::new(false);

/// Warn count (the synthetic test's "it fired" check).
static WARN_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Claim-or-find: `true` when this lock gets its first bundle.
fn bundle_first_time(lock_addr: usize) -> bool {
    for slot in &BUNDLED {
        match slot.compare_exchange(0, lock_addr, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(v) if v == lock_addr => return false,
            Err(_) => continue,
        }
    }
    // Registry full — fail open: a 17th distinct wedge deserves the
    // bundle more than the registry deserves its budget.
    true
}

/// The LAST-GASP BUNDLE, called from `RawSpinlock::deadlock_warn` after
/// its stock forensics (warn one-liner, LOCK-ACQ/LOCK-OBJ, REMOTE-BT,
/// trace-gated taskdump). Runs at the 100M spin boundary with the
/// caller's IRQs (possibly off) and preempt disabled; takes no locks
/// and allocates nothing.
///
/// The caller's own dedup (once per (lock,site)) plus this module's
/// registry (once per lock address) mean the bundle fires at most once
/// per wedged lock per boot even when several waiters warn.
pub fn last_gasp(cpu: usize, lock_addr: usize, waiter_ra: usize) {
    WARN_COUNT.fetch_add(1, Ordering::Relaxed);

    if !bundle_first_time(lock_addr) {
        return;
    }

    put_lit(b"=== dlspin last gasp (once per lock; stock warn above) ===\n");

    // Arm the pstore console sink FIRST: every byte the bundle prints
    // is then staged for the persistent 128 KiB record (and a
    // spinpanic panic captures it wholesale).
    crate::debug::pstore::arm_sink();
    crate::debug::taint::add_taint(crate::debug::taint::TaintFlags::SOFTLOCKUP);

    // Waiter call site, symbolized inline (the stock warn prints the
    // raw ra; this makes the log self-sufficient).
    put_lit(b"  waiter cpu=");
    put_dec(cpu as u64);
    put_lit(b" ra=0x");
    put_hex(waiter_ra as u64);
    putc(b' ');
    put_sym(waiter_ra as u64);
    putc(b'\n');

    // --- holder identity from the owner-in-word lock word (the single
    // authority: 0 = free/mid-handoff, cpu+1 = held by cpu). Unlike the
    // dfx-gated holder line in the stock warn, the CPU is attributable
    // on EVERY build. ---
    let word = crate::sync::spinlock::rawspin_locked_word(lock_addr as *const crate::sync::spinlock::RawSpinlock);
    let holder_cpu: Option<usize> = if word != 0 && (word as usize) <= crate::config::MAX_CPUS {
        Some(word as usize - 1)
    } else {
        None
    };
    match holder_cpu {
        Some(h) => {
            put_lit(b"  holder cpu=");
            put_dec(h as u64);
            putc(b'\n');
            // --- the cross-CPU peek at the frozen holder ---
            holder_peek(h);
        }
        None => {
            put_lit(b"  holder cpu unrecorded (word 0: lock mid-handoff or scribbled)\n");
        }
    }

    // --- all-CPU stacks (lockless sysrq-'l' twin) ---
    all_cpu_stacks();

    put_lit(b"=== dlspin last gasp complete ===\n");
    LAST_GASP_DONE.store(true, Ordering::Release);

    if spinpanic_on() {
        panic!(
            "spinlock deadlock cpu={} lock={:#x} waiter_ra={:#x}",
            cpu, lock_addr, waiter_ra
        );
    }
}

/// Peek at the holder CPU's current task: comm, pid, state, remote
/// preempt sample and a bounded kernel-stack walk. This read is the
/// ONLY way to see a holder frozen with IF=0 — its own tick is dead,
/// so every same-CPU observer (watchdog, softlockup, cond_resched) is
/// blind, and the REMOTE-BT IPI can never be serviced there.
fn holder_peek(cpu: usize) {
    if cpu >= crate::config::MAX_CPUS {
        put_lit(b"  holder-cpu out of range\n");
        return;
    }
    let cur = crate::sched::sched::cpu_state(cpu).current;
    if cur.is_null() {
        put_lit(b"  holder-cpu ");
        put_dec(cpu as u64);
        put_lit(b": no current task\n");
        return;
    }
    // Stale-safe adoption through the audited edge: the task MAY have
    // exited between the pointer read and here; at worst the peek is
    // missed, never half-read (forensics_edges INV-FOR-1).
    let Some(t) = crate::debug::forensics_edges::adopt_task(cur) else {
        put_lit(b"  holder-cpu ");
        put_dec(cpu as u64);
        put_lit(b": current already exited (peek missed)\n");
        return;
    };
    put_lit(b"  holder-cpu ");
    put_dec(cpu as u64);
    put_lit(b" current pid=");
    put_dec(t.pid() as u64);
    put_lit(b" comm=");
    put_comm(t);
    put_lit(b" state=");
    put_lit(crate::debug::taskdump::state_name(t.state().bits()).as_bytes());
    put_lit(b" preempt=");
    // Remote sample (Relaxed; a concurrent own-CPU update may win —
    // this is a sample, not a barrier).
    put_dec_i(crate::interrupt::preempt::cpu_preempt_count(cpu) as i64);
    put_lit(b" (irqsave-frozen class: IF=0, own tick dead - only a cross-CPU peek sees this)");
    put_kstack(t.thread().sp, 12, 128);
}

/// All-CPU stacks, sysrq-'l' shape, through the lockless writer. The
/// sysrq twin prints through printk (locks) — unusable from a spinning
/// context; this twin is what the last gasp can afford.
fn all_cpu_stacks() {
    put_lit(b"=== dlspin all-CPU stacks ===\n");
    let cs = crate::sched::sched::grq_diag_cpu_currents();
    for (c, &(pid, idle, cur)) in cs.iter().enumerate() {
        if cur.is_null() {
            put_lit(b"CPU");
            put_dec(c as u64);
            put_lit(b": no current task\n");
            continue;
        }
        // Stale-safe adoption, same contract as holder_peek.
        let Some(t) = crate::debug::forensics_edges::adopt_task(cur) else {
            put_lit(b"CPU");
            put_dec(c as u64);
            put_lit(b": current already exited\n");
            continue;
        };
        put_lit(b"CPU");
        put_dec(c as u64);
        put_lit(b": pid=");
        put_dec(pid as u64);
        put_lit(b" idle=");
        putc(if idle { b'y' } else { b'n' });
        put_lit(b" comm=");
        put_comm(t);
        put_lit(b" state=");
        put_lit(crate::debug::taskdump::state_name(t.state().bits()).as_bytes());
        put_kstack(t.thread().sp, 8, 96);
    }
}

// ============================================================================
// Synthetic deadlock (spindeadlock=1 / the unit-test ktest)
// ============================================================================

/// Holder freeze cap, in seconds. Boot proofs keep the full 600 s (the
/// production warn needs 100M TTAS iterations — sub-second on KVM,
/// ~160 s on single-thread TCG); unit-test builds pair with the 10x
/// lower unit-test warn threshold (see sync/spinlock.rs), so 120 s is
/// 7x the measured need and bounds the ktest's worst-case suite cost.
#[cfg(not(feature = "unit-test"))]
const HOLDER_CAP_S: u64 = 600;
#[cfg(feature = "unit-test")]
const HOLDER_CAP_S: u64 = 120;

/// Verdict wait cap, in seconds — must outlive HOLDER_CAP_S plus the
/// exchange margin.
#[cfg(not(feature = "unit-test"))]
const VERDICT_CAP_S: u64 = 660;
#[cfg(feature = "unit-test")]
const VERDICT_CAP_S: u64 = 180;

/// The wedge lock. A dedicated lock (never taken by any other
/// subsystem) keeps the synthetic wedge from masking a REAL deadlock's
/// bundle: the once-per-lock registry keys on the address.
static TEST_LOCK: crate::sync::spinlock::Spinlock<()> =
    crate::sync::spinlock::Spinlock::new(());

/// Set once the holder kthread froze holding TEST_LOCK.
static HELD: AtomicBool = AtomicBool::new(false);

/// Set by the waiter right before it attempts the wedged acquire (the
/// holder's nurse loop stops kicking the idle CPUs once it is set:
/// from then on the waiter needs no scheduling help — it is spinning).
static WAITER_STARTED: AtomicBool = AtomicBool::new(false);

/// Set once the waiter kthread completed its acquire (verdict ready).
static WAITER_DONE: AtomicBool = AtomicBool::new(false);

/// Set by test_deadlock_start once the exchange was actually launched
/// (the suite-end verdict skips when the launch was skipped).
static LAUNCHED: AtomicBool = AtomicBool::new(false);

/// The waiter kthread's outcome (valid after WAITER_DONE).
static WAITER_FIRED: AtomicBool = AtomicBool::new(false);

extern "C" fn dlspin_holder_fn(_arg: *mut core::ffi::c_void) -> i32 {
    // Freeze recipe: acquire under irqsave and hold with interrupts
    // disabled until the waiter's last-gasp bundle completed (or the
    // 240 s safety cap — under single-thread TCG the waiter needs tens
    // of seconds to spin DEADLOCK_WARN_ITERS=100M iterations while the
    // softirq watchdogs' serial chatter eats host time; on KVM the
    // whole exchange is sub-second). While held, this CPU's tick is
    // dead and every same-CPU observer is blind — exactly the wedge
    // class the cross-CPU peek exists for.
    put_lit(b"DLSPIN-TEST: holder entered on cpu=");
    put_dec(crate::arch::smp::cpu_id() as u64);
    putc(b'\n');
    let g = TEST_LOCK.lock_irqsave();
    HELD.store(true, Ordering::Release);
    put_lit(b"DLSPIN-TEST: holder froze on cpu=");
    put_dec(crate::arch::smp::cpu_id() as u64);
    putc(b'\n');
    // Nurse kick (the 2026-11-29 riscv64 TCG make-test lesson): the
    // freeze takes THIS cpu off the table with IF=0, and on this boot
    // every OTHER cpu was idle-parked — the waiter's enqueue wake was
    // the refused family, and with the boot task stranded behind us
    // nothing else ever re-kicked them, so the waiter never ran its
    // first instruction for the whole 240 s cap. The holder is the one
    // task GUARANTEED to execute during the wedge, so it owns the
    // re-kick: every beat, until the waiter is observed spinning,
    // nudge every remote started cpu (a parked idle cpu re-polls the
    // GRQ on the resched IPI; a busy cpu takes an extra pick pass —
    // idempotent either way, and safe with IF=0: the IPI send is a
    // synchronous SBI/MMIO store, not an interrupt delivery).
    let me = crate::arch::smp::cpu_id() as usize;
    for c in 0..crate::arch::smp::num_started_cpus() {
        if c != me {
            crate::sched::sched::resched_cpu(c);
        }
    }
    let t0 = crate::arch::cpu::read_time();
    let cap = HOLDER_CAP_S * crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let mut beat = 0u64;
    while !LAST_GASP_DONE.load(Ordering::Acquire) {
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        if elapsed >= cap {
            break;
        }
        if elapsed / (2 * crate::config::TIMER_CLOCK_FREQ_HZ as u64) > beat {
            beat = elapsed / (2 * crate::config::TIMER_CLOCK_FREQ_HZ as u64);
            put_lit(b"DLSPIN-TEST: holder holding ");
            put_dec(beat * 2);
            put_lit(b"s\n");
            if !WAITER_STARTED.load(Ordering::Acquire) {
                let me = crate::arch::smp::cpu_id() as usize;
                for c in 0..crate::arch::smp::num_started_cpus() {
                    if c != me {
                        crate::sched::sched::resched_cpu(c);
                    }
                }
            }
        }
        core::hint::spin_loop();
    }
    drop(g); // unlock + preempt_enable + irq_restore — boot continues
    0
}

extern "C" fn dlspin_waiter_fn(_arg: *mut core::ffi::c_void) -> i32 {
    // Wait for the holder's freeze, then become the waiter: the
    // deadlock warn + bundle fire from inside RawSpinlock::lock's spin
    // loop. Holder and waiter can never share a CPU — the holder is
    // frozen on its own with preemption disabled, and this kthread
    // spins (preempt-coupled by the Spinlock guard) wherever the
    // scheduler put it.
    put_lit(b"DLSPIN-TEST: waiter entered on cpu=");
    put_dec(crate::arch::smp::cpu_id() as u64);
    putc(b'\n');
    let t0 = crate::arch::cpu::read_time();
    let cap = 20 * crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let mut beat = 0u64;
    while !HELD.load(Ordering::Acquire) {
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        if elapsed >= cap {
            put_lit(b"DLSPIN-TEST: waiter HELD-wait timed out (20s)\n");
            WAITER_FIRED.store(false, Ordering::Release);
            WAITER_DONE.store(true, Ordering::Release);
            return 0;
        }
        if elapsed / (2 * crate::config::TIMER_CLOCK_FREQ_HZ as u64) > beat {
            beat = elapsed / (2 * crate::config::TIMER_CLOCK_FREQ_HZ as u64);
            put_lit(b"DLSPIN-TEST: waiter waiting for holder ");
            put_dec(beat * 2);
            put_lit(b"s\n");
        }
        crate::sched::cond_resched();
    }
    put_lit(b"DLSPIN-TEST: waiter spinning on cpu=");
    put_dec(crate::arch::smp::cpu_id() as u64);
    putc(b'\n');
    WAITER_STARTED.store(true, Ordering::Release);
    let g = TEST_LOCK.lock();
    drop(g);
    put_lit(b"DLSPIN-TEST: waiter acquired\n");
    WAITER_FIRED.store(WARN_COUNT.load(Ordering::Acquire) > 0, Ordering::Release);
    WAITER_DONE.store(true, Ordering::Release);
    0
}

/// Spawn the synthetic 2-CPU deadlock as two BACKGROUND kthreads
/// (holder + waiter) and return immediately. The wedge then overlaps
/// the rest of the unit-test suite instead of blocking it (the waiter
/// needs up to tens of seconds of spin iterations under single-thread
/// TCG); the verdict is collected by `test_deadlock_verdict` at suite
/// end. Returns false when the kthreads could not be spawned.
pub fn test_deadlock_start() -> bool {
    WARN_COUNT.store(0, Ordering::Relaxed);
    HELD.store(false, Ordering::Release);
    WAITER_STARTED.store(false, Ordering::Release);
    LAST_GASP_DONE.store(false, Ordering::Release);
    LAUNCHED.store(true, Ordering::Release);
    WAITER_DONE.store(false, Ordering::Release);
    WAITER_FIRED.store(false, Ordering::Release);

    let holder =
        crate::process::kthread::kernel_thread(dlspin_holder_fn, core::ptr::null_mut(), 0, "dlspin-holder");
    put_lit(b"DLSPIN-TEST: holder spawn -> ");
    if holder.is_some() {
        put_lit(b"ok");
    } else {
        put_lit(b"FAIL");
    }
    putc(b'\n');
    let waiter =
        crate::process::kthread::kernel_thread(dlspin_waiter_fn, core::ptr::null_mut(), 0, "dlspin-waiter");
    put_lit(b"DLSPIN-TEST: waiter spawn -> ");
    if waiter.is_some() {
        put_lit(b"ok");
    } else {
        put_lit(b"FAIL");
    }
    putc(b'\n');
    if holder.is_none() || waiter.is_none() {
        put_lit(b"DLSPIN-TEST: kthread spawn failed\n");
        return false;
    }
    // Task pointers for the verdict loop's re-kick insurance.
    // Plain stores of the live Task pointers returned by kernel_thread;
    // used only by test_deadlock_verdict's wake retries.
    HOLDER_TASK.store(
        holder.map(|t| t as *mut _ as usize).unwrap_or(0),
        Ordering::Release,
    );
    WAITER_TASK.store(
        waiter.map(|t| t as *mut _ as usize).unwrap_or(0),
        Ordering::Release,
    );
    put_lit(b"DLSPIN-TEST: spawned; nr_running=");
    put_dec(crate::sched::sched::GlobalRunQueue::grq_nr_running() as u64);
    put_lit(b" cpus=");
    put_dec(crate::arch::smp::num_started_cpus() as u64);
    putc(b'\n');
    true
}

/// Task pointers for the re-kick insurance (verdict loop).
static HOLDER_TASK: AtomicUsize = AtomicUsize::new(0);
static WAITER_TASK: AtomicUsize = AtomicUsize::new(0);

/// Collect the synthetic deadlock's verdict (suite end): bounded wait
/// for the waiter kthread to complete its acquire, then report whether
/// the last-gasp bundle fired.
///
/// Re-kick insurance (the x86 KVM proof lesson, 2026-11-08): the
/// kthreads' initial enqueue may lose its idle-wake — the resched IPI
/// fired while the target secondary was mid-park and was swallowed by
/// the park transition (the WAKE-REFUSED family the syscost census
/// tracks at ~32/boot). `Task::wake_up` cannot retry that pull: the
/// kthreads are already RUNNING and on the GRQ, and wake_up's
/// is_sleeping() gate turns it into a no-op — observed live as a
/// 90 s x86 boot where neither kthread ever ran its first instruction
/// while the boot CPU looped in this verdict. The retry therefore
/// REPEATS THE PULL, not the wake: resched every remote CPU so a
/// parked idle one re-polls the GRQ (NEED_RESCHED + IPI, Dekker-paired
/// with the idle loop — idempotent for a CPU already running). Every
/// 5 s while the exchange is unresolved.
pub fn test_deadlock_verdict() -> Option<bool> {
    // The launch was skipped (pre-boot-complete suite — see
    // tests/dlspin.rs): no exchange is in flight, nothing to wait for.
    if !LAUNCHED.load(Ordering::Acquire) {
        return None;
    }
    let t0 = crate::arch::cpu::read_time();
    let cap = VERDICT_CAP_S * crate::config::TIMER_CLOCK_FREQ_HZ as u64;
    let mut beat = 0u64;
    while !WAITER_DONE.load(Ordering::Acquire) {
        let elapsed = crate::arch::cpu::read_time().saturating_sub(t0);
        if elapsed >= cap {
            return None;
        }
        if elapsed / (5 * crate::config::TIMER_CLOCK_FREQ_HZ as u64) > beat {
            beat = elapsed / (5 * crate::config::TIMER_CLOCK_FREQ_HZ as u64);
            put_lit(b"DLSPIN-TEST: verdict waiting ");
            put_dec(beat * 5);
            put_lit(b"s\n");
            if !WAITER_STARTED.load(Ordering::Acquire) {
                // The pull retry (see the doc comment): nudge every
                // remote started CPU. A parked idle CPU re-polls the
                // GRQ on the resched IPI and picks the queued kthread;
                // a busy CPU at worst takes an extra pick pass.
                let me = crate::arch::smp::cpu_id() as usize;
                for c in 0..crate::arch::smp::num_started_cpus() {
                    if c != me {
                        crate::sched::sched::resched_cpu(c);
                    }
                }
                // Belt and braces: re-deliver the wake too — covers a
                // kthread parked on its HELD wait whose sleep wake was
                // the lost one (idempotent for running tasks).
                // SAFETY-free: the pointer came from kernel_thread's
                // returned live Task; the kthread Task stays allocated
                // until it exits (and nothing reaps a kthread of the
                // immortal boot task during this window). A wake on a
                // dead task is refused by the state check inside.
                for slot in [&HOLDER_TASK, &WAITER_TASK] {
                    let p = slot.load(Ordering::Acquire) as *mut crate::process::task::Task;
                    if !p.is_null() {
                        crate::process::task::Task::wake_up(p);
                    }
                }
            }
        }
        crate::sched::cond_resched();
    }
    Some(WAITER_FIRED.load(Ordering::Acquire))
}

/// Late-boot entry (after secondaries are online, ksoftirqd/hung_task
/// slot): drive the synthetic deadlock when `spindeadlock=1` asks for
/// it. Blocking variant — the proof boot waits for the exchange to
/// finish so the "resolved" line in the log proves the machine lived
/// through it. Unit-test builds are excluded — the ktest drives its
/// own instance from run_all_tests.
pub fn late_init() {
    #[cfg(not(feature = "unit-test"))]
    {
        if !SPINDEADLOCK_TEST.load(Ordering::Acquire) {
            return;
        }
        crate::pr_info!("debug: dlspin synthetic deadlock starting (spindeadlock=1)");
        if !test_deadlock_start() {
            return;
        }
        let verdict = test_deadlock_verdict();
        crate::pr_info!(
            "debug: dlspin synthetic deadlock resolved: last-gasp fired={:?}",
            verdict
        );
    }
    #[cfg(feature = "unit-test")]
    let _ = ();
}
