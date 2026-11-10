//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Console driver — UART 16550A with interrupt-driven RX
//!
//! Split initialization:
//! - `early_init()`: basic MMIO setup, enable FIFOs (before PLIC)
//! - `init_irq()`: enable RX interrupt, register IRQ handler (after PLIC)
//!
//! Zero-unsafe (mainline minimal-first collection, 2026-11-27): the
//! per-arch UART hardware byte edges live in kernel/src/unsafe.rs
//! (INV-CONSOLE-UART-1); x86 port IO goes through the audited safe
//! arch::cpu::{inb,outb} edges.
#![forbid(unsafe_code)]

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use crate::sync::spinlock::{Spinlock, SpinlockGuard, SpinlockIrqGuard};

#[cfg(any(feature = "riscv64", feature = "aarch64"))]
use crate::arch::mm::fixmap::uart_virt_addr;

// ============================================================================
// UART 16550A Register Offsets
// ============================================================================

#[cfg(feature = "x86_64")]
const UART_THR: usize = 0; // Transmit Holding Register (write)
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const UART_RBR: usize = 0; // Receive Buffer Register (read)
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const UART_IER: usize = 1; // Interrupt Enable Register
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const UART_IIR: usize = 2; // Interrupt Identification Register (read)
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const UART_FCR: usize = 2; // FIFO Control Register (write)
#[cfg(feature = "x86_64")]
const UART_LCR: usize = 3; // Line Control Register
#[cfg(feature = "x86_64")]
const UART_MCR: usize = 4; // Modem Control Register
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const UART_LSR: usize = 5; // Line Status Register

// IER bits
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const IER_RX_ENABLE: u8 = 0x01; // Enable RX data interrupt

// FCR bits
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const FCR_ENABLE_FIFO: u8 = 0x01; // Enable FIFOs
#[cfg(feature = "x86_64")]
const FCR_CLEAR_RX: u8 = 0x02; // Clear receive FIFO
#[cfg(feature = "x86_64")]
const FCR_CLEAR_TX: u8 = 0x04; // Clear transmit FIFO

// LSR bits
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const LSR_DR: u8 = 0x01; // Data Ready
#[cfg(feature = "x86_64")]
const LSR_THRE: u8 = 0x20; // THR Empty

// ============================================================================
// Console TX stall tracking (printk-wedge, OH b140 family)
// ============================================================================

/// The x86_64 `putc` used to poll LSR.THRE forever. A stalled emulated
/// UART (host under memory pressure, chardev flush stall, KVM exit storm)
/// then froze the emitting CPU *while it held the printk console emit
/// lock* — every other CPU printked into that lock and spun, and the box
/// wedged (OH decisive round b140: 1-in-5 boots, CPU0 inside
/// emit_to_console with IF=0, CPU1 mid-line at "len "). `putc` now bounds
/// the THRE wait, drops the byte, and latches this flag so every
/// subsequent byte costs a single probe until THRE returns. Losing a byte
/// beats wedging the box — Linux 8250 drivers bound their TX waits the
/// same way.
#[cfg(feature = "x86_64")]
static TX_STALLED: AtomicBool = AtomicBool::new(false);

/// Bytes dropped due to TX stalls (diagnostic; reported on recovery).
static TX_DROPPED: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Recovery was observed; a notice should be printed from a context where
/// printk is not re-entrancy-guarded (see `report_tx_stall_recovery`).
static TX_RECOVERY_PENDING: AtomicBool = AtomicBool::new(false);

/// `read_time()` stamp of the last recovery notice, for rate limiting.
static TX_LAST_NOTICE: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// Bytes since the last LSR probe while TX_STALLED is latched. A probe is
/// one `inb` = one KVM VM exit, which on a host-loaded box costs tens of
/// microseconds to milliseconds of WALL time — sc166's 1000 ms IRQ-off
/// windows symbolized (exact-binary, 74c5cf88) to enable_irq/outb/inb in
/// exactly this path: with a probe per dropped byte, a 130-char diagnostic
/// line during a chardev outage burned up to a second of IF=0. Probe at
/// most once per 32 bytes instead; bytes lost in between are storm-garbage
/// diagnostics anyway (sc167 storm gate).
#[cfg(feature = "x86_64")]
static TX_SINCE_PROBE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// WALL-TIME bound for one LSR.THRE wait (time ticks; 250 µs). The old
/// budget counted iterations (UART_TX_POLL_BUDGET, 1e6 tries), and one
/// `inb` under KVM costs a VM exit (~1-2 µs), so 1e6 tries is a 1-2 s
/// spin. Every THRE wait runs either with IRQs disabled (the UART
/// irqsave lock, IRQ-context printk) or inside a syscall holding it —
/// so a slow/stalled chardev turned that budget into multi-second
/// IRQ-off windows: TIMER-SOFTIRQ-STALL ~1 s ages, TIMER-LATE-FIRE
/// 1-4 s, WAKE-STRANDED outliers (the launcher-line IPC perf gate,
/// 2026-10-20). A healthy QEMU 16550 with a draining chardev asserts
/// THRE on the first probe; the previous 2 ms bound was sized for a
/// full 16-byte FIFO drain at 115200, but sc166 showed the WAIT branch
/// itself (not just the drop probes) holding IF=0 for 1000 ms windows
/// under host load, because each probe's VM exit burns wall time while
/// the TSC budget keeps running. 250 µs covers a two-char hiccup with
/// margin; beyond it the TX_STALLED latch/drop discipline takes over
/// (one bounded wait per episode, one probe per 32 bytes afterwards).
#[cfg(feature = "x86_64")]
const UART_THRE_WAIT_TICKS: u64 = crate::config::TIMER_CLOCK_FREQ_HZ / 4000;

/// Print a rate-limited notice (once per second) about how many bytes the
/// console TX stall dropped. Called from the printk entry paths BEFORE
/// the per-CPU re-entrancy guard is taken: a notice issued from inside
/// the guarded emit path would be silently dropped by that same guard.
/// On non-x86_64 targets the stall latch is never set, so this is an
/// inexpensive no-op (one relaxed-ish atomic swap).
pub fn report_tx_stall_recovery() {
    if !TX_RECOVERY_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let now = crate::arch::cpu::read_time();
    let last = TX_LAST_NOTICE.load(Ordering::Acquire);
    // One notice per second of wall time.
    if last != 0 && now.saturating_sub(last) < crate::config::TIMER_CLOCK_FREQ_HZ {
        // Too soon: re-arm so the next printk retries after the window.
        TX_RECOVERY_PENDING.store(true, Ordering::Release);
        return;
    }
    let dropped = TX_DROPPED.swap(0, Ordering::AcqRel);
    if dropped == 0 {
        return;
    }
    TX_LAST_NOTICE.store(now, Ordering::Release);
    crate::printk::printk_ln(
        crate::printk::loglevel::KERN_WARNING,
        format_args!("console: UART TX stalled, dropped {} bytes", dropped),
    );
}

/// UART IRQ number on QEMU virt
#[cfg(feature = "riscv64")]
const UART_IRQ: u32 = 10;

