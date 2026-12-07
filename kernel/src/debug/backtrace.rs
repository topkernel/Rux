//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Stack Trace and Register Dump
//!
//! Extracted from the inline panic handler in `main.rs`.
//! Provides reusable `dump_stack()`, `dump_regs()`, and `dump_csrs()` APIs
//! for use by WARN, BUG, softlockup, hung_task, and other DFX modules.
//!
//! All output goes directly to UART via the lockless batched writer
//! (bypasses printk ring buffer), making these safe to call from
//! crash/panic contexts.

#![forbid(unsafe_code)]
use core::fmt;
use core::fmt::Write;

// ============================================================================
// ConsoleWriter — lockless UART output for crash/panic contexts
// ============================================================================

/// Lockless console writer that bypasses printk and CONSOLE_LOGLEVEL.
///
/// Writes staged bytes through the lockless batched TX path. Safe to
/// use in panic/OOPS contexts where normal printk infrastructure may be
/// unavailable or recursive.
pub struct ConsoleWriter {
    /// Whether this writer holds the printk console emit lock (bounded
    /// best-effort acquire in `new()`): keeps diagnostic reports from
    /// interleaving mid-line with an in-flight printk record on another
    /// CPU (OH b140: "…len BUG: soft lockup" garble). On timeout —
    /// e.g. a wedged holder, or this CPU's own interrupted task holds
    /// the lock — output proceeds locklessly exactly as before.
    emit_locked: bool,
    /// Staged-byte buffer (perf-console): write_str fragments coalesce
    /// here and flush through ONE batched TX pass per 128 bytes instead
    /// of one register-IO pair per byte — a softlockup stack dump is
    /// thousands of bytes through this writer.
    buf: [u8; 128],
    len: usize,
}

impl ConsoleWriter {
    pub fn new() -> Self {
        ConsoleWriter {
            emit_locked: crate::printk::try_console_emit_lock(),
            buf: [0u8; 128],
            len: 0,
        }
    }

    /// Flush staged bytes through the lockless batched TX path
    /// (putchar_no_lock's batched sibling — safe in crash contexts).
    fn flush(&mut self) {
        if self.len > 0 {
            let uart = crate::console::Uart::new();
            uart.puts_batch(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Drop for ConsoleWriter {
    fn drop(&mut self) {
        self.flush();
        if self.emit_locked {
            crate::printk::console_emit_unlock();
        }
    }
}

impl fmt::Write for ConsoleWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                // Newline expansion (the OPOST discipline of the old
                // per-byte path) staged as the translated pair.
                if self.len + 2 > self.buf.len() {
                    self.flush();
                }
                self.buf[self.len] = b'\r';
                self.buf[self.len + 1] = b'\n';
                self.len += 2;
                // panic-chain lane: FLUSH EVERY LINE. The writer used to
                // flush only at 128-byte staging boundaries and at Drop —
                // and a panic report that wedges mid-write (IPI loop,
                // pstore, dump fault) lost every byte still staged (the
                // drop flush never ran): observed live on the riscv
                // drill boot — the report died mid-message and the CSR
                // dump, register dump and the whole named Call Trace
                // never reached the serial line. A diagnostic report
                // must be ON THE WIRE when its line is written.
                self.flush();
            } else {
                if self.len == self.buf.len() {
                    self.flush();
                }
                self.buf[self.len] = b;
                self.len += 1;
            }
        }
        Ok(())
    }
}

// ============================================================================
// Frame Pointer Stack Walk
// ============================================================================

/// Read the current frame pointer register (`s0` on riscv64, `rbp` on
/// x86_64). The raw register reads are the audited edge's INV-FOR-4
/// family (forensics_edges::fp_read_raw).
///
/// inline(always) is LOAD-BEARING on x86_64 (dbg-gaps GAP-4, 2026-11-28):
/// as a plain call, fp_read_raw's `mov rbp` returned the TWO-DEEP
/// HELPER's own frame base — an address BELOW the capture site's rsp,
/// which the very next call's frame overwrites (observed live: the
/// kmalloc capture read trace_kmalloc_at's own spill slots
/// {ptr, len=8, size} through the stale value, and every call_site
/// came out as junk like 0x400 / 0x1000 / __boot_page_tables_end).
/// Inlined, the asm executes in the CAPTURE SITE's frame: rbp = the
/// site's own frame base (force-frame-pointers prologue), a value that
/// stays valid across every later call. The riscv64/aarch64 reads are
/// unchanged in meaning (s0/x29 are callee-saved: the register holds
/// the caller's frame pointer either way).
#[inline(always)]
pub fn current_frame_pointer() -> u64 {
    crate::debug::forensics_edges::fp_read_raw()
}

