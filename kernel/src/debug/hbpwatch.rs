//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! hbpwatch — wide hardware data watchpoints (the reference's
//! kernel/events/hw_breakpoint.c `register_wide_hw_breakpoint` shape:
//! DR0..DR3 armed on every online CPU, the #DB trap reports the
//! writer's context). Boot-param armed: `hbpwatch=0xADDR[,0xADDR...]`
//! watches an 8-byte WRITE at each address (up to HBP_NUM = 4 — the
//! architectural debug-register count); each hit prints the watched
//! word's new value, the writing cpu/task, and the frame chain of
//! whatever wrote it. This is the standard data-watchpoint tool for
//! "who writes this word" — the 2026-12-01 wild-writer hunt (the HPET
//! BASE static zeroed/smashed by an unidentified writer) is the first
//! customer.
//!
//! Budget: 32 reports per boot. The hit path resumes execution — the
//! watch observes, it does not protect.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// HBP_NUM: the x86_64 architectural debug-address registers (DR0..DR3).
#[cfg(feature = "x86_64")]
const HBP_NUM: usize = 4;
#[cfg(feature = "x86_64")]
static WATCH_ADDR: [AtomicU64; HBP_NUM] = [const { AtomicU64::new(0) }; HBP_NUM];
#[cfg(feature = "x86_64")]
static ARMED: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "x86_64")]
static N_WATCH: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "x86_64")]
static HIT_N: AtomicUsize = AtomicUsize::new(0);

/// Parse `hbpwatch=0xADDR[,0xADDR...]` from the cmdline and mark armed.
/// Called once from the BSP init path before secondaries come up.
pub fn init_from_cmdline() {
    // The debug registers are x86_64-only; the three entry points exist
    // on every arch so the callers need no cfg.
    #[cfg(feature = "x86_64")]
    init_from_cmdline_x86();
}

#[cfg(feature = "x86_64")]
fn init_from_cmdline_x86() {
    let Some(v) = crate::cmdline::get_param("hbpwatch") else {
        return;
    };
    let mut n = 0usize;
    for tok in v.split(',') {
        if n == HBP_NUM {
            break;
        }
        if let Ok(addr) = usize::from_str_radix(tok.trim().trim_start_matches("0x"), 16) {
            if addr != 0 {
                WATCH_ADDR[n].store(addr as u64, Ordering::Release);
                n += 1;
            }
        }
    }
    if n == 0 {
        return;
    }
    N_WATCH.store(n, Ordering::Release);
    ARMED.store(true, Ordering::Release);
    for i in 0..n {
        crate::pr_warn!(
            "hbpwatch: write-watch slot{} armed at {:#x}",
            i,
            WATCH_ADDR[i].load(Ordering::Relaxed)
        );
    }
}

/// Fixed scene buffer (no allocation: legal from #DB context).
#[cfg(feature = "x86_64")]
struct SceneBuf {
    b: [u8; 2048],
    n: usize,
}

#[cfg(feature = "x86_64")]
impl SceneBuf {
    fn new() -> Self {
        Self {
            b: [0; 2048],
            n: 0,
        }
    }
    fn put(&mut self, c: u8) {
        if self.n < self.b.len() {
            self.b[self.n] = c;
            self.n += 1;
        }
    }
    fn lines(&self) -> impl Iterator<Item = &str> + '_ {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("").lines()
    }
}

/// 16 hex digits through `put` (the taskdump printers' shape).
#[cfg(feature = "x86_64")]
fn hex64(put: &mut dyn FnMut(u8), v: u64) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for i in (0..16).rev() {
        put(HEX[((v >> (i * 4)) & 0xF) as usize]);
    }
}

/// Arm DR0..DR(n-1) and DR7 on THIS cpu: per slot R/W = 01 (write),
/// LEN = 10 (8 bytes), local enable. Called on the BSP and on every AP
/// (init_secondary) — DR registers are per-CPU, so wide = arm
/// everywhere.
pub fn arm_this_cpu() {
    #[cfg(feature = "x86_64")]
    arm_this_cpu_x86();
}

#[cfg(feature = "x86_64")]
fn arm_this_cpu_x86() {
    if !ARMED.load(Ordering::Acquire) {
        return;
    }
    let n = N_WATCH.load(Ordering::Acquire);
    // Bit 10 of DR7 is a reserved 1 (the reference's DR7_FIXED_1).
    let mut dr7: u64 = 1 << 10;
    for i in 0..n {
        crate::sync::edges::hbp_set_drn(i as u32, WATCH_ADDR[i].load(Ordering::Acquire));
        dr7 |= 0x9u64 << (16 + 4 * i);
        dr7 |= 1u64 << (2 * i);
    }
    crate::sync::edges::hbp_write_dr7(dr7);
}