// ============================================================================
// SPSC Ring Buffer for RX
// ============================================================================

/// Ring buffer size (power of 2 for cheap modulo)
const UART_RX_BUF_SIZE: usize = 1024;

/// Global UART RX ring buffer — the `safety::ring::SpscRing` primitive
/// (INV-RING-*): IRQ producer, CAS consumer (fork'd children sharing
/// stdin are MULTIPLE consumers — the R27-1 first-byte-loss family is
/// owned by the primitive's get() CAS loop now, not by hand-rolled
/// index arithmetic here).
static UART_RX_BUF: crate::safety::ring::SpscRing<u8, UART_RX_BUF_SIZE> =
    crate::safety::ring::SpscRing::new();

/// Set once init_irq() has registered the RX IRQ handler. While clear,
/// task-context code may poll RBR directly (early boot); once set, the
/// IRQ handler is the ONLY context allowed to consume hardware RX —
/// a task-context RBR read racing the handler on another CPU pops bytes
/// out of order (getchar got 'c' while 'e' went to the ring →
/// "echo" arriving as "ceho") or duplicates the stale RBR value.
static UART_IRQ_ARMED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Rolling match position for the DFX "DUMP!" magic (RX IRQ context only).
/// Atomics instead of `static mut`: the RX IRQ is the only writer, but a
/// plain atomic removes the shared-mutable-static hazard outright.
static DUMP_MAGIC_POS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Rolling-match position for the "LEDGER!" accounting-census magic
/// (the ledger trigger; retired cmdline token rux:ledger (retired dfx=ledger)). The RX handler only latches debug::ledger::PENDING — the
/// census itself runs from the timer softirq (see ledger.rs).
static LEDGER_MAGIC_POS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Rolling match position for the serial Ctrl-Alt-Del sequence (RX IRQ
/// context only). The xterm/modifier encoding of Ctrl+Alt+Delete is
/// CSI 3;7~ (ESC [ 3 ; 7 ~): tilcode 3 = Delete, modifier 7 = 1 + Ctrl(4)
/// + Alt(2) — what a real terminal emulator sends for the combo. The
/// sequence stays in the RX ring (a raw-mode reader just sees unknown
/// escape bytes); only the CAD latch side effect fires.
static CAD_SEQ_POS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// Ctrl-Alt-Del over the serial console: ESC [ 3 ; 7 ~ (xterm CSI-u style
/// modifier encoding — see CAD_SEQ_POS).
const CAD_MAGIC: &[u8; 6] = b"\x1b[3;7~";

/// Wait queue for blocking reads — readers sleep here when buffer is empty.
static UART_READ_WAITQ: crate::process::wait::WaitQueueHead =
    crate::process::wait::WaitQueueHead::new();

// ============================================================================
// UART base address
// ============================================================================

#[cfg(feature = "x86_64")]
const COM1_BASE: u16 = 0x3f8;

#[cfg(feature = "riscv64")]
fn get_uart_base() -> usize {
    uart_virt_addr()
}

// ============================================================================
// UART driver
// ============================================================================

pub struct Uart;

impl Uart {
    pub const fn new() -> Self {
        Self
    }

    /// Write single character to UART
    #[inline(never)]
    pub fn putc(&self, c: u8) {
        // pstore-lite: while the panic sink is armed, every console byte
        // is staged for the persistent record. One relaxed load on the
        // disarmed path (the UART store dominates this function either
        // way).
        crate::debug::pstore::sink(c);

        #[cfg(feature = "aarch64")]
        // INV-CONSOLE-UART-1 (the audited edge): uart_virt_addr() is the
        // PL011 fixmap VA once the early map is installed (mmu_init::init
        // → fixmap::init_uart_fixmap), the identity physical address
        // before that (boot.S idmap still live) — both are valid MMIO
        // data-register addresses.
        crate::boot_edges::pl011_dr_store(uart_virt_addr(), c);

        #[cfg(feature = "riscv64")]
        // INV-CONSOLE-UART-1: get_uart_base() returns the mapped MMIO
        // address of the UART data register; the edge stores the byte.
        crate::boot_edges::uart_dr_store_riscv(get_uart_base(), c);

        #[cfg(feature = "x86_64")]
        {
            // syscost probe (default OFF — one load + branch per byte;
            // armed by enable_debug_syscost): per-byte UART cost + IF=0 zone
            // attribution. v3 gates the zone push/pop on the REAL flag
            // (EFLAGS): an IF=1 putc must not touch the zone stack (it
            // is preemptible and can migrate); an IF=0 putc cannot
            // migrate, so the push/pop pair is balanced by construction.
            let probe = crate::debug::syscost::on();
            let t0 = if probe {
                crate::arch::cpu::read_counter()
            } else {
                0
            };
            let if0 = probe && !crate::arch::cpu::get_interrupts_state();
            if if0 {
                crate::debug::syscost::zone_uart_push();
            }
            let mut polls: u64 = 0;
            'putc: {
                // Fast path while a stall is latched: probe at most once per
                // 32 bytes (each probe is a VM exit; see TX_SINCE_PROBE); if
                // THRE is back, unlatch and fall through to the normal write;
                // if not, drop the byte immediately (bounded cost per stall
                // episode).
                if TX_STALLED.load(Ordering::Acquire) {
                    if TX_SINCE_PROBE.fetch_add(1, Ordering::Relaxed) < 32 {
                        TX_DROPPED.fetch_add(1, Ordering::Relaxed);
                        break 'putc;
                    }
                    TX_SINCE_PROBE.store(0, Ordering::Relaxed);
                    if probe {
                        polls += 1;
                    }
                    if read_reg(COM1_BASE, UART_LSR) & LSR_THRE != 0 {
                        TX_STALLED.store(false, Ordering::Release);
                        TX_RECOVERY_PENDING.store(true, Ordering::Release);
                    } else {
                        TX_DROPPED.fetch_add(1, Ordering::Relaxed);
                        break 'putc;
                    }
                }
                // Poll LSR bit 5 (THR Empty) before writing THR — the 8250
                // drops characters written while the shift register is busy.
                // BOUNDED by WALL TIME (UART perf gate, 2026-10-20): the old
                // 1e6-try budget was 1-2 s of IRQ-off/lock-held spin under
                // KVM when the chardev stalled (one `inb` = one VM exit).
                // The wait runs with the UART irqsave lock held (or from
                // IRQ-context printk with IF=0), so those spins were exactly
                // the TIMER-SOFTIRQ-STALL / TIMER-LATE-FIRE episodes. Give
                // up after UART_THRE_WAIT_TICKS of read_time(), latch the
                // stall, and drop the byte.
                let start = crate::arch::cpu::read_time();
                if probe {
                    polls += 1;
                }
                while read_reg(COM1_BASE, UART_LSR) & LSR_THRE == 0 {
                    if probe {
                        polls += 1;
                    }
                    if crate::arch::cpu::read_time().saturating_sub(start)
                        >= UART_THRE_WAIT_TICKS
                    {
                        TX_STALLED.store(true, Ordering::Release);
                        TX_SINCE_PROBE.store(0, Ordering::Relaxed);
                        TX_DROPPED.fetch_add(1, Ordering::Relaxed);
                        break 'putc;
                    }
                    core::hint::spin_loop();
                }
                // SAFETY: COM1 THR is the standard 8250 data port.
                 write_reg(COM1_BASE, UART_THR, c) ;
            }
            if if0 {
                crate::debug::syscost::zone_uart_pop();
            }
            if probe {
                let dt = crate::arch::cpu::read_counter().saturating_sub(t0);
                crate::debug::syscost::uart_putc_note(dt, polls, if0);
            }
        }
    }

    /// Leg-54 item C (perf-report 8.10.24: the sampler's fmt/console block
    /// is ~33% of launcher kernel time, and the sc357 OH boot emits 7.3MB
    /// of serial — per-byte putc costs one LSR `inb` + one THR `outb` = 2
    /// VM exits per byte under KVM). Batched TX: one bounded THRE wait +
    /// ONE `rep outsb` string-IO per FIFO-sized burst (the 16550 TX FIFO
    /// is 16 bytes with FCR enabled at init; THRE means the FIFO can take
    /// a full burst) — 2 exits per 16 bytes instead of 2 per byte. The
    /// stall latch discipline is the same shape as putc's: a burst that
    /// cannot see THRE within UART_THRE_WAIT_TICKS latches the stall and
    /// the REST of the batch is dropped (byte-dropping under a stalled
    /// chardev is the documented putc contract).
    pub fn puts_batch(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // pstore-lite must still see every byte (plain stores, no IO).
        for &b in bytes {
            crate::debug::pstore::sink(b);
        }
        #[cfg(feature = "riscv64")]
        {
            // MMIO stores under TCG: per-byte stays for now (the riscv
            // fleet's console row is its own measurement). INV-CONSOLE-
            // UART-1 — the audited per-byte DR edge.
            let addr = get_uart_base();
            for &b in bytes {
                crate::boot_edges::uart_dr_store_riscv(addr, b);
            }
        }
        #[cfg(feature = "aarch64")]
        {
            // PL011 batched TX: one DR store per byte, no FR/TXFF poll —
            // QEMU's pl011 model sinks DR writes synchronously (the TX
            // FIFO it models affects RX-side backpressure, and putc above
            // already writes DR unpolled). uart_virt_addr() is the fixmap
            // VA once mmu_init installs it, the identity physical address
            // before that (both valid data-register addresses, same
            // contract as putc). No recursion concern: IMSC arms only the
            // RX and receive-timeout interrupts, so the console's own DR
            // writes never raise a serial IRQ, and printk-side
            // re-entrancy is covered by the per-CPU IN_PRINTK guard.
            // INV-CONSOLE-UART-1 — the audited per-byte DR edge.
            let addr = uart_virt_addr();
            for &b in bytes {
                crate::boot_edges::pl011_dr_store(addr, b);
            }
        }
        #[cfg(feature = "x86_64")]
        {
            const FIFO_BURST: usize = 16;
            let probe = crate::debug::syscost::on();
            let t0 = if probe { crate::arch::cpu::read_counter() } else { 0 };
            let if0 = probe && !crate::arch::cpu::get_interrupts_state();
            if if0 {
                crate::debug::syscost::zone_uart_push();
            }
            let mut polls: u64 = 0;
            let mut consumed: usize = 0;
            'batch: for chunk in bytes.chunks(FIFO_BURST) {
                let drop_rest = |consumed: usize| {
                    TX_DROPPED.fetch_add(
                        (bytes.len().saturating_sub(consumed)) as u64,
                        Ordering::Relaxed,
                    );
                };
                if TX_STALLED.load(Ordering::Acquire) {
                    if TX_SINCE_PROBE.fetch_add(1, Ordering::Relaxed) < 32 {
                        drop_rest(consumed);
                        break 'batch;
                    }
                    TX_SINCE_PROBE.store(0, Ordering::Relaxed);
                    polls += 1;
                    if read_reg(COM1_BASE, UART_LSR) & LSR_THRE != 0 {
                        TX_STALLED.store(false, Ordering::Release);
                        TX_RECOVERY_PENDING.store(true, Ordering::Release);
                    } else {
                        drop_rest(consumed);
                        break 'batch;
                    }
                }
                // Bounded THRE wait (same wall-clock budget as putc).
                let start = crate::arch::cpu::read_time();
                polls += 1;
                while read_reg(COM1_BASE, UART_LSR) & LSR_THRE == 0 {
                    polls += 1;
                    if crate::arch::cpu::read_time().saturating_sub(start)
                        >= UART_THRE_WAIT_TICKS
                    {
                        TX_STALLED.store(true, Ordering::Release);
                        TX_SINCE_PROBE.store(0, Ordering::Relaxed);
                        drop_rest(consumed);
                        break 'batch;
                    }
                    core::hint::spin_loop();
                }
                // INV-CONSOLE-UART-1 (the audited edge): COM1 THR is the
                // standard 8250 data port; the string IO writes exactly
                // chunk.len() bytes, DF cleared per the ABI before `rep`.
                crate::boot_edges::com1_rep_outsb(COM1_BASE, chunk);
                consumed += chunk.len();
            }
            if if0 {
                crate::debug::syscost::zone_uart_pop();
            }
            if probe {
                let dt = crate::arch::cpu::read_counter().saturating_sub(t0);
                crate::debug::syscost::uart_putc_note(dt, polls, if0);
            }
        }
    }

    /// Lossless variant of [`puts_batch`] for USER-facing console writes
    /// (/dev/console, /dev/ttyS0 write(2)). The printk contract may drop
    /// the rest of a batch when the chardev stalls (a wedged box beats a
    /// lost diagnostic line), but USER DATA must never be silently
    /// dropped — condev_write historically reported full success over
    /// this drop path, and bulk user output (hiperf report, script
    /// echoes) vanished under printk churn (TASK 87.7#2). Returns the
    /// number of bytes actually emitted; on a stall it returns early so
    /// the caller can retry with yields (bounded) and report a POSIX
    /// partial write.
    #[cfg(feature = "x86_64")]
    pub fn puts_batch_user(&self, bytes: &[u8]) -> usize {
        if bytes.is_empty() {
            return 0;
        }
        // pstore-lite sees every byte we EMIT (same as puts_batch).
        const FIFO_BURST: usize = 16;
        let mut consumed: usize = 0;
        for chunk in bytes.chunks(FIFO_BURST) {
            let start = crate::arch::cpu::read_time();
            while read_reg(COM1_BASE, UART_LSR) & LSR_THRE == 0 {
                if crate::arch::cpu::read_time().saturating_sub(start)
                    >= UART_THRE_WAIT_TICKS
                {
                    // Stalled: do NOT latch TX_STALLED (that discipline
                    // belongs to printk), do NOT drop — hand the count
                    // back to the caller.
                    return consumed;
                }
                core::hint::spin_loop();
            }
            // SAFETY: same COM1 THR string-IO as puts_batch.
            unsafe {
                core::arch::asm!(
                    "cld",
                    "rep outsb",
                    in("dx") COM1_BASE,
                    in("rcx") chunk.len() as u64,
                    in("rsi") chunk.as_ptr(),
                    lateout("rcx") _,
                    lateout("rsi") _,
                    options(nostack)
                );
            }
            consumed += chunk.len();
            for &b in chunk {
                crate::dfx::pstore::sink(b);
            }
        }
        consumed
    }

    /// Non-x86 user path: the MMIO/PL011 sinks are synchronous (no stall
    /// state exists) — everything is emitted, report it.
    #[cfg(not(feature = "x86_64"))]
    pub fn puts_batch_user(&self, bytes: &[u8]) -> usize {
        self.puts_batch(bytes);
        bytes.len()
    }

}