/// Return address of the calling function (for "current" trace
/// entries). Raw reads are the audited edge's INV-FOR-4 family
/// (forensics_edges::caller_ra_read_raw). inline(always) for the same
/// frame-context reason as [`current_frame_pointer`]: the x86_64
/// `[rbp+8]` read must execute in the capture site's own frame.
#[inline(always)]
pub(crate) fn caller_return_address() -> u64 {
    crate::debug::forensics_edges::caller_ra_read_raw()
}

/// Unwind one frame: given a frame pointer, return (return_addr, next_fp).
///
/// The per-arch saved-pair layouts live in the audited edge
/// (forensics_edges::unwind_frame_raw): riscv64 keeps the pair BELOW
/// the frame top ([fp-8] = ra, [fp-0x10] = saved s0); x86_64 and
/// aarch64 keep it AT/above it ([fp] = caller's fp, [fp+8] = ra).
#[inline]
fn unwind_frame(fp: u64) -> Option<(u64, u64)> {
    crate::debug::forensics_edges::unwind_frame_raw(fp)
}

// ============================================================================
// The validated frame-pointer walk (ONE implementation, every splat path)
// ============================================================================

/// Kernel-text membership: `pc` inside [_stext, _etext). All three arch
/// linker scripts define the pair (x86_64/riscv64/aarch64). The frame
/// walk uses ksyms resolution as the trust criterion and this range as
/// the rejection screen — a .rodata/data/heap word read from a bad slot
/// can be a canonical kernel address but is never inside [_stext,
/// _etext).
pub fn in_kernel_text(pc: u64) -> bool {
    extern "C" {
        static _stext: u8;
        static _etext: u8;
    }
    // Linker-script absolute symbols: addr_of! only (never dereference
    // — their "storage" is the .text section itself).
    let lo = core::ptr::addr_of!(_stext) as u64;
    let hi = core::ptr::addr_of!(_etext) as u64;
    lo != 0 && hi > lo && pc >= lo && pc < hi
}

/// One recorded frame of a validated walk.
pub struct ChainFrame {
    /// Return address saved in this frame (a pc inside the caller).
    pub ra: u64,
    /// The frame pointer this frame was read from.
    pub fp: u64,
    /// True when `ra` sits in kernel text AND resolves in the ksyms
    /// table (the reliable-frame bar). False = the walk stops here and
    /// the frame prints as "?".
    pub resolved: bool,
}

/// Is `fp` a frame pointer this CPU's walk may dereference?
///
/// The gates, in order (a frame failing ANY of them ends the chain):
/// non-zero, 8-byte aligned, readable kernel memory
/// (memwatch::kernel_va_readable — the bounded image + linear-map
/// predicate the DFX walkers share, NOT the old arch-window
/// hand-constants), and strictly above the previous frame (stacks grow
/// down; a chain that descends or repeats is a loop or junk).
fn plausible_frame_fp(fp: u64, prev: Option<u64>) -> bool {
    if fp == 0 || fp & 7 != 0 {
        return false;
    }
    if !crate::debug::memwatch::kernel_va_readable(fp as usize) {
        return false;
    }
    match prev {
        Some(p) => fp > p,
        None => true,
    }
}

/// THE validated frame-pointer walk — one implementation for every
/// stack-printing path (panic, oops, KERNPANIC, WARN/BUG, softlockup,
/// hung-task, REMOTE-BT). Reference bar (user directive 2026-12-01):
/// each candidate frame is validated — frame pointer readable and
/// ascending, return address a kernel-text address that resolves in
/// the ksyms symbol table; the first unreliable frame is RECORDED with
/// resolved=false (prints as "?") and the walk STOPS — frames beyond
/// an unreliable link are not evidence.
///
/// `start_fp` is the frame to record FIRST (its saved return address
/// lands in out[0]). Pass `current_frame_pointer()` for the current
/// stack (read it in the caller's frame — the helper is #[inline(always)]
/// for that reason), or a captured pt_regs fp for an interrupted
/// context. Returns the number of frames recorded (0..=N).
///
/// Allocation-free and lock-free: safe on the panic path (the raw
/// sink is the caller's).
pub fn walk_frames_validated<const N: usize>(start_fp: u64, out: &mut [ChainFrame; N]) -> usize {
    for slot in out.iter_mut() {
        slot.ra = 0;
        slot.fp = 0;
        slot.resolved = false;
    }
    let mut fp = start_fp;
    let mut prev: Option<u64> = None;
    let mut n = 0usize;
    while n < N {
        if !plausible_frame_fp(fp, prev) {
            break;
        }
        let Some((ra, next)) = unwind_frame(fp) else {
            break;
        };
        // lookup_ra (not lookup): a frame's ra is a RETURN ADDRESS — at
        // a symbol boundary it belongs to the predecessor (tail-region
        // call), not to the neighbor that owns the next address.
        let resolved = in_kernel_text(ra) && crate::debug::ksyms::lookup_ra(ra).is_some();
        out[n] = ChainFrame {
            ra,
            fp,
            resolved,
        };
        n += 1;
        if !resolved {
            // mark-and-stop: a frame whose return address is not a
            // resolvable kernel-text pc ends the reliable chain here.
            break;
        }
        prev = Some(fp);
        fp = next;
    }
    n
}

