//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! bugdrill — the synthetic planted bug for the ACTIVE instrumentation
//! drill (the grqwedge precedent: a debug-profile-only injector that
//! lets the localization rig be PROVED end to end).
//!
//! The planted bug: `dbg_bug_driver` takes a record length, CORRUPTS it
//! (a << 8 — the value-level bug class the reference's debug workflows
//! exist for), and passes it to `dbg_bug_copy`. The copy clamps (no
//! memory unsafety — the planted bug is a VALUE bug like a real
//! length-field confusion), but the caller-visible result is wrong:
//! the symptom an engineer would chase.
//!
//! The drill: with ZERO kernel changes, attach a kretprobe on the
//! driver (arg0 = the requested length) + a kprobe with arg capture on
//! the copy (arg2 = the length as PASSED) — the trace names the
//! function pair and the two values, localizing the corruption.
//!
//! Gating: compiled only with the `debug-active` feature (the DEBUG=1
//! profile); the trigger file arms nothing at boot.

use alloc::format;
use alloc::string::String;

/// The scratch the copy clamps into (the bug must stay a VALUE bug —
/// no overflow, no memory unsafety). The cap is BELOW the driver's
/// expected request (64): the corrupted length clamps to a DIFFERENT
/// value than an honest pass would produce, so the symptom is visible
/// in the copy's reported count.
const COPY_CAP: usize = 32;

/// The source bytes the copy reads (a stable pattern so the copied
/// count is observable). The destination uses atomics — safe-Rust
/// static mutation, no edges needed for a 64-byte debug scratch.
static BUG_SRC: [u8; COPY_CAP] = [0xA5; COPY_CAP];
static BUG_DST: [core::sync::atomic::AtomicU8; COPY_CAP] = {
    #[allow(clippy::declare_interior_mutable_const)]
    const Z: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);
    [Z; COPY_CAP]
};

/// THE DRIVER (the bug carrier): corrupts the length before passing it
/// on. #[no_mangle] so the kallsyms table and kprobe_events address it
/// by the plain name.
#[no_mangle]
#[inline(never)]
pub extern "C" fn dbg_bug_driver(req_len: u64) -> u64 {
    // THE BUG: the length is corrupted (<< 8 — 0x40 becomes 0x4000)
    // before the callee sees it. A real-world length-field confusion.
    let corrupted = req_len << 8;
    dbg_bug_copy(BUG_DST.as_ptr() as u64, BUG_SRC.as_ptr() as u64, corrupted)
}

/// THE COPY (the callee): clamps at COPY_CAP, returns the copied count.
#[no_mangle]
#[inline(never)]
pub extern "C" fn dbg_bug_copy(dst: u64, src: u64, len: u64) -> u64 {
    // The copy is safe by construction: dst/src are THIS module's
    // static scratch (BUG_DST/BUG_SRC — the only addresses the trigger
    // ever passes), len is clamped, and both buffers are COPY_CAP.
    // (dst/src stay as u64 parameters because the DRILL probes them as
    // plain integers — the value-level story is the point.)
    let n = (len as usize).min(COPY_CAP);
    let mut copied = 0usize;
    for i in 0..n {
        BUG_DST[i].store(BUG_SRC[i], core::sync::atomic::Ordering::Relaxed);
        copied += 1;
    }
    let _ = (dst, src);
    copied as u64
}

/// The bench target for the armed-cost measurement: a tiny function
/// called in a tight loop (probe it, measure; remove, measure).
#[no_mangle]
#[inline(never)]
pub extern "C" fn dbg_bench_target(x: u64) -> u64 {
    x.wrapping_add(1)
}

/// Run one bugdrill pass (the trigger file body): driver(0x40) and the
/// report the engineer would see as the SYMPTOM.
pub fn trigger() -> String {
    let ret = dbg_bug_driver(0x40);
    format!(
        "BUGDRILL: dbg_bug_driver(0x40) -> copy reported {} bytes (expected 64 — corrupted?)\n",
        ret
    )
}

/// The bench: call `dbg_bench_target` `n` times, return the elapsed ns.
pub fn bench(n: u64) -> u64 {
    let t0 = crate::drivers::timer::monotonic_ns_since_boot();
    let mut acc = 0u64;
    let mut i = 0u64;
    while i < n {
        // Single-add per iteration (the loop must stay linear — an
        // accumulating form double-adds and overflows after ~33 iters).
        acc = dbg_bench_target(acc);
        i += 1;
    }
    let t1 = crate::drivers::timer::monotonic_ns_since_boot();
    // Keep acc alive (the compiler must not elide the loop).
    if acc == u64::MAX {
        crate::println!("BUGDRILL: bench overflow");
    }
    t1.saturating_sub(t0)
}

/// Register the debugfs surface: /sys/kernel/debug/ruxdbg/bugdrill
/// (write 1 = one buggy pass; write "bench N" = the cost bench).
pub fn register() {
    use crate::fs::debugfs;
    if !debugfs::create_dir("/ruxdbg") {
        return;
    }
    debugfs::create_file(
        "/ruxdbg/bugdrill",
        0o620,
        || {
            b"write 1 = run the planted-bug pass; write bench N = loop dbg_bench_target N times\n"
                .to_vec()
        },
        Some(|buf: &[u8]| {
            let text = core::str::from_utf8(buf).unwrap_or("").trim();
            if text.is_empty() {
                return 0;
            }
            if let Some(n) = text.strip_prefix("bench") {
                let n: u64 = n.trim().parse().unwrap_or(10_000);
                let ns = bench(n);
                crate::println!(
                    "BUGDRILL: bench {} calls of dbg_bench_target in {} ns ({} ns/call)",
                    n,
                    ns,
                    ns / n.max(1)
                );
                return 0;
            }
            let out = trigger();
            crate::println!("{}", out);
            0
        }),
    );
}