/// Global UART console (protected by spinlock, SMP safe)
static UART: Spinlock<Uart> = Spinlock::new(Uart::new());

// ============================================================================
// Initialization
// ============================================================================

/// Early console initialization — basic MMIO setup, enable FIFOs.
///
/// Called before PLIC init. Safe to use for polling putchar/getchar.
#[cfg(feature = "riscv64")]
pub fn early_init() {
    // Enable UART FIFOs — QEMU virt does NOT pre-enable them.
    // Without FIFOs, the UART has only a 1-byte receive buffer,
    // causing overrun errors and data loss.
    // Use trigger level 1 (default) for lowest latency — every
    // character generates an interrupt. QEMU does not implement
    // the character timeout interrupt, so higher trigger levels
    // can lose short inputs.
    let base = get_uart_base();
    
        // RESCUE any byte already sitting in RBR before the FIFO switch.
        //
        // Enabling the FIFOs (FCR bit 0, 0->1) FORCE-CLEARS the receiver:
        // QEMU's serial.c turns the enable-flag change into an RX-FIFO
        // reset (RFR), and a real 16550A behaves the same. With the FIFO
        // still off at most ONE byte can be pending in RBR (QEMU's
        // chardev back-pressures the rest into the host socket), so
        // without this drain the FIRST character of the first serial
        // input after boot is destroyed exactly here ("ls" -> "s",
        // "for i in..." -> "or i in..."). Read it into the kernel ring
        // so the first reader still gets it — the byte ordering is
        // preserved (ring first, then the FIFO bytes drained later).
        //
        // Producer-safety: at this point IRQs are off, the UART RX
        // interrupt is not armed, and only the boot hart runs — the
        // ring's single-producer invariant holds.
        if read_reg(base, UART_LSR) & LSR_DR != 0 {
            UART_RX_BUF.put(read_reg(base, UART_RBR));
        }
        write_reg(base, UART_FCR, FCR_ENABLE_FIFO);
    
}