/// Walk the CURRENT stack with the validated engine and call the
/// callback for each frame (callback shape preserved for the existing
/// consumers; the last callback call may be the marked-unreliable
/// frame the walk stopped at).
///
/// # Safety
/// Reads from memory via the frame-pointer chain. Every frame word is
/// validated before the read (aligned, readable kernel memory,
/// strictly ascending) — a corrupted chain terminates the walk instead
/// of faulting.
pub fn walk_stack_trace(cb: &mut dyn FnMut(u64, u64)) {
    let fp: u64 = current_frame_pointer();
    let mut frames = [const {
        ChainFrame {
            ra: 0,
            fp: 0,
            resolved: false,
        }
    }; 32];
    let n = walk_frames_validated(fp, &mut frames);
    for f in frames.iter().take(n) {
        cb(f.ra, f.fp);
    }
}

/// Symbolize one RETURN ADDRESS into a raw byte sink, ALLOCATION-FREE
/// (the KERNPANIC printers must not format! through a possibly-dead
/// heap): `name+0xoff/0xsize` when the ksyms table resolves the ra
/// (lookup_ra — boundary-aware), `?` when it does not.
pub fn write_sym_raw(put: &mut dyn FnMut(u8), pc: u64) {
    match crate::debug::ksyms::lookup_ra(pc) {
        Some((name, addr, size)) => {
            for &b in name.as_bytes() {
                put(b);
            }
            const PLUS: &[u8] = b"+0x";
            for &b in PLUS {
                put(b);
            }
            put_hex_raw(put, pc.wrapping_sub(addr));
            if size > 0 {
                const SLASH: &[u8] = b"/0x";
                for &b in SLASH {
                    put(b);
                }
                put_hex_raw(put, size);
            }
        }
        None => put(b'?'),
    }
}

fn put_hex_raw(put: &mut dyn FnMut(u8), v: u64) {
    // v == 0 prints "0"; otherwise strip leading zero nibbles. The
    // shift below is bounded at 60 — the first draft's `v >> 64`
    // tripped the debug build's shift-overflow panic INSIDE the
    // reject-chain drill (observed live: the printer itself panicked
    // before printing a single frame — a chain printer must never be
    // able to panic).
    if v == 0 {
        put(b'0');
        return;
    }
    let mut sh: i32 = 60;
    while sh > 0 && (v >> sh) & 0xF == 0 {
        sh -= 4;
    }
    while sh >= 0 {
        let nib = (v >> sh) & 0xF;
        put(if nib < 10 {
            b'0' + nib as u8
        } else {
            b'a' + (nib - 10) as u8
        });
        sh -= 4;
    }
}

/// Linux-style rendering of a RETURN ADDRESS (`func+0x1a/0x40` /
/// `?`) through the boundary-aware [`ksyms::lookup_ra`].
fn format_ra(pc: u64) -> alloc::string::String {
    match crate::debug::ksyms::lookup_ra(pc) {
        Some((name, addr, size)) => {
            let off = pc - addr;
            if size > 0 {
                alloc::format!("{}+0x{:x}/0x{:x}", name, off, size)
            } else {
                alloc::format!("{}+0x{:x}", name, off)
            }
        }
        None => "?".into(),
    }
}