/// The #DB hook: called from the kernel-mode arm of handle_debug BEFORE
/// the single-step dispatch, with the interrupted rip/sp/bp. Returns true
/// when this #DB was one of our data watchpoints (the caller then just
/// returns — the write is observed, execution resumes at the
/// faulting+1 instruction via RF).
pub fn hit_db(regs_rip: u64, regs_rsp: u64, regs_rbp: u64) -> bool {
    #[cfg(not(feature = "x86_64"))]
    {
        let _ = (regs_rip, regs_rsp, regs_rbp);
        return false;
    }
    #[cfg(feature = "x86_64")]
    {
        hit_db_x86(regs_rip, regs_rsp, regs_rbp)
    }
}

#[cfg(feature = "x86_64")]
fn hit_db_x86(regs_rip: u64, regs_rsp: u64, regs_rbp: u64) -> bool {
    if !ARMED.load(Ordering::Acquire) {
        return false;
    }
    let n = N_WATCH.load(Ordering::Acquire);
    let dr6 = crate::sync::edges::hbp_read_dr6();
    let bmask = (1u64 << n) - 1;
    if dr6 & bmask == 0 {
        return false;
    }
    let slot = (dr6 & bmask).trailing_zeros() as usize;
    // The reference's DR6 reset (dbg.c DR6_RESET_VALUE / hw_breakpoint
    // handler's clear): every trap bit 0, the reserved 1s.
    crate::sync::edges::hbp_write_dr6(0xFFFF_0FF0);
    let k = HIT_N.fetch_add(1, Ordering::Relaxed);
    if k < 32 {
        // The writer's scene, formatted into a stack buffer and emitted
        // as pr_warn lines: the printk path prints whole lines from the
        // console worker, while the raw-uart sink interleaves per
        // character with the other lockless printers active at a hit
        // (the periodic task dump was concurrent on both captured hits).
        // Content: the interrupted rip (symbolized), the frame-pointer
        // chain from the INTERRUPTED rbp, then the raw words above the
        // interrupted sp — the return-address trail for a writer whose
        // frame chain does not walk.
        let addr = WATCH_ADDR[slot].load(Ordering::Relaxed);
        let val = crate::debug::forensics_edges::read_u64_raw(addr as usize);
        let cpu = crate::arch::cpu_id();
        let cur_ptr = crate::arch::smp::current_task_ptr();
        let cur = crate::sched::current();
        let pid = cur.as_ref().map(|t| t.pid()).unwrap_or(u32::MAX);
        let comm = cur
            .as_ref()
            .map(|t| t.comm_str())
            .unwrap_or(alloc::borrow::Cow::Borrowed("?"));
        crate::pr_warn!(
            "hbpwatch: write hit #{} slot{} addr={:#x} newval={:#x} cpu={} pid={} comm={} cur={:#x}",
            k + 1,
            slot,
            addr,
            val,
            cpu,
            pid,
            comm,
            cur_ptr
        );
        let mut buf = SceneBuf::new();
        for &b in b"hbpwatch: writer rip=" {
            buf.put(b);
        }
        crate::debug::backtrace::write_sym_raw(&mut |c| buf.put(c), regs_rip);
        for &b in b" rsp=" {
            buf.put(b);
        }
        hex64(&mut |c| buf.put(c), regs_rsp);
        for &b in b" rbp=" {
            buf.put(b);
        }
        hex64(&mut |c| buf.put(c), regs_rbp);
        buf.put(b'\n');
        crate::debug::backtrace::print_chain_raw(regs_rbp, 24, &mut |c| buf.put(c));
        let words_limit = (regs_rbp as usize).max(regs_rsp as usize) + 0x400;
        for i in 0..32usize {
            let a = regs_rsp as usize + i * 8;
            if a + 8 > words_limit {
                break;
            }
            for &b in b"hbpwatch: stk " {
                buf.put(b);
            }
            hex64(&mut |c| buf.put(c), a as u64);
            buf.put(b':');
            buf.put(b' ');
            hex64(
                &mut |c| buf.put(c),
                crate::debug::forensics_edges::read_u64_raw(a),
            );
            buf.put(b'\n');
        }
        for line in buf.lines() {
            crate::pr_warn!("{}", line);
        }
    }
    true
}