#[cfg(feature = "x86_64")]
pub fn early_init() {
    // Standard 8250 bring-up on COM1: program the divisor latch (115200
    // baud), 8N1, enable+clear FIFOs, and raise DTR/RTS/OUT2 so the
    // serial link is live. Polling TX/RX only — no IRQ wiring here.
    // SAFETY: COM1 ports 0x3f8..0x3ff are the canonical 8250 range.
    
        write_reg(COM1_BASE, UART_IER, 0x00); // mask interrupts for now
        write_reg(COM1_BASE, UART_LCR, 0x80); // DLAB on
        write_reg(COM1_BASE, 0x00, 0x01); // divisor low = 1 (115200)
        write_reg(COM1_BASE, 0x01, 0x00); // divisor high
        write_reg(COM1_BASE, UART_LCR, 0x03); // 8N1, DLAB off
        write_reg(COM1_BASE, UART_FCR, FCR_ENABLE_FIFO | FCR_CLEAR_RX | FCR_CLEAR_TX);
        write_reg(COM1_BASE, UART_MCR, 0x0b); // DTR | RTS | OUT2
    
}

#[cfg(not(any(feature = "riscv64", feature = "x86_64")))]
pub fn early_init() {}

/// Legacy init — forwards to early_init for backward compatibility.
pub fn init() {
    early_init();
}

/// Late initialization — enable RX interrupt and register IRQ handler.
///
/// Must be called after PLIC and IRQ framework are initialized.
#[cfg(feature = "riscv64")]
pub fn init_irq() {
    let base = get_uart_base();
    // SAFETY: base is a valid UART MMIO base address; the register accesses
    // below are safe in this single-hart, IRQs-off boot context.
    
        // Drain bytes that accumulated in the 16-byte RX FIFO between
        // early_init() and now (the RX IRQ was not armed yet, so nothing
        // else moved them) into the ring. Without this, input sent during
        // that window is capped by the FIFO depth and overrun-lost beyond
        // 16 bytes — the same cold-boot first-command family as the
        // early_init() rescue above. External IRQs are still masked at
        // this point on every hart (SEIE is enabled later, secondaries
        // are not up yet), so the drain cannot race the IRQ handler.
        while read_reg(base, UART_LSR) & LSR_DR != 0 {
            UART_RX_BUF.put(read_reg(base, UART_RBR));
        }

        // Enable RX data available interrupt
        write_reg(base, UART_IER, IER_RX_ENABLE);

        // Read LSR to clear any pending error flags (OE, PE, FE, BI).
        let _lsr = read_reg(base, UART_LSR);
    

    // Complete any stale PLIC claims for UART IRQ on all harts.
    for hart in 0..crate::config::MAX_CPUS {
        if let Some(claimed) = crate::drivers::intc::plic::claim(hart) {
            crate::drivers::intc::plic::complete(hart, claimed);
        }
    }

    // Register UART IRQ handler. From here on the handler owns hardware RX:
    // arm the flag only on success so a failed registration keeps the
    // (safe) task-context polling fallback.
    if crate::interrupt::request_irq(
        UART_IRQ,
        uart_irq_handler,
        0, // Not shared
        "UART",
        0,
    ).is_ok() {
        UART_IRQ_ARMED.store(true, Ordering::Release);
    }
}

/// x86_64: interrupt-driven RX on PIC line 4 (COM1). Same contract as the
/// riscv64 twin — once armed, the IRQ handler is the only context that
/// consumes hardware RX; task-context readers go through the ring.
#[cfg(feature = "x86_64")]
pub fn init_irq() {
    fn uart4_irq_line() {
        // serial8250_default_handle_irq shape: read IIR first and return
        // on "no interrupt pending" instead of polling LSR.DR, so a spurious
        // or late line assertion costs one port read and never touches RBR.
        // (Reading IIR does NOT clear the FIFO character-timeout
        // indication, only an RBR read does, and it is not what fixed the
        // console going deaf: that was two cpus racing the 8259 INTA, see
        // the LINT0 comment in apic::init_secondary.)
        let iir = read_reg(COM1_BASE, UART_IIR);
        if iir & 0x01 != 0 {
            return;
        }
        let mut received = 0usize;
        while read_reg(COM1_BASE, UART_LSR) & LSR_DR != 0 {
            // SAFETY: COM1 RBR read consumes the byte; the handler owns
            // hardware RX (see UART_IRQ_ARMED).
            let c =  read_reg(COM1_BASE, UART_RBR) ;
            UART_RX_BUF.put(c);
            tty_isig_record(c);
            // DUMP!/Ctrl-Alt-Del magic matchers (riscv64 twin parity —
            // the x86 handler used to lack both, costing a whole debug
            // session on the INTx-storm hang: no diagnostic input path
            // exists when every task is starved).
            uart_rx_debug_magic(c);
            received += 1;
        }
        if received > 0 {
            UART_READ_WAITQ.wake_up_one();
            wake_console_tty_readers();
        }
    }

    if crate::arch::trap::request_irq_line_named(4, "serial", uart4_irq_line) {
        // SAFETY: COM1 IER is the standard 8250 interrupt-enable port.
         write_reg(COM1_BASE, UART_IER, IER_RX_ENABLE) ;
        UART_IRQ_ARMED.store(true, Ordering::Release);
    }
}