/// Print a validated chain through a raw byte sink — the trap/panic
/// printers' shape (uart_putc_raw / putfrag; no locks, no allocation,
/// no printk ring). Each line:
///
/// ```text
///   #00 [<ffffffff80123456>] rux::some::fn+0x12/0x40
///   #02 [<ffffffff89001234>] ?
/// ```
///
/// The "?" line is the frame the walk stopped at (unresolved return
/// address) — the reliable chain is everything above it.
pub fn print_chain_raw(start_fp: u64, max_frames: usize, put: &mut dyn FnMut(u8)) {
    let mut frames = [const {
        ChainFrame {
            ra: 0,
            fp: 0,
            resolved: false,
        }
    }; 32];
    let n = walk_frames_validated(start_fp, &mut frames);
    let count = n.min(max_frames).min(32);
    for (i, f) in frames.iter().take(count).enumerate() {
        const H0: &[u8] = b"  #";
        for &b in H0 {
            put(b);
        }
        put_hex_raw(put, i as u64);
        const H1: &[u8] = b" [<";
        for &b in H1 {
            put(b);
        }
        put_hex_raw(put, f.ra);
        const H2: &[u8] = b">] ";
        for &b in H2 {
            put(b);
        }
        write_sym_raw(put, f.ra);
        put(b'\n');
    }
    if count == 0 {
        const NONE: &[u8] = b"  (no reliable frames - fp chain invalid or empty)\n";
        for &b in NONE {
            put(b);
        }
    }
}

/// Print the validated chain of the CURRENT stack to the console
/// (bypasses printk ring buffer).
///
/// Output format (Linux's classic frame format: address, function name
/// with offset/size; "?" on the first unreliable frame, where the walk
/// stops):
/// ```text
/// Call Trace:
///   [<ffffffff80001234>] rux::panic::handler+0x1a/0x40 (current)
///   [<ffffffff80005678>] rux::victim::fn+0x0/0x30
///   [<ffffffff80009abc>] ?
/// ```
pub fn dump_stack() {
    let mut w = ConsoleWriter::new();

    // The first frame is read from THIS function's own frame pointer
    // (current_frame_pointer is inline(always) — the read executes in
    // dump_stack's frame), so out[0] is dump_stack's immediate caller:
    // the report glue (panic/oops/warn handler) that "current" names.
    let fp: u64 = current_frame_pointer();
    let mut frames = [const {
        ChainFrame {
            ra: 0,
            fp: 0,
            resolved: false,
        }
    }; 32];
    let n = walk_frames_validated(fp, &mut frames);

    let _ = w.write_str("Call Trace:\n");
    for (i, f) in frames.iter().take(n).enumerate() {
        if i == 0 {
            let _ = write!(
                w,
                "  [<{:016x}>] {} (current)\n",
                f.ra,
                format_ra(f.ra)
            );
        } else {
            let _ = write!(
                w,
                "  [<{:016x}>] {}\n",
                f.ra,
                format_ra(f.ra)
            );
        }
    }
    if n == 0 {
        let _ = w.write_str("  (no reliable frames)\n");
    }

    let _ = w.write_str("\n");
}

/// Same validated walk as dump_stack(), but through the printk ring
/// (KERN_ERR) instead of the raw UART.
///
/// The raw-uart dump_stack() stays for true-panic contexts (trap/panic
/// printer, oops path) where the printk ring may be wedged or the report
/// must reach the serial line even if the ring write faults. Non-panic
/// reporters (hung-task watchdog) must use THIS variant: raw-uart output
/// never entered the printk ring, so `dmesg` missed the report entirely
/// and it was lost after reboot (2026-11-28 drill b3).
pub fn dump_stack_ring() {
    let fp: u64 = current_frame_pointer();
    let mut frames = [const {
        ChainFrame {
            ra: 0,
            fp: 0,
            resolved: false,
        }
    }; 32];
    let n = walk_frames_validated(fp, &mut frames);
    crate::pr_err!("Call Trace:");
    for (i, f) in frames.iter().take(n).enumerate() {
        if i == 0 {
            crate::pr_err!(
                "  [<{:016x}>] {} (current)",
                f.ra,
                format_ra(f.ra)
            );
        } else {
            crate::pr_err!(
                "  [<{:016x}>] {}",
                f.ra,
                format_ra(f.ra)
            );
        }
    }
    if n == 0 {
        crate::pr_err!("  (no reliable frames)");
    }
}

// ============================================================================
// Register and CSR Dump
// ============================================================================

/// Register names in order matching `save_regs()` layout
#[cfg(feature = "riscv64")]
const REG_NAMES: [&str; 31] = [
    "ra", "sp", "gp", "tp", "t0", "t1", "t2", "s0",
    "s1", "a0", "a1", "a2", "a3", "a4", "a5", "a6",
    "a7", "s2", "s3", "s4", "s5", "s6", "s7", "s8",
    "s9", "s10", "s11", "t3", "t4", "t5", "t6",
];