#[cfg(not(any(feature = "riscv64", feature = "x86_64", feature = "aarch64")))]
pub fn init_irq() {}

// ============================================================================
// UART register helpers
// ============================================================================

#[cfg(feature = "riscv64")]
fn write_reg(base: usize, offset: usize, val: u8) {
    // INV-MMIO-1: the ns16550a register file at the mapped UART base.
    crate::safety::mmio::MmioRegion::new(base + offset, 1).write_u8(0, val);
}

#[cfg(feature = "riscv64")]
fn read_reg(base: usize, offset: usize) -> u8 {
    crate::safety::mmio::MmioRegion::new(base + offset, 1).read_u8(0)
}

#[cfg(feature = "x86_64")]
fn write_reg(base: u16, offset: usize, val: u8) {
    // `base + offset` is a valid 8250 register port; arch::cpu::outb is
    // the audited safe port-IO edge (the asm lives in arch/x86_64/cpu.rs).
    crate::arch::cpu::outb(base + offset as u16, val)
}

#[cfg(feature = "x86_64")]
fn read_reg(base: u16, offset: usize) -> u8 {
    // Same audited safe port-IO edge (arch::cpu::inb).
    crate::arch::cpu::inb(base + offset as u16)
}

// ============================================================================
// UART IRQ handler
// ============================================================================

/// RX-byte debug magics shared by both arch UART RX paths.
///
/// - "DUMP!" (armed by the rux:taskdump tracepoint (retired token rux:taskdump (retired dfx=taskdump))): the RX interrupt is the only code
///   guaranteed to still run when every task is wedged (silent-hang form —
///   no spinlock to trip the deadlock watchdog), which is exactly when a
///   task snapshot is needed. Rolling-window match so the sequence may
///   sit anywhere in the byte stream.
/// - Serial Ctrl-Alt-Del (always armed — C.A.D is a standard console
///   feature, not a debug switch): only latches an atomic; the actual
///   signal/cascade runs in task context via cad_deliver_pending() (the
///   ISIG rule: never walk the pid hash from the RX IRQ).
fn uart_rx_debug_magic(c: u8) {
    // RX-IRQ context only (single writer per matcher); the rolling
    // positions are plain atomics, so this whole function is safe code.
    // DFX taskdump magic trigger (dfx-migrate: the rux:taskdump
    // event IS the gate; kind=SYSRQ fires when the magic lands).
    if crate::trace::EVENT_TASKDUMP.armed() {
        const MAGIC: &[u8; 5] = b"DUMP!";
        let pos = DUMP_MAGIC_POS.load(Ordering::Relaxed);
        let next = if pos < MAGIC.len() && c == MAGIC[pos] {
            pos + 1
        } else if c == MAGIC[0] {
            1
        } else {
            0
        };
        DUMP_MAGIC_POS.store(next, Ordering::Relaxed);
        if next == MAGIC.len() {
            DUMP_MAGIC_POS.store(0, Ordering::Relaxed);
            crate::drivers::virtio::vw_report("dump");
            crate::debug::taskdump::dump_all_tasks("uart-magic");
            crate::ipc::binder::binder_dfx_dump();
        }
    }

    // Accounting-ledger magic trigger (the ledger trigger; retired cmdline token rux:ledger (retired dfx=ledger)): latch only — the
    // census is printk-heavy and runs from the timer softirq.
    if crate::trace::EVENT_LEDGER.armed() {
        const LMAGIC: &[u8; 7] = b"LEDGER!";
        let pos = LEDGER_MAGIC_POS.load(Ordering::Relaxed);
        let next = if pos < LMAGIC.len() && c == LMAGIC[pos] {
            pos + 1
        } else if c == LMAGIC[0] {
            1
        } else {
            0
        };
        LEDGER_MAGIC_POS.store(next, Ordering::Relaxed);
        if next == LMAGIC.len() {
            LEDGER_MAGIC_POS.store(0, Ordering::Relaxed);
            crate::debug::ledger::PENDING.store(true, core::sync::atomic::Ordering::Release);
        }
    }

    let pos = CAD_SEQ_POS.load(Ordering::Relaxed);
    let next = if pos < CAD_MAGIC.len() && c == CAD_MAGIC[pos] {
        pos + 1
    } else if c == CAD_MAGIC[0] {
        1
    } else {
        0
    };
    CAD_SEQ_POS.store(next, Ordering::Relaxed);
    if next == CAD_MAGIC.len() {
        CAD_SEQ_POS.store(0, Ordering::Relaxed);
        crate::process::reboot::ctrl_alt_del_latch();
    }
}

/// UART interrupt handler — drain hardware FIFO into ring buffer.
#[cfg(feature = "riscv64")]
fn uart_irq_handler(_irq: u32, _dev_id: usize) -> crate::interrupt::IrqReturn {
    #[cfg(feature = "riscv64")]
    {
        let base = get_uart_base();
        let mut chars_received: usize = 0;

                // SAFETY: base is a valid UART MMIO base address; reading IIR/LSR/RBR registers
                // is safe in IRQ handler context.
                
                    // Check IIR to confirm interrupt source
                    let iir = read_reg(base, UART_IIR);
                    // Bit 0 = 0 means interrupt pending
                    if iir & 0x01 != 0 {
                        return crate::interrupt::IrqReturn::None;
                    }

                    // Drain hardware FIFO — read while Data Ready
                    while read_reg(base, UART_LSR) & LSR_DR != 0 {
                        let c = read_reg(base, UART_RBR);
                        UART_RX_BUF.put(c);
                        chars_received += 1;

                        // ^C interrupt path (review批次8): record ISIG characters
                        // the moment they arrive instead of waiting for a reader to
                        // consume them — a busy foreground task (not blocked in
                        // read) must still be interruptible. The byte STAYS in the
                        // ring buffer; the signal itself is delivered in TASK
                        // context (check_and_deliver_signals / process_input):
                        // send_signal_to_pgid walks the pid hash under bucket
                        // spinlocks, and the interrupted task may itself hold one —
                        // sending from the IRQ here could self-deadlock the CPU.
                        tty_isig_record(c);

                        // DUMP!/CAD magic matchers (shared with the x86_64 RX
                        // path — see uart_rx_debug_magic).
                        uart_rx_debug_magic(c);
                    }
                

        if chars_received > 0 {
            UART_READ_WAITQ.wake_up_one();
            wake_console_tty_readers();
        }
    }

    crate::interrupt::IrqReturn::Handled
}

/// RX IRQ half of the console tty wake: the reference's RX path ends in
/// `tty_flip_buffer_push()` → flush_to_ldisc → n_tty_receive_buf, which
/// wakes the tty's readers. Here the bytes land in UART_RX_BUF and the
/// hand-over to the line discipline runs in the READER's context
/// (`uart_rx_bridge_to_tty`: ISIG delivery may not run in the IRQ), so
/// the IRQ wakes the console tty's readers itself — /dev/console,
/// /dev/tty and /dev/ttyS0 readers wait on this queue. Without it a
/// task blocked in read() on the serial tty was never woken by input:
/// the bridge ran only at the next read()/poll() entry, so the first
/// blocking read starved forever (serial getty / serial shell, x86
/// Ubuntu 2026-12-03).
fn wake_console_tty_readers() {
    crate::fs::tty::console().read_waitq.wake_up_all();
}

/// Pending ISIG signal recorded by the RX IRQ (producer) and delivered in
/// task context by tty_isig_deliver_pending() (consumer). 0 = none.
static PENDING_ISIG_SIGNO: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);

/// Last ISIG signal delivered and when (jiffies) — the de-duplication
/// window that keeps process_input() from double-sending a signal for the
/// same byte the IRQ-recorded path already delivered.
static LAST_ISIG_SIGNO: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(0);
static LAST_ISIG_JIFFY: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// IRQ-context half of the ^C path: record an ISIG character (INTR ^C /
/// QUIT ^\ / SUSP ^Z) for task-context delivery. Never sends directly.
fn tty_isig_record(c: u8) {
    let lflag = crate::fs::tty::console().lflag();
    const L_ISIG: u32 = 0x0001;
    if lflag & L_ISIG == 0 {
        return;
    }
    let signo = match c {
        0x03 => crate::signal::Signal::SIGINT as i32,
        0x1a => crate::signal::Signal::SIGTSTP as i32,
        0x1c => crate::signal::Signal::SIGQUIT as i32,
        _ => return,
    };
    // Last writer wins (rapid double ^C is redundant).
    PENDING_ISIG_SIGNO.store(signo, core::sync::atomic::Ordering::Release);
}

/// Deliver any ISIG the RX IRQ recorded. Called in TASK context from
/// check_and_deliver_signals (every return to user) — this is what makes
/// ^C interrupt a busy foreground task that is not blocked in read().
/// (perf-syscall lane) Load-first: this runs on EVERY syscall return, and
/// the unconditional swap was a read-modify-write on shared memory per
/// return — under MTTCG that takes the exclusive/atomic slow path. The
/// latch is written only by the RX IRQ (rare), so the load hits zero
/// almost always; the swap only runs in that rare case.
pub fn tty_isig_deliver_pending() {
    if PENDING_ISIG_SIGNO.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let signo = PENDING_ISIG_SIGNO.swap(0, core::sync::atomic::Ordering::AcqRel);
    if signo != 0 {
        tty_isig_deliver(signo);
    }
}

/// Send an ISIG signal to the tty foreground process group (task context
/// only — walks the pid hash). De-duplicated across delivery paths.
fn tty_isig_deliver(signo: i32) {
    // De-dup window: the same byte can traverse both the recorded-pending
    // path and process_input()'s consume-time send.
    let now = crate::drivers::timer::get_jiffies();
    let last_s = LAST_ISIG_SIGNO.load(core::sync::atomic::Ordering::Acquire);
    let last_j = LAST_ISIG_JIFFY.load(core::sync::atomic::Ordering::Acquire);
    if last_s == signo && now.saturating_sub(last_j) < 4 {
        return;
    }
    LAST_ISIG_SIGNO.store(signo, core::sync::atomic::Ordering::Release);
    LAST_ISIG_JIFFY.store(now, core::sync::atomic::Ordering::Release);

    // Target the tty foreground process group; fall back to the caller's.
    let mut pgid = crate::fs::tty::console().fg_pgrp.load(core::sync::atomic::Ordering::Acquire);
    if pgid == 0 {
        pgid = crate::process::current_pgid();
    }
    if pgid != 0 {
        crate::signal::send_signal_to_pgid(pgid, signo);
    }
}

// ============================================================================
// Public API — output
// ============================================================================

/// Write single character (SMP safe, IRQ safe)
pub fn putchar(c: u8) {
    // Use lock_irqsave: putchar may be called from interrupt context
    // (panic from IRQ, oops, etc.). A plain lock() would self-deadlock
    // if an interrupt fires while UART lock is held on the same CPU.
    let uart = UART.lock_irqsave();
    uart.putc(c);
}

/// Write string (SMP safe, IRQ safe, acquire lock only once)
pub fn puts(s: &str) {
    puts_bytes(s.as_bytes());
}

/// Write bytes (SMP safe, IRQ safe) — ONE lock acquisition plus ONE
/// batched TX pass for the whole slice (perf-console lane: the per-byte
/// `putchar` loop in this family — uart_write chunks, the boot-table
/// printer, the tty console sink — paid the full lock_irqsave/cli/sti
/// pair AND the per-byte 16550 register traffic (x86_64: one LSR `inb`
/// + one THR `outb` = 2 exits per byte under KVM, one TCG helper pair
/// per byte otherwise). `puts_batch` does one bounded THRE wait per
/// FIFO-sized burst instead, cutting register traffic ~16x on the
/// 26k-print-per-boot OH console volume).
pub fn puts_bytes(bytes: &[u8]) {
    let uart = UART.lock_irqsave();
    uart.puts_batch(bytes);
}

/// Acquire UART lock (for batch output, IRQ safe)
pub fn lock() -> SpinlockIrqGuard<'static, Uart> {
    UART.lock_irqsave()
}

/// Interrupt-safe character output (no lock)
/// RAW DIAGNOSTIC OUTPUT GATE (user rule 2026-11-12): all hunt/trace
/// instruments that write directly through putchar_no_lock / puts_no_lock
/// bypass printk's loglevel filter. In release builds these are compiled
/// to no-ops — diagnostic output exists only in debug builds. The
/// panic/crash path writes through its own Uart::new().putc() calls,
/// NOT through these functions, so it is unaffected.
#[cfg(debug_assertions)]
pub fn putchar_no_lock(c: u8) {
    let uart = Uart::new();
    uart.putc(c);
}

#[cfg(not(debug_assertions))]
pub fn putchar_no_lock(_c: u8) {}

/// Raw single-character UART write that is NOT compiled out in release.
///
/// Reserved for explicitly dfx-gated diagnostics (taskdump and friends)
/// that must be readable on production-config boots — the same legs the
/// putchar_no_lock no-op gate blinded. Not for general console output.
pub fn uart_putc_raw(c: u8) {
    let uart = Uart::new();
    uart.putc(c);
}

/// Interrupt-safe string output (no lock) — batched TX (leg-54 item C).
#[cfg(debug_assertions)]
pub fn puts_no_lock(s: &str) {
    let uart = Uart::new();
    uart.puts_batch(s.as_bytes());
}