/// x86_64: only the callee-saved GPRs are captured (slots 0..6); the
/// remaining slots stay zero.
#[cfg(feature = "x86_64")]
const REG_NAMES: [&str; 31] = [
    "rbx", "rbp", "r12", "r13", "r14", "r15", "", "",
    "", "", "", "", "", "", "", "",
    "", "", "", "", "", "", "", "",
    "", "", "", "", "", "", "",
];

/// aarch64: save_regs captures x0..x30 in slot order
#[cfg(feature = "aarch64")]
const REG_NAMES: [&str; 31] = [
    "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7",
    "x8", "x9", "x10", "x11", "x12", "x13", "x14", "x15",
    "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23",
    "x24", "x25", "x26", "x27", "x28", "x29", "x30",
];

/// aarch64: capture x0..x30 into the dump array (x0 at slot 0).
/// The register spill is the audited edge's INV-FOR-4 family.
#[cfg(feature = "aarch64")]
pub fn save_regs() -> [u64; 31] {
    let mut regs: [u64; 31] = [0; 31];
    crate::debug::forensics_edges::save_regs_raw(&mut regs);
    regs
}

/// Save all integer registers to a stack buffer via inline assembly.
///
/// Returns an array of 31 u64 values representing x1..x31.
/// The register spill is the audited edge's INV-FOR-4 family.
#[cfg(feature = "riscv64")]
pub fn save_regs() -> [u64; 31] {
    let mut regs: [u64; 31] = [0; 31];
    crate::debug::forensics_edges::save_regs_raw(&mut regs);
    regs
}

/// x86_64 register capture: spill the callee-saved GPRs (rbx is reserved
/// in LLVM, so push/spill/pop is the reliable way to read it).
/// The register spill is the audited edge's INV-FOR-4 family.
#[cfg(feature = "x86_64")]
pub fn save_regs() -> [u64; 31] {
    let mut regs: [u64; 31] = [0; 31];
    crate::debug::forensics_edges::save_regs_raw(&mut regs);
    regs
}

/// Print register dump captured via inline assembly.
///
/// Captures all integer registers (x1..x31) and prints them 4 per line.
pub fn dump_regs_inline() {
    let regs = save_regs();
    dump_regs(&regs);
}

/// Print register dump from a saved array using the global REG_NAMES.
pub fn dump_regs(regs: &[u64; 31]) {
    let mut w = ConsoleWriter::new();

    let _ = w.write_str("Registers:\n");
    for (i, chunk) in regs.chunks(4).enumerate() {
        let _ = w.write_str("  ");
        for (j, val) in chunk.iter().enumerate() {
            let name_idx = i * 4 + j;
            let _ = write!(w, "{:4}: {:016x}  ", REG_NAMES[name_idx], val);
        }
        let _ = w.write_str("\n");
    }
    let _ = w.write_str("\n");
}

/// Read and print CSR state (sstatus, scause, stval, sepc).
/// The CSR reads are the audited edge's INV-FOR-4 family.
#[cfg(feature = "riscv64")]
pub fn dump_csrs() {
    let mut w = ConsoleWriter::new();

    let (sstatus, scause, stval, sepc) = crate::debug::forensics_edges::trap_regs_read_raw();

    let _ = write!(w, "Sstatus: {:016x}\n", sstatus);
    let _ = write!(w, "Scause : {:016x}\n", scause);
    let _ = write!(w, "Stval  : {:016x}\n", stval);
    let _ = write!(w, "Sepc   : {:016x}\n\n", sepc);
}

/// x86_64: print the fault/control registers instead of RISC-V CSRs.
#[cfg(feature = "x86_64")]
pub fn dump_csrs() {
    let mut w = ConsoleWriter::new();
    let _ = write!(w, "CR2    : {:016x}\n", crate::arch::cpu::read_cr2());
    let _ = write!(w, "CR3    : {:016x}\n\n", crate::arch::cpu::read_cr3());
}

/// aarch64: print the exception syndrome registers instead of RISC-V CSRs.
/// The system-register reads are the audited edge's INV-FOR-4 family.
#[cfg(feature = "aarch64")]
pub fn dump_csrs() {
    let mut w = ConsoleWriter::new();
    let (esr, elr, far, spsr) = crate::debug::forensics_edges::trap_regs_read_raw();
    let _ = write!(w, "ESR    : {:016x}\n", esr);
    let _ = write!(w, "ELR    : {:016x}\n", elr);
    let _ = write!(w, "FAR    : {:016x}\n", far);
    let _ = write!(w, "SPSR   : {:016x}\n\n", spsr);
}