#[cfg(not(debug_assertions))]
pub fn puts_no_lock(_s: &str) {}

/// Interrupt-safe byte output (no lock) — batched TX, `puts_no_lock`
/// for byte slices (crash-context writers stage expanded bytes).
#[cfg(debug_assertions)]
pub fn puts_bytes_no_lock(bytes: &[u8]) {
    let uart = Uart::new();
    uart.puts_batch(bytes);
}

#[cfg(not(debug_assertions))]
pub fn puts_bytes_no_lock(_bytes: &[u8]) {}

// ============================================================================
// Public API — input
// ============================================================================

/// Check if UART has data ready to read (non-destructive).
/// Used by poll() to check for readable data.
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
pub fn uart_data_ready() -> bool {
    uart_has_data()
}

/// aarch64 PL011: FR (offset 0x18) bit 4 = RX FIFO empty
#[cfg(feature = "aarch64")]
pub fn uart_data_ready() -> bool {
    // INV-CONSOLE-UART-1 (the audited FR edge): uart_virt_addr() is the
    // fixmap VA (or the early identity address pre-init — see putc);
    // reading FR is a pure MMIO flag read.
    crate::boot_edges::pl011_fr_read(uart_virt_addr() + 0x18) & (1 << 4) == 0
}

/// Read single character (non-blocking).
///
/// Returns Some(c) if data is available (from ring buffer or hardware),
/// otherwise None. Handles ISIG and echo processing.
/// Task-context bridge: move pending UART RX bytes into the tty console's
/// input queue (line discipline). The RX IRQ fills only the char_dev ring
/// (UART_RX_BUF) that exec-provided stdin (UART_OPS) drains; /dev/console
/// and /dev/ttyS0 (CONDEV_OPS) read the tty queue — without this bridge
/// those readers starved while bytes sat in the ring.
pub fn uart_rx_bridge_to_tty() {
    // Bounded so a flood cannot hold the CPU forever in task context.
    for _ in 0..256 {
        if UART_RX_BUF.depth_hint() == 0 {
            break;
        }
        match UART_RX_BUF.get() {
            Some(c) => crate::fs::tty::console().receive_byte(c),
            None => break,
        }
    }
}

pub fn getchar() -> Option<u8> {
    #[cfg(feature = "riscv64")]
    {
        // Try ring buffer first (interrupt-driven path)
        if UART_RX_BUF.depth_hint() > 0 {
            // R32-2: the emptiness check above is only a hint — another
            // consumer (fork'd child sharing stdin, the reason get() is a
            // CAS loop) can drain the byte between the check and the CAS.
            // get() then legitimately returns None; unwrap()'ing it was a
            // kernel panic on userspace input racing. Fall through to the
            // hardware poll instead.
            if let Some(c) = UART_RX_BUF.get() {
                return process_input(c);
            }
        }

        // Hardware polling fallback — ONLY before the RX IRQ is armed.
        // After init_irq(), the IRQ handler owns RBR: a concurrent
        // task-context RBR read steals bytes the handler is about to move
        // to the ring (out-of-order delivery, e.g. "echo" → "ceho") or
        // re-reads a stale RBR while the real byte waits in the ring.
        // Armed ⇒ empty ring ⇒ sleep on the wait queue; the handler will
        // fill the ring and wake us.
        if !UART_IRQ_ARMED.load(Ordering::Acquire) {
            let uart_base = get_uart_base();
            // SAFETY: uart_base is a valid UART MMIO base address; polling
            // LSR/RBR is safe while no interrupt handler competes for RBR.
            
                let lsr = read_reg(uart_base, UART_LSR);
                if lsr & LSR_DR != 0 {
                    let c = read_reg(uart_base, UART_RBR);
                    return process_input(c);
                }
            
        }
    }

    #[cfg(feature = "x86_64")]
    {
        // Ring first (IRQ-driven path), mirroring the riscv64 ordering.
        if UART_RX_BUF.depth_hint() > 0 {
            if let Some(c) = UART_RX_BUF.get() {
                return process_input(c);
            }
        }

        // Hardware polling fallback — ONLY before the RX IRQ is armed
        // (same ownership rule as riscv64: once armed, RBR belongs to the
        // IRQ handler; a task-context read would steal or duplicate bytes).
        if !UART_IRQ_ARMED.load(Ordering::Acquire) {
            if read_reg(COM1_BASE, UART_LSR) & LSR_DR != 0 {
                // SAFETY: COM1 RBR read consumes the byte; no IRQ handler
                // competes for RBR while the flag is clear.
                let c =  read_reg(COM1_BASE, UART_RBR) ;
                return process_input(c);
            }
        }
    }

    #[cfg(feature = "aarch64")]
    {
        // Ring buffer first (interrupt-driven path)
        if UART_RX_BUF.depth_hint() > 0 {
            if let Some(c) = UART_RX_BUF.get() {
                return process_input(c);
            }
        }

        // Hardware polling fallback — ONLY before the RX IRQ is armed
        // (same ownership rule as the twins: once armed, DR belongs to
        // the IRQ handler).
        if !UART_IRQ_ARMED.load(Ordering::Acquire) && pl011_rx_pending() {
            // DR read consumes the byte; no handler competes for it
            // while the armed flag is clear (INV-MMIO-1 shape).
            let c = crate::safety::mmio::MmioRegion::new(uart_virt_addr(), 4).read_u32(0) as u8;
            return process_input(c);
        }
    }

    None
}

/// Wait queue accessor — for char_dev.rs blocking read
pub fn read_waitq() -> &'static crate::process::wait::WaitQueueHead {
    &UART_READ_WAITQ
}

/// Check if input data is available without consuming it.
/// Used as the wait condition for blocking reads.
#[cfg(feature = "riscv64")]
pub fn uart_has_data() -> bool {
    // Check ring buffer
    if UART_RX_BUF.depth_hint() > 0 {
        return true;
    }
    // Check hardware — only while the RX IRQ is not armed. Once armed, a
    // DR=1 byte is about to be moved to the ring by the IRQ handler;
    // reporting it here would busy-spin readers that can no longer take
    // it from RBR themselves (see getchar()).
    if UART_IRQ_ARMED.load(Ordering::Acquire) {
        return false;
    }
    let uart_base = get_uart_base();
    // SAFETY: uart_base is a valid UART MMIO base address; reading LSR is safe.
    
        let lsr = read_reg(uart_base, UART_LSR);
        lsr & LSR_DR != 0
    
}

#[cfg(feature = "x86_64")]
pub fn uart_has_data() -> bool {
    // Ring first; LSR only while the RX IRQ is not armed (same ownership
    // rule as riscv64 — an armed DR=1 byte is about to move to the ring).
    if UART_RX_BUF.depth_hint() > 0 {
        return true;
    }
    if UART_IRQ_ARMED.load(Ordering::Acquire) {
        return false;
    }
    read_reg(COM1_BASE, UART_LSR) & LSR_DR != 0
}

#[cfg(not(any(feature = "riscv64", feature = "x86_64", feature = "aarch64")))]
pub fn uart_has_data() -> bool {
    false
}

/// aarch64 PL011 helper: RX FIFO empty (FR bit 4)
#[cfg(feature = "aarch64")]
fn pl011_rx_pending() -> bool {
    // FR is a pure flag register at the live PL011 base (the fixmap VA
    // once installed, the identity address before — INV-MMIO-1 shape).
    crate::safety::mmio::MmioRegion::new(uart_virt_addr() + 0x18, 4).read_u32(0) & (1 << 4) == 0
}

/// aarch64 PL011: interrupt-driven RX on GICv3 SPI 1 (INTID 33; the DTB
/// uart@09000000 node declares interrupts <0 1 4> — SPI 1, level-high).
/// Same ownership contract as the twins: once armed, the IRQ handler is
/// the only context that consumes hardware RX; task-context readers go
/// through the ring.
#[cfg(feature = "aarch64")]
pub fn init_irq() {
    fn pl011_irq_handler(_irq: u32, _dev_id: usize) -> crate::interrupt::IrqReturn {
        let mut received = 0usize;
        // DR reads consume RX bytes the handler owns; ICR is the clear
        // register (RX | receive-timeout) — all through the MMIO region
        // edge (INV-MMIO-1/2/3).
        {
            let dr = crate::safety::mmio::MmioRegion::new(uart_virt_addr(), 4);
            while pl011_rx_pending() {
                let c = dr.read_u32(0) as u8;
                UART_RX_BUF.put(c);
                tty_isig_record(c);
                uart_rx_debug_magic(c);
                received += 1;
            }
            crate::safety::mmio::MmioRegion::new(uart_virt_addr() + 0x44, 4)
                .write_u32(0, (1 << 4) | (1 << 6));
        }
        if received > 0 {
            static FIRST_RX: core::sync::atomic::AtomicBool =
                core::sync::atomic::AtomicBool::new(false);
            if !FIRST_RX.swap(true, core::sync::atomic::Ordering::Relaxed) {
                use core::fmt::Write;
                let mut w = crate::debug::backtrace::ConsoleWriter::new();
                let _ = write!(w, "PL011: first RX irq, {} bytes\n", received);
            }
            UART_READ_WAITQ.wake_up_one();
            wake_console_tty_readers();
        }
        crate::interrupt::IrqReturn::Handled
    }

    // Drain bytes that reached the FIFO before the IRQ was armed (same
    // cold-boot first-command family as the twins' pre-arm drain: without
    // it, early input is capped by the 16-byte FIFO).
    // Single-CPU boot context with the GIC line still masked; the DR
    // drain and the IMSC arm go through the MMIO region edge.
    {
        let dr = crate::safety::mmio::MmioRegion::new(uart_virt_addr(), 4);
        while pl011_rx_pending() {
            let c = dr.read_u32(0) as u8;
            UART_RX_BUF.put(c);
        }
        // Arm RX (IMSC bit 4) AND the receive-timeout interrupt (bit 6):
        // the default FIFO threshold is 2 bytes, so a single typed char
        // raises only the 32-cycle RT interrupt — without RTIM the lone
        // keystroke never interrupts at all.
        crate::safety::mmio::MmioRegion::new(uart_virt_addr() + 0x38, 4)
            .write_u32(0, (1 << 4) | (1 << 6));
    }
    if crate::interrupt::request_irq(
        33, // SPI 1 → INTID 33
        pl011_irq_handler,
        0, // Not shared
        "PL011",
        0,
    )
    .is_ok()
    {
        UART_IRQ_ARMED.store(true, Ordering::Release);
    }
    // aarch64 bring-up diagnostic (raw console write — printk routing to
    // PL011 is not verified on this port yet): the whole console input
    // chain hangs on this arm result.
    {
        use core::fmt::Write;
        let mut w = crate::debug::backtrace::ConsoleWriter::new();
        let _ = write!(w, "PL011: RX irq {}\n",
            if UART_IRQ_ARMED.load(Ordering::Acquire) { "registered" } else { "FAILED" });
    }
}

/// aarch64 PL011: ring first; FR only while the RX IRQ is not armed
/// (same ownership rule as the twins).
#[cfg(feature = "aarch64")]
pub fn uart_has_data() -> bool {
    if UART_RX_BUF.depth_hint() > 0 {
        return true;
    }
    if UART_IRQ_ARMED.load(Ordering::Acquire) {
        return false;
    }
    pl011_rx_pending()
}

/// Process input character: handle ISIG, echo, and newline translation.
fn process_input(c: u8) -> Option<u8> {
    let echo_enabled = crate::fs::tty::console().echo_enabled();

    // ISIG processing (signal generation characters)
    let lflag = crate::fs::tty::console().lflag();
    const L_ISIG: u32 = 0x0001;
    if lflag & L_ISIG != 0 {
        let signo = match c {
            0x03 => crate::signal::Signal::SIGINT as i32,  // ^C
            0x1a => crate::signal::Signal::SIGTSTP as i32, // ^Z
            0x1c => crate::signal::Signal::SIGQUIT as i32, // ^\
            _ => 0,
        };
        if signo != 0 {
            if echo_enabled {
                match signo {
                    s if s == crate::signal::Signal::SIGINT as i32 => {
                        putchar(b'^'); putchar(b'C');
                    }
                    s if s == crate::signal::Signal::SIGTSTP as i32 => {
                        putchar(b'^'); putchar(b'Z');
                    }
                    _ => {
                        putchar(b'^'); putchar(b'\\');
                    }
                }
                putchar(b'\r');
                putchar(b'\n');
            }
            // Route through the de-duplicating deliverer: the RX IRQ may
            // already have delivered this byte via the recorded-pending
            // path (check_and_deliver_signals).
            tty_isig_deliver(signo);
            return Some(c);
        }
    }

    // Echo character only if ECHO flag is set
    if echo_enabled {
        if c == b'\n' || c == b'\r' {
            putchar(b'\r');
            putchar(b'\n');
            return Some(b'\n');
        } else if c == 127 || c == 8 {
            putchar(8);
            putchar(b' ');
            putchar(8);
            return Some(c);
        } else {
            putchar(c);
        }
    } else {
        if c == b'\r' {
            return Some(b'\n');
        }
    }

    Some(c)
}

// ============================================================================
// fmt::Write
// ============================================================================

impl fmt::Write for Uart {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        // Batched (perf-console): coalesce runs between newlines into a
        // stack buffer and flush via puts_batch — one register-IO pass
        // per burst instead of per byte. fmt fragments arriving here are
        // small, but crash/DFX writers dump whole stack dumps through
        // this impl one fmt piece at a time.
        let mut buf = [0u8; 128];
        let mut n = 0usize;
        let flush = |buf: &[u8], n: usize| {
            if n > 0 {
                self.puts_batch(&buf[..n]);
            }
        };
        for b in s.bytes() {
            if b == b'\n' {
                flush(&buf, n);
                n = 0;
                self.puts_batch(b"\r\n");
            } else {
                if n == buf.len() {
                    flush(&buf, n);
                    n = 0;
                }
                buf[n] = b;
                n += 1;
            }
        }
        flush(&buf, n);
        Ok(())
    }
}
