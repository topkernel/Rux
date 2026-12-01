//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! vDSO (virtual dynamic shared object) — P2.
//!
//! FRAMEKERNEL CLASSIFICATION (unsafe-slim L7, 2026-11-21), SUPERSEDED
//! by the mainline one-audited-file consolidation (2026-11-27): this
//! file WAS mm's second edge file; its raw page-word accesses (the
//! seqlock word, the volatile field pairs, the lfence;rdtsc asm) now
//! live in the subsystem's ONE audited unsafe file (`crate::mm::edges`,
//! INV-MM-VDSO family) and this file is zero-unsafe safe code over
//! those edges. The protocol docs and the invariants below are
//! unchanged.
//!
//! INV-MM-VDSO (the invariants this primitive owns):
//! - The data page (`VDSO_DATA_PAGE`) is written ONLY by the timer-tick
//!   / clock-set refresh paths under the seqlock protocol
//!   (seq |= 1 → write fields → seq += 1), and read by user code that
//!   validates the seq word before trusting the fields.
//! - Word accesses are VOLATILE by contract (fields may be concurrently
//!   read by user mappings; coherence is the seq word's job).
//! - On x86_64 the page is the UNIFIED timekeeping anchor: `read_time`'s
//!   TSC branch and the vDSO functions compute the same value from the
//!   same words — the kernel/user bit-identity contract.
//! - Counter reads are architecture-ordered (`lfence;rdtsc` on x86_64)
//!   so the stamp sits inside the seq window.
//!
//! A two-page user mapping installed by every execve:
//!
//! ```text
//!   VDSO_BASE        +0    data page  (RW)  kernel-updated time base
//!   VDSO_BASE+0x1000 +1    code page  (RX)  minimal ELF with 3 symbols
//! ```
//!
//! `AT_SYSINFO_EHDR` points at the code page; musl/glibc parse the ELF's
//! dynamic symbol table and call the functions directly, making
//! clock_gettime/gettimeofday/clock_getres user-space fast paths.
//!
//! Time source: the 10 MHz `time` CSR (100 ns per cycle exactly — no
//! mult/shift fixed-point needed, `ns = base_ns + (cycle - base_cycle) *
//! 100`). The kernel refreshes {seq, base_cycle, base_ns} from the timer
//! tick under a seqlock; the vDSO functions interpolate from the current
//! `rdcycle` and retry when the seqlock moved mid-read.
//!
//! Data page layout (offsets in bytes):
//!   0   u32  seq            (odd = write in progress)
//!   8   u64  base_cycles    time CSR at the last refresh
//!   16  u64  base_mono_ns   monotonic ns at the last refresh
//!   24  u64  wall_epoch_ns  REALTIME = monotonic + this (ns)
//!   32  u32  tz_minuteswest (always 0: no timezone model)
//!   36  u32  tz_dsttime
//!
//! (x86_64 differs: the page is the UNIFIED timekeeping anchor —
//! see the `x86_track` module for the layout and the kernel/user
//! bit-identity contract.)
//!
//! Functions (RV64 code, built below by a mini assembler):
//!   __vdso_clock_gettime(clk, struct timespec*)       0 / -ENOSYS
//!   __vdso_gettimeofday(struct timeval*, struct tz*)  0
//!   __vdso_clock_getres(clk, struct timespec*)        0 / -ENOSYS
//!
//! Supported clocks: REALTIME(0), MONOTONIC(1), MONOTONIC_RAW(4),
//! BOOTTIME(7), TAI(11 = REALTIME + 37). x86_64: every other clockid
//! (the COARSE clocks, CPUTIME ids, garbage) falls back INSIDE the vDSO
//! to the real syscall — the reference's shape (see mod x86 dispatch).

// (INV-VDSO-DATA-1: the vDSO data page family — the page is a fixed
// static mapping whose seqlock/fields are accessed at page-constant
// offsets (the seq/data readers' contract); the tick/wr rows hold the
// seqlock write discipline.)
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU32, Ordering};

/// Fixed user mapping address (INTERP_BASE - 4 MiB, clear of the dynamic
/// linker's base).
pub const VDSO_BASE: u64 = 0x3FBE_C000_00;

/// auxv AT_SYSINFO_EHDR value: the code (ELF) page.
pub fn vdso_ehdr() -> u64 {
    VDSO_BASE + 4096
}

// ============================================================================
// Data page
// ============================================================================

/// The shared vDSO data page (4 KiB aligned), refreshed by
/// `vdso_data_tick()`.
#[repr(align(4096))]
struct VdsoDataPage([u8; 4096]);

static mut VDSO_DATA_PAGE: VdsoDataPage = VdsoDataPage([0; 4096]);

/// Raw address of the fixed data-page static. Safe: taking an address
/// is not a deref — every deref of these pages lives in the subsystem's
/// audited unsafe file (`crate::mm::edges`, the INV-MM-VDSO family).
#[inline]
pub(crate) fn data_page_addr() -> *mut u8 {
    core::ptr::addr_of_mut!(VDSO_DATA_PAGE).cast::<u8>()
}

/// Raw address of the fixed code-page static (see [`data_page_addr`]).
#[inline]
pub(crate) fn code_page_addr() -> *mut u8 {
    core::ptr::addr_of_mut!(VDSO_CODE_PAGE).cast::<u8>()
}

// The seqlock word IS data-page offset 0 (odd = write in progress).
//
// It must be accessed THROUGH the page pointer, never through a
// separate static: the user-side vDSO code reads page[0] and retries
// while it is odd or changed across the read. The original separate
// VDSO_SEQ static never aliased the page, so page[0] stayed 0 forever,
// no reader ever retried, and a reader descheduled between its
// base_tsc and base_mono_ns loads paired a stale tsc with a fresh mono
// — a vDSO clock AHEAD of the syscall clock by the whole preemption
// gap (LTP clock_gettime04: "Time travelled backwards (-454618735 ns)"
// on every clock, only on loads noisy enough to deschedule the reader
// for hundreds of ms). Kernel-side readers take the audited edge
// `crate::mm::edges::vdso_seq_ref` (INV-MM-VDSO-1); the page is only
// written from the timer-tick refresh paths below under the seqlock.

/// Refresh the data page snapshot (timer tick / clock-set paths).
///
/// Seqlock protocol: seq |= 1 (begin) → write fields → seq += 1 (end,
/// even). Readers retry while seq is odd or changed across the read.
#[cfg(not(feature = "x86_64"))]
pub fn vdso_data_tick() {
    let cycles = crate::drivers::timer::read_time();
    // 10 MHz source: 100 ns per cycle, exact.
    let mono_ns = cycles.saturating_mul(100);
    let epoch_ns = crate::timer::wall_epoch_offset_ns();
    // The three field writes are the audited edge's INV-MM-VDSO-3
    // write arm; the seqlock section brackets them and user readers
    // validate via the seq word before trusting the fields.
    let seq = crate::mm::edges::vdso_seq_ref();
    seq.fetch_or(1, Ordering::Release);
    crate::mm::edges::vdso_rv_tick_publish(cycles, mono_ns, epoch_ns);
    // tz fields (32/36) stay zero.
    seq.fetch_add(1, Ordering::Release);
}

/// x86_64 unified-track timekeeping (vDSO re-arm, 2026-11-15).
///
/// THE ANCHOR LIVES IN THIS PAGE — it is the single timekeeping state
/// for BOTH consumers. `read_time()`'s TSC branch (the clock behind
/// every syscall) and the vDSO functions compute the SAME value from
/// the SAME words with the SAME integer ops:
///
///   nom(t) = base_mono_nom + ((tsc(t) - cycle_last) * mult) >> 32
///
/// read under the seq protocol [seq1 → fields → lfence;rdtsc → seq2,
/// retry on odd/changed], then ×100 to ns. Integer-associative, so the
/// two tracks are BIT-IDENTICAL — this is what LTP clock_gettime04
/// demands: it interleaves libc/vDSO reads with raw-syscall reads
/// 10000x per clock and requires STRICT non-negative adjacent-pair
/// deltas in both directions; adjacent reads can sit <1 µs apart, so
/// any per-track bias (even 100 ns of rounding) eventually pairs
/// negative. The pre-re-arm publication (base sampled from the
/// per-CPU-corrected, ratcheted `read_time()`, read back by a raw-TSC
/// interpolation) carried the TSC_CPU_OFF spread between the publisher
/// and the reader — µs-class steady state, ms-class while APs
/// calibrated (tsleep2: -356 ms at t<1 s; cgt_probe5: syscall-vs-vdso
/// spread to +1.2 ms; clock_gettime04 iso4: -4582 ns residual) — and no
/// user-side fix could remove it: replicating per-CPU offsets via
/// rdtscp+TSC_AUX reproduces the spread, it does not erase it.
///
/// Design consequences:
/// - base_mono_nom is NOMINAL-domain (10 MHz ticks) and carries ALL
///   corrections folded in (boot continuity offset, 1 Hz resync
///   steps). It only ever moves FORWARD: refreshes add the measured
///   TSC delta, the resync adds its clamped step, so the track cannot
///   step back by construction (the kernel's TSC_LAST ratchet stays as
///   anomaly insurance and then never engages on a healthy track).
/// - Per-CPU TSC_CPU_OFF corrections are GONE. They existed for KVM
///   per-vCPU TSC offsets, which under this rig's invariant TSC are
///   synchronized (the sc110-114 "skews" were the shift-12 mult bug);
///   residual per-CPU divergence is measured at AP bringup and
///   reported (>1 ms trips a boot-log line) instead of corrected —
///   a correction spread across CPUs is exactly what the strict
///   adjacent-pair tests cannot tolerate.
/// - The seq word doubles as the WRITER lock: cmpxchg even→odd, a
///   losing writer skips this refresh (next tick catches up), so the
///   fetch_or(1) multi-writer tear of the old publication (two tick
///   CPUs racing both-begin → both-write → seq lands odd) is closed.
///
/// Data page x86 layout (offsets; mult is nominal-domain here, NOT
/// the old ×100 ns-domain value — the emitter multiplies by 100 after
/// the nominal sum, matching `monotonic_time()`'s split exactly):
///   8   u64 cycle_last      raw TSC at the last refresh
///   16  u64 base_mono_nom   nominal-domain mono at cycle_last
///   24  u64 wall_epoch_ns   REALTIME = mono + this (ns)
///   40  u64 mult            TSC→nominal mult (== TSC_MULSHIFT 32;
///                           write-once at promote; 44 stays RESERVED
///                           — the old overlap published mult|(32<<32))
///   48  u32 res_ns          clock_getres answer (1)
///   52  u64 max_interp_tsc  interpolation bound; beyond it the emitter
///                           falls back to the real syscall
#[cfg(feature = "x86_64")]
pub mod x86_track {
    use core::sync::atomic::Ordering;

    // ---- lane instrumentation (vdso-clock): fallback/skip counters ----
    pub static TRACK_READ_NONE: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);
    pub static PEEK_NONE: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);
    pub static TICK_SKIP: core::sync::atomic::AtomicU64 =
        core::sync::atomic::AtomicU64::new(0);
    #[inline]
    fn bump(c: &core::sync::atomic::AtomicU64, _tag: &str) {
        // Counters only, no console prints: the hunt prints fired every
        // 100 events and flooded the serial on SMP8 boots (ub2404:
        // 22k+ track-none events = 220+ lines/boot interleaved with
        // systemd output, burying getty and every diagnostic read-back).
        // Observability policy: instruments print nothing unless asked.
        c.fetch_add(1, Ordering::Relaxed);
    }
    /// Public bump for callers outside this module (vdso_data_tick).
    pub fn bump_pub(c: &core::sync::atomic::AtomicU64, tag: &str) {
        bump(c, tag)
    }

    // ------------------------------------------------------------------
    // field accessors (the page static — plain volatile loads/stores;
    // coherence is the seq word's job)
    // ------------------------------------------------------------------

    #[inline]
    pub(super) fn rd(off: usize) -> u64 {
        // Audited edge INV-MM-VDSO-2 (volatile in-page load).
        crate::mm::edges::vdso_field_read64(off)
    }
    #[inline]
    pub(super) fn wr(off: usize, v: u64) {
        // Audited edge INV-MM-VDSO-2 write arm (volatile in-page store).
        crate::mm::edges::vdso_field_write64(off, v)
    }

    /// lfence;rdtsc — the ORDERED counter read. A bare rdtsc can be
    /// hoisted across the field loads by the CPU; the seq protocol
    /// requires the TSC stamp to sit inside the seq1..seq2 window (the
    /// emitted vDSO code uses the identical pair). The asm itself is
    /// the audited edge `crate::mm::edges::lfence_rdtsc`.
    #[inline]
    pub fn read_tsc_ordered() -> u64 {
        crate::mm::edges::lfence_rdtsc()
    }

    /// (delta_tsc * mult) >> 32 — full-precision nominal mapping,
    /// MULTIPLY FIRST, SHIFT SECOND.
    ///
    /// sc204 history (the shift-first bug): `(delta >> 32) * mult` left
    /// the kernel clock with a granularity of `mult` nominal ticks — at
    /// 4.29 GHz that is ONE STEP EVERY 2^32 TSC ticks = 1.0008 SECONDS;
    /// every timed wait in the kernel (nanosleep expiry checks,
    /// scheduler deltas, binder slices, the OH boot chain) coarsened to
    /// 1 s steps. Multiply-then-shift keeps the ~3 ppm rate accuracy
    /// AND ~0.23 ns granularity; the u128 product of delta (< uptime ×
    /// 4.3 GHz) and mult (~10M) cannot overflow. Same expression the
    /// emitter's mul+shrd computes.
    #[inline]
    pub fn tsc_delta_nominal(delta: u64, mult: u64) -> u64 {
        (((delta as u128) * (mult as u128)) >> 32) as u64
    }

    // ------------------------------------------------------------------
    // writer side (all under cmpxchg even→odd; losers skip)
    // ------------------------------------------------------------------

    /// Take the page for writing. Returns false when another writer
    /// holds it (seq odd) — the caller skips this round.
    #[inline]
    pub(super) fn seq_try_begin() -> bool {
        let seq = crate::mm::edges::vdso_seq_ref();
        let cur = seq.load(Ordering::Relaxed);
        if cur & 1 != 0 {
            return false;
        }
        seq.compare_exchange(cur, cur | 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }
    #[inline]
    pub(super) fn seq_end() {
        crate::mm::edges::vdso_seq_ref().fetch_add(1, Ordering::Release);
    }

    /// Publish the initial anchor (promote_tsc_timekeeper; boot-time
    /// single-threaded, but the seq protocol runs anyway for uniformity).
    /// `base_mono_nom` must make the track continuous with the previous
    /// clock (the caller computes the continuity value).
    pub fn publish_tsc_anchor(mult: u64, cycle_last: u64, base_mono_nom: u64) {
        if !seq_try_begin() {
            // Cannot happen today (promote runs pre-SMP with IRQs
            // off); if it ever races, the next tick refresh
            // publishes — mult stays 0 and userspace falls back to
            // the syscall until then.
            return;
        }
        wr(40, mult);
        wr(8, cycle_last);
        wr(16, base_mono_nom);
        wr(48, 1); // res_ns
        seq_end();
    }

    /// Forward-only base step (1 Hz HPET resync). Returns false when
    /// another writer held the page (retry next second).
    pub fn tsc_anchor_step_forward(step_nominal: u64) -> bool {
        if step_nominal == 0 {
            return true;
        }
        if !seq_try_begin() {
            return false;
        }
        let base = rd(16);
        wr(16, base.wrapping_add(step_nominal));
        seq_end();
        true
    }

    /// The >25 s rebase pull-back (vCPU TSC-offset smash class). This
    /// is the ONE base movement that can go backward; it prints loudly
    /// at the caller and the TSC_LAST ratchet freezes the syscall track
    /// through the pull (the vDSO track steps back — a broken-by-
    /// definition state, documented, better than a 25 s-off clock).
    pub fn tsc_anchor_step_back(lead_nominal: u64) -> bool {
        if !seq_try_begin() {
            return false;
        }
        let base = rd(16);
        wr(16, base.wrapping_sub(lead_nominal));
        seq_end();
        true
    }

    // ------------------------------------------------------------------
    // reader side
    // ------------------------------------------------------------------

    /// Seq-validated anchor triple (no TSC read). None when not
    /// promoted (mult == 0) or the writer wedged odd.
    pub fn tsc_anchor_peek() -> Option<(u64, u64, u64)> {
        for _ in 0..128 {
            let s1 = crate::mm::edges::vdso_seq_ref().load(Ordering::Acquire);
            if s1 & 1 != 0 {
                continue;
            }
            let cl = rd(8);
            let base = rd(16);
            let mult = rd(40);
            let s2 = crate::mm::edges::vdso_seq_ref().load(Ordering::Acquire);
            if s1 != s2 {
                continue;
            }
            if mult == 0 {
                bump(&PEEK_NONE, "peek-none-mult0");
                return None; // not promoted
            }
            return Some((cl, base, mult));
        }
        bump(&PEEK_NONE, "peek-none-retry");
        None
    }

    /// The unified-track clock read (kernel side of the vDSO contract):
    /// seq1 → fields → lfence;rdtsc → seq2, then the nominal sum.
    /// IDENTICAL arithmetic to the emitted vDSO interpolation, so a
    /// syscall read and a vDSO read at the same instant agree bit for
    /// bit. None when not promoted / writer wedged (caller falls back;
    /// the TSC_LAST ratchet keeps that fallback monotonic).
    ///
    /// WRAP GUARD (vdso-clock hunt, 2026-11-18): a TSC that reads
    /// behind the published cycle_last (vCPU TSC-offset smash — the
    /// class the poisoned release boots hit) makes `raw - cl` wrap to
    /// ~2^64, and `(wrapped * mult) >> 32` manufactures ~2^32 SECONDS
    /// of time (exactly 2^32 × mult ≈ 4.3e16 nominal ticks). The
    /// emitted vDSO code already routes unsigned-above-bound deltas to
    /// the syscall fallback; the kernel twin must refuse them too —
    /// retry, then report unreadable (the caller's ratchet freeze is
    /// the safe degradation; the resync/rebase paths repair the anchor).
    pub fn tsc_track_now_nominal() -> Option<u64> {
        for _ in 0..128 {
            let s1 = crate::mm::edges::vdso_seq_ref().load(Ordering::Acquire);
            if s1 & 1 != 0 {
                continue;
            }
            let cl = rd(8);
            let base = rd(16);
            let mult = rd(40);
            if mult == 0 {
                return None; // not promoted
            }
            // The TSC stamp sits INSIDE the window: a refresh that
            // lands between the field loads and this read bumps the
            // seq word and the whole read retries — cycle_last can
            // never be ahead of the stamped TSC (no wrapped delta).
            let raw = read_tsc_ordered();
            let s2 = crate::mm::edges::vdso_seq_ref().load(Ordering::Acquire);
            if s1 != s2 {
                continue;
            }
            if raw < cl {
                // Wrapped-delta refusal (see the doc above). First
                // refusal per CPU prints the scene (cpu/raw/cl/base/
                // mult/seq) — the reference clocksource watchdog names
                // its skew numbers; without these the wedge stays
                // indistinguishable between vCPU-offset divergence and
                // an anchor-page corruption.
                {
                    let cpu = crate::arch::cpu_id() as usize;
                    static REFUSAL_SEEN: [core::sync::atomic::AtomicBool;
                        16] = [const { core::sync::atomic::AtomicBool::new(false) }; 16];
                    if cpu < 16
                        && !REFUSAL_SEEN[cpu].swap(true, Ordering::AcqRel)
                    {
                        crate::pr_warn!(
                            "tsc-track: WRAP-GUARD refusal cpu={} raw={:#x} cl={:#x} base={:#x} mult={:#x} seq={:#x} (cl-raw={}ns)",
                            cpu,
                            raw,
                            cl,
                            base,
                            mult,
                            s2,
                            cl.wrapping_sub(raw), // TSC cycles behind
                        );
                    }
                }
                continue;
            }
            let delta = raw - cl;
            return Some(base.wrapping_add(tsc_delta_nominal(delta, mult)));
        }
        bump(&TRACK_READ_NONE, "track-none");
        None
    }
}

/// x86_64 per-tick refresh: advance the anchor to NOW under the seq
/// word, and republish the epoch and interpolation bound. Forward-only
/// by construction (the measured TSC delta is non-negative); skipped
/// entirely while the TSC timekeeper is not promoted (mult == 0 keeps
/// userspace on the syscall fallback — the HPET/jiffies clock then
/// serves every read).
#[cfg(feature = "x86_64")]
pub fn vdso_data_tick() {
    if x86_track::tsc_anchor_peek().is_none() {
        x86_track::bump_pub(&x86_track::TICK_SKIP, "tick-skip-peek");
        return; // TSC timekeeper not promoted — keep the page as-is
    }
    if !x86_track::seq_try_begin() {
        x86_track::bump_pub(&x86_track::TICK_SKIP, "tick-skip-writer");
        return; // another CPU is mid-refresh; next tick catches up
    }
    let cl = x86_track::rd(8);
    let base = x86_track::rd(16);
    let mult = x86_track::rd(40);
    // Ordered TSC stamp (vdso-clock discipline): the reader side
    // uses lfence;rdtsc so the stamp sits inside its seq window;
    // the writer stamps with the SAME ordered read so the anchor it
    // publishes is coherent with every reader's comparison (a bare
    // rdtsc can execute speculatively early relative to the field
    // loads — harmless today because raw >= cl is re-checked, but
    // the ordered read keeps the writer/reader pair symmetric).
    let raw = x86_track::read_tsc_ordered();
    // TSC must never read backward; if it ever does (vCPU TSC
    // smash), keep the old anchor — the emitted bound check sends
    // readers to the syscall and the resync report paths fire.
    if raw >= cl {
        let d = x86_track::tsc_delta_nominal(raw - cl, mult);
        x86_track::wr(16, base.wrapping_add(d));
        x86_track::wr(8, raw);
    }
    let epoch_ns = crate::timer::wall_epoch_offset_ns();
    x86_track::wr(24, epoch_ns);
    let hz = crate::drivers::intc::apic::TSC_FREQ.load(Ordering::Acquire);
    if hz >= 1_000_000 {
        // Interpolation bound: 50 ms of raw TSC. Refreshes happen
        // every tick (~10 ms); a healthy reader interpolates at most
        // a few tens of ms past cycle_last. A larger (or wrapped)
        // delta means the anchor is stale or the TSC jumped — the
        // emitter then takes the syscall fallback.
        x86_track::wr(52, hz / 20);
    }
    x86_track::seq_end();
}

/// Physical addresses of the two vDSO pages (data, code) for the exec
/// mapping. `vdso_init()` must have run (code page built).
#[cfg(not(feature = "x86_64"))]
pub fn vdso_pages_phys() -> (u64, u64) {
    let data_va = core::ptr::addr_of!(VDSO_DATA_PAGE) as *const u8 as u64;
    let code_va = core::ptr::addr_of!(VDSO_CODE_PAGE) as *const u8 as u64;
    let d = crate::arch::mm::virt_to_phys(
        crate::arch::mm::VirtAddr::new(data_va),
    );
    let c = crate::arch::mm::virt_to_phys(
        crate::arch::mm::VirtAddr::new(code_va),
    );
    (d.bits(), c.bits())
}

/// x86_64 twin: the two statics live in the kernel image mapping,
/// whose link identity `VMA - KERNEL_LINK_BASE == LMA` holds for the
/// whole image (the __START_KERNEL_map trick — see memory_layout.rs),
/// so the physical address is plain arithmetic, no linear-map lookup
/// (the riscv64 blocker — statics outside the linear map — does not
/// exist here; see the disabled riscv block in exec.rs).
///
/// The frames are memblock-reserved (the boot code reserves [0, real
/// image end] on x86_64), so every mm teardown skips them via
/// `is_foreign_user_frame` — the same machinery that keeps the GEM/fb
/// aliases alive. `map_page`'s LEAF-LOW-HIT scribble tripwire allows
/// exactly these two frames (mmu_init.rs).
#[cfg(feature = "x86_64")]
pub fn vdso_pages_phys() -> (u64, u64) {
    let data_va = core::ptr::addr_of!(VDSO_DATA_PAGE) as *const u8 as u64;
    let code_va = core::ptr::addr_of!(VDSO_CODE_PAGE) as *const u8 as u64;
    let base = crate::arch::mm::memory_layout::KERNEL_LINK_BASE as u64;
    (data_va - base, code_va - base)
}

/// The two user-aliased vDSO physical frames (mmu_init's LEAF-LOW-HIT
/// exclusion test).
#[cfg(feature = "x86_64")]
pub fn is_vdso_phys(phys: u64) -> bool {
    let (d, c) = vdso_pages_phys();
    phys == d || phys == c
}

// ============================================================================
// Code page — mini RV64 assembler
// ============================================================================

/// The vDSO ELF page (4 KiB aligned), built once by `vdso_init()`.
#[repr(align(4096))]
struct VdsoCodePage([u8; 4096]);

static mut VDSO_CODE_PAGE: VdsoCodePage = VdsoCodePage([0; 4096]);

#[cfg(not(feature = "x86_64"))]
mod rv {
    // The original RV64 mini-assembler + function emitters. On
    // aarch64 the vDSO mapping stays disabled, so the RV encoding
    // rides along inert (same state as before the x86_64 port).
    use alloc::vec::Vec;

    /// Tiny two-pass label assembler (u32 words, forward/backward branches).
    struct Asm {
        words: alloc::vec::Vec<u32>,
        labels: [Option<u32>; 16],
        /// (insn index, label id, is_b_type)
        fixups: alloc::vec::Vec<(usize, usize, bool)>,
    }

    impl Asm {
        fn new() -> Self {
            Self {
                words: alloc::vec::Vec::new(),
                labels: [None; 16],
                fixups: alloc::vec::Vec::new(),
            }
        }
        fn label(&mut self, l: usize) {
            self.labels[l] = Some(self.words.len() as u32);
        }
        fn emit(&mut self, w: u32) {
            self.words.push(w);
        }
        /// Emit a branch-format word (beq/bne skeleton) targeting `l`.
        fn br(&mut self, w: u32, l: usize) {
            self.fixups.push((self.words.len(), l, true));
            self.words.push(w);
        }
        /// Emit a `j label` targeting `l`.
        fn jal_rel(&mut self, l: usize) {
            self.fixups.push((self.words.len(), l, false));
            self.words.push((0u32 << 7) | 0x6F);
        }
        fn finish(mut self) -> alloc::vec::Vec<u32> {
            for (idx, l, is_b) in self.fixups.drain(..) {
                let target = self.labels[l].expect("vdso: undefined label") as i64;
                let off = (target - idx as i64) as u32;
                self.words[idx] |= if is_b { b_imm(off) } else { j_imm(off) };
            }
            self.words
        }
    }

    // ---- encoders (RV64I + M) ----

    fn r_type(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
        (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
    }
    fn i_type(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
        ((imm as u32 & 0xFFF) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
    }
    fn s_type(imm: i32, rs2: u32, rs1: u32, f3: u32, op: u32) -> u32 {
        let imm = imm as u32 & 0xFFF;
        ((imm >> 5) << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | ((imm & 0x1F) << 7) | op
    }
    /// B-type immediate bits to OR into a branch skeleton.
    fn b_imm(off: u32) -> u32 {
        ((off & 0x1000) << 19) | ((off & 0x7E0) << 20) | ((off & 0x1E) << 7) | ((off & 0x800) >> 4)
    }
    /// J-type immediate bits to OR into a jal skeleton.
    fn j_imm(off: u32) -> u32 {
        ((off & 0x100000) << 11) | ((off & 0x7FE) << 20) | ((off & 0x800) << 9) | (off & 0xFF000)
    }
    fn u_type(imm20: u32, rd: u32, op: u32) -> u32 {
        ((imm20 & 0xFFFFF) << 12) | (rd << 7) | op
    }
    fn beq_skel(rs1: u32, rs2: u32) -> u32 {
        r_type(0, rs2, rs1, 0, 0, 0x63)
    }
    fn bne_skel(rs1: u32, rs2: u32) -> u32 {
        r_type(0, rs2, rs1, 1, 0, 0x63)
    }

    // registers
    const ZERO: u32 = 0;
    const RA: u32 = 1;
    const T0: u32 = 5;
    const T1: u32 = 6;
    const T2: u32 = 7;
    const T3: u32 = 28;
    const T4: u32 = 29;
    const T5: u32 = 30;
    const T6: u32 = 31;
    const A0: u32 = 10;
    const A1: u32 = 11;
    const A6: u32 = 16;
    const A7: u32 = 17;
    const S2: u32 = 18;

    // labels (each used by exactly ONE label() site — no re-binding)
    const L_CGI_RETRY_W: usize = 0;
    const L_CGI_MONO: usize = 1;
    const L_CGI_WALL: usize = 2;
    const L_CGI_TAI: usize = 3;
    const L_CGI_SPLIT: usize = 4;
    const L_CGI_RETRY_M: usize = 5;
    const L_GV_TV: usize = 6;
    const L_GV_RETRY: usize = 7;
    const L_GV_STORE: usize = 8;
    const L_GV_TZ: usize = 9;
    const L_GV_TZF: usize = 10;
    const L_RES_OK: usize = 11;
    const L_RES_FILL: usize = 12;

    /// `li rd, imm` (any positive 32-bit value).
    fn emit_li(a: &mut Asm, rd: u32, v: u32) {
        let lo = ((v as i32) << 20) >> 20; // sign-extended low 12 bits
        let hi = ((v as i64 - lo as i64) >> 12) as u32;
        let mut used = false;
        if hi != 0 {
            a.emit(u_type(hi, rd, 0x37)); // lui
            used = true;
        }
        if lo != 0 || !used {
            if used {
                a.emit(i_type(lo, rd, 0, rd, 0x1B)); // addiw (32-bit, sign-ext)
            } else {
                a.emit(i_type(lo, ZERO, 0, rd, 0x13)); // addi from x0
            }
        }
    }

    /// Prologue: compute the DATA page base into t2. `pc_off` is the emitting
    /// function's offset inside the code page (auipc reads its own PC).
    fn emit_data_base(a: &mut Asm, pc_off: u32) {
        a.emit(u_type(0xFFFFF, T2, 0x17)); // auipc t2, -1 → data + pc_off
        emit_li(a, T6, pc_off);
        a.emit(r_type(0x20, T6, T2, 0, T2, 0x33)); // sub t2, t2, t6 → data base
    }

    /// Seqlock-read under `retry` label: t4 = base_cycles, t5 = base_mono_ns.
    /// Clobbers t3, a6.
    fn emit_seqlock_read(a: &mut Asm, retry: usize) {
        a.label(retry);
        a.emit(i_type(0, T2, 2, T3, 0x03)); // lw t3, 0(t2)     seq
        a.emit(i_type(1, T3, 7, T4, 0x13)); // andi t4, t3, 1
        a.br(bne_skel(T4, ZERO), retry); // bnez t4, retry
        a.emit(0x0FF0_000F); // fence iorw, iorw (acquire)
        a.emit(i_type(8, T2, 3, T4, 0x03)); // ld t4, 8(t2)    base_cycles
        a.emit(i_type(16, T2, 3, T5, 0x03)); // ld t5, 16(t2)  base_mono_ns
        a.emit(i_type(0, T2, 2, A6, 0x03)); // lw a6, 0(t2)    seq2
        a.br(bne_skel(T3, A6), retry); // bne t3, a6, retry
    }

    /// t5 += (rdtime - t4) * 100 (ns interpolation at 10 MHz).
    ///
    /// IMPORTANT: read the SAME counter the kernel snapshots into the data
    /// page (CLINT `time`, CSR 0xC01 — see vdso_data_tick). The old code used
    /// `rdcycle` (0xC00), a different counter whose rate only approximately
    /// matches the CLINT under QEMU TCG; the two drifted by seconds under
    /// host load and vdso time() ran away from kernel wall_secs() (mtime
    /// source) — LTP utime01/02/03 before/after windows failed. U-mode
    /// access is enabled by scounteren.TM set in arch init.
    fn emit_interpolate(a: &mut Asm) {
        a.emit(i_type(0xC01, ZERO, 2, A7, 0x73)); // rdtime a7
        a.emit(r_type(0x20, T4, A7, 0, A7, 0x33)); // sub a7, a7, t4
        a.emit(i_type(100, ZERO, 0, T1, 0x13)); // li t1, 100
        a.emit(r_type(1, T1, A7, 0, A7, 0x33)); // mul a7, a7, t1
        a.emit(r_type(0, A7, T5, 0, T5, 0x33)); // add t5, t5, a7
    }

    fn emit_ret(a: &mut Asm) {
        a.emit(i_type(0, RA, 0, ZERO, 0x67)); // ret
    }

    /// __vdso_clock_gettime(clk=a0, tp=a1).
    pub fn emit_clock_gettime(off: u32) -> alloc::vec::Vec<u32> {
        let mut a = Asm::new();
        emit_data_base(&mut a, off);
        a.emit(i_type(0, ZERO, 0, S2, 0x13)); // li s2, 0 (TAI extra secs)
        a.br(beq_skel(A0, ZERO), L_CGI_WALL); // REALTIME
        a.emit(i_type(1, ZERO, 0, T0, 0x13));
        a.br(beq_skel(A0, T0), L_CGI_MONO);
        a.emit(i_type(4, ZERO, 0, T0, 0x13));
        a.br(beq_skel(A0, T0), L_CGI_MONO);
        a.emit(i_type(7, ZERO, 0, T0, 0x13));
        a.br(beq_skel(A0, T0), L_CGI_MONO);
        a.emit(i_type(11, ZERO, 0, T0, 0x13));
        a.br(beq_skel(A0, T0), L_CGI_TAI);
        a.emit(i_type(-38, ZERO, 0, A0, 0x13)); // li a0, -ENOSYS
        emit_ret(&mut a);
        a.label(L_CGI_TAI);
        a.emit(i_type(37, ZERO, 0, S2, 0x13)); // li s2, 37
        a.label(L_CGI_WALL);
        emit_seqlock_read(&mut a, L_CGI_RETRY_W);
        emit_interpolate(&mut a);
        // Wall clock: add the ns-precise epoch offset to the interpolated
        // monotonic ns BEFORE the sec/nsec split (a seconds-only epoch lost
        // sub-second clock_settime deltas — LTP clock_settime01).
        a.emit(i_type(24, T2, 3, A6, 0x03)); // ld a6, 24(t2) epoch ns
        a.emit(r_type(0, A6, T5, 0, T5, 0x33)); // add t5, t5, a6
        a.emit(r_type(0, S2, ZERO, 0, A6, 0x33)); // add a6, s2, 0 (TAI secs)
        a.jal_rel(L_CGI_SPLIT);
        a.label(L_CGI_MONO);
        emit_seqlock_read(&mut a, L_CGI_RETRY_M);
        emit_interpolate(&mut a);
        a.emit(i_type(0, ZERO, 0, A6, 0x13)); // li a6, 0
        a.jal_rel(L_CGI_SPLIT);
        // L_SPLIT: ns → (sec + a6 extra, nsec), store timespec at (a1).
        a.label(L_CGI_SPLIT);
        emit_li(&mut a, T1, 1_000_000_000);
        a.emit(r_type(1, T1, T5, 5, A7, 0x33)); // divu a7, t5, t1
        a.emit(r_type(1, T1, T5, 7, T4, 0x33)); // remu t4, t5, t1
        a.emit(r_type(0, A6, A7, 0, A7, 0x33)); // add a7, a7, a6
        a.emit(s_type(0, A7, A1, 3, 0x23)); // sd a7, 0(a1)
        a.emit(s_type(8, T4, A1, 3, 0x23)); // sd t4, 8(a1)
        a.emit(i_type(0, ZERO, 0, A0, 0x13)); // li a0, 0
        emit_ret(&mut a);
        a.finish()
    }

    /// __vdso_gettimeofday(tv=a0, tz=a1).
    pub fn emit_gettimeofday(off: u32) -> alloc::vec::Vec<u32> {
        let mut a = Asm::new();
        emit_data_base(&mut a, off);
        a.br(bne_skel(A0, ZERO), L_GV_TV);
        a.jal_rel(L_GV_TZ);
        a.label(L_GV_TV);
        emit_seqlock_read(&mut a, L_GV_RETRY);
        emit_interpolate(&mut a);
        // Wall clock with ns-precise epoch: total ns → (sec, usec).
        a.emit(i_type(24, T2, 3, A6, 0x03)); // ld a6, 24(t2) epoch ns
        a.emit(r_type(0, A6, T5, 0, T5, 0x33)); // add t5, t5, a6
        emit_li(&mut a, T1, 1_000_000_000);
        a.emit(r_type(1, T1, T5, 5, T4, 0x33)); // divu t4, t5, t1 → sec
        a.emit(r_type(1, T1, T5, 7, A6, 0x33)); // remu a6, t5, t1 → rem ns
        a.emit(i_type(1000, ZERO, 0, T1, 0x13)); // li t1, 1000
        a.emit(r_type(1, T1, A6, 5, A6, 0x33)); // divu a6, a6, t1 → usec
        a.label(L_GV_STORE);
        a.emit(s_type(0, A6, A0, 3, 0x23)); // sd a6, 0(a0) tv_sec
        a.emit(s_type(8, T4, A0, 3, 0x23)); // sd t4, 8(a0) tv_usec
        a.label(L_GV_TZ);
        a.br(bne_skel(A1, ZERO), L_GV_TZF);
        a.emit(i_type(0, ZERO, 0, A0, 0x13)); // li a0, 0
        emit_ret(&mut a);
        a.label(L_GV_TZF);
        a.emit(i_type(32, T2, 2, T3, 0x03)); // lw t3, 32(t2) tz_minuteswest
        a.emit(s_type(0, T3, A1, 2, 0x23)); // sw t3, 0(a1)
        a.emit(s_type(4, ZERO, A1, 2, 0x23)); // sw x0, 4(a1)
        a.emit(i_type(0, ZERO, 0, A0, 0x13)); // li a0, 0
        emit_ret(&mut a);
        a.finish()
    }

    /// __vdso_clock_getres(clk=a0, res=a1): {0, 100ns}.
    pub fn emit_clock_getres(off: u32) -> alloc::vec::Vec<u32> {
        let mut a = Asm::new();
        emit_data_base(&mut a, off);
        for clk in [0u32, 1, 4, 7, 11] {
            a.emit(i_type(clk as i32, ZERO, 0, T0, 0x13));
            a.br(beq_skel(A0, T0), L_RES_OK);
        }
        a.emit(i_type(-38, ZERO, 0, A0, 0x13)); // li a0, -ENOSYS
        emit_ret(&mut a);
        a.label(L_RES_OK);
        a.br(bne_skel(A1, ZERO), L_RES_FILL);
        a.emit(i_type(0, ZERO, 0, A0, 0x13));
        emit_ret(&mut a);
        a.label(L_RES_FILL);
        a.emit(s_type(0, ZERO, A1, 3, 0x23)); // sd x0, 0(a1)  tv_sec = 0
        a.emit(i_type(100, ZERO, 0, T0, 0x13)); // li t0, 100
        a.emit(s_type(8, T0, A1, 3, 0x23)); // sd t0, 8(a1)  tv_nsec = 100
        a.emit(i_type(0, ZERO, 0, A0, 0x13));
        emit_ret(&mut a);
        a.finish()
    }
}

// ============================================================================
// x86_64 code page emitters (106th vDSO lever, re-armed 2026-11-15)
// ============================================================================
//
// Three position-dependent functions, hand-encoded System V AMD64:
//   __vdso_clock_gettime(rdi=clk, rsi=tp)   -> 0 / raw -errno (fallback)
//   __vdso_gettimeofday (rdi=tv,  rsi=tz)   -> 0
//   __vdso_clock_getres (rdi=clk, rsi=res)  -> 0 / -ENOSYS
//
// Register contract per function: r11 = data page base (RIP-relative
// LEA, so the code page works at whatever VDSO_BASE it is mapped at),
// r10 = TAI extra seconds, rax/rcx/rdx/r8/r9 scratch. Only
// caller-saved registers are touched — no stack frame; the sole stack
// access is seqlock_read's balanced push/pop rdx (seq1 across RDTSC;
// see there).
//
// Time math IS the kernel's TSC path (drivers/timer/x86_64.rs
// read_time → x86_track::tsc_track_now_nominal): the seq protocol
// [seq1 → cycle_last/base/mult → LFENCE;RDTSC → seq2, retry] then
//   nom = base_mono_nom + ((tsc - cycle_last) * mult) >> 32
//   ns  = nom * 100
// The kernel syscall path computes the identical expression from the
// identical page words (and splits ns with the same floor arithmetic
// as monotonic_time()), so a vDSO read and a syscall read at the same
// instant are bit-identical — the strict adjacent-pair requirement of
// LTP clock_gettime04 (see the x86_track doc above). mult is the
// nominal-domain TSC multiplier; shift is always 32, an immediate in
// MUL+SHRD. A delta beyond the published bound (offset 52) — anchor
// stale or TSC smashed — falls back to the real syscall.
#[cfg(feature = "x86_64")]
mod x86 {
    use alloc::vec::Vec;

    /// Byte assembler with rel8 label fixups (every branch in the three
    /// functions is short — the bodies are < 200 bytes) plus rel32 jumps
    /// for the few long hops (dispatch → syscall fallback).
    struct Asm {
        bytes: Vec<u8>,
        labels: [Option<usize>; 8],
        /// (insn index, label, byte position of the rel8 slot)
        fixups: Vec<(usize, usize, usize)>,
        /// (label, byte position of the rel32 slot)
        fixups32: Vec<(usize, usize)>,
    }

    impl Asm {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                labels: [None; 8],
                fixups: Vec::new(),
                fixups32: Vec::new(),
            }
        }
        fn b(&mut self, bytes: &[u8]) {
            self.bytes.extend_from_slice(bytes);
        }
        fn label(&mut self, l: usize) {
            self.labels[l] = Some(self.bytes.len());
        }
        fn jcc(&mut self, op: u8, l: usize) {
            self.fixups.push((usize::MAX, l, self.bytes.len() + 1));
            self.b(&[op, 0]);
        }
        /// Near jmp (E9 rel32).
        fn jmp32(&mut self, l: usize) {
            self.fixups32.push((l, self.bytes.len() + 1));
            self.b(&[0xE9, 0, 0, 0, 0]);
        }
        /// Near jcc (0F 8x rel32).
        fn jcc32(&mut self, op: u8, l: usize) {
            self.fixups32.push((l, self.bytes.len() + 2));
            self.b(&[0x0F, op, 0, 0, 0, 0]);
        }
        fn finish(mut self) -> Vec<u8> {
            for (_, l, at) in self.fixups.drain(..) {
                let target = self.labels[l].expect("vdso x86: undefined label") as i64;
                let rel = target - (at as i64 + 1);
                assert!(
                    (-128..=127).contains(&rel),
                    "vdso x86: rel8 out of range ({rel})"
                );
                self.bytes[at] = rel as u8;
            }
            for (l, at) in self.fixups32.drain(..) {
                let target = self.labels[l].expect("vdso x86: undefined label") as i64;
                let rel = target - (at as i64 + 4);
                assert!(
                    rel >= i32::MIN as i64 && rel <= i32::MAX as i64,
                    "vdso x86: rel32 out of range ({rel})"
                );
                self.bytes[at..at + 4].copy_from_slice(&(rel as i32).to_le_bytes());
            }
            self.bytes
        }
    }

    /// `lea r11, [rip - (0x1000 + off + 7)]` — r11 = the DATA page base
    /// (one page below this function's page).
    fn lea_data_base(a: &mut Asm, off: u32) {
        let d: i32 = -((off + 7 + 0x1000) as i32);
        a.b(&[0x4C, 0x8D, 0x1D]);
        a.b(&d.to_le_bytes());
    }

    // ---- shared instruction fragments (see the table above) ----
    //
    // Seqlock read WITH the TSC stamp inside the window — the protocol
    // the kernel's tsc_track_now_nominal() uses. The in-window rdtsc
    // guarantees cycle_last <= stamped TSC at seq2-check time (a
    // refresh landing between the field loads and the rdtsc bumps the
    // seq word and the whole read retries), so the delta never wraps.
    //   edx = seq1; r8 = cycle_last(+8); r9 = base_mono_nom(+16);
    //   rcx = mult(+40); lfence; rdtsc -> rax; seq2 recheck.
    //
    // seq1 must survive RDTSC, which clobbers rax/rdx — and every other
    // register is live (rdi/rsi are the caller's args, also the syscall
    // fallback ABI; rcx mult; r8/r9 fields; r10 TAI secs; r11 page). A
    // balanced PUSH/POP RDX around the pair is the only stack touch in
    // the three functions (8 bytes, transient, leaf-safe: any async
    // event sees a consistent rsp and the slot sits inside the red
    // zone). Without it the rebase `cmp [r11],edx` would compare the
    // seq word against rdx's POST-shl low half — always 0 — and the
    // retry loop would never exit once the first publication bumps the
    // seq word off 0 (every fast-path read would spin).
    fn seqlock_read(a: &mut Asm, retry: usize) {
        a.label(retry);
        a.b(&[0x41, 0x8B, 0x13]); // mov edx,[r11]      seq1
        a.b(&[0xF6, 0xC2, 0x01]); // test dl,1
        a.jcc(0x75, retry); //     jne retry
        a.b(&[0x4D, 0x8B, 0x43, 0x08]); // mov r8,[r11+8]   cycle_last
        a.b(&[0x4D, 0x8B, 0x4B, 0x10]); // mov r9,[r11+16]  base_mono_nom
        a.b(&[0x49, 0x8B, 0x4B, 0x28]); // mov rcx,[r11+40] mult
        a.b(&[0x52]); // push rdx — seq1 survives the rdtsc
        a.b(&[0x0F, 0xAE, 0xE8]); // lfence (ordered rdtsc)
        a.b(&[0x0F, 0x31]); //     rdtsc
        a.b(&[0x48, 0xC1, 0xE2, 0x20]); // shl rdx,32
        a.b(&[0x48, 0x09, 0xD0]); //     or rax,rdx        rax = raw tsc
        a.b(&[0x5A]); // pop rdx — seq1 back (rdx dead after the or)
        a.b(&[0x41, 0x39, 0x13]); //     cmp [r11],edx     seq2 recheck
        a.jcc(0x75, retry); //     jne retry
    }
    /// rax = interpolated ns from (rax raw tsc, r8 cycle_last,
    /// r9 base_mono_nom, rcx mult) — the unified-track arithmetic:
    /// nom = base + ((tsc - cycle_last) * mult) >> 32; ns = nom * 100.
    ///
    /// `fb` is the fallback label: when the raw-TSC delta since
    /// cycle_last exceeds the published bound (data page +52), the
    /// interpolation is untrustworthy — the anchor is stale (ticks
    /// stopped) or the TSC jumped — so issue the REAL syscall (rdi and
    /// rsi still carry the caller's arguments, which is the syscall ABI
    /// too). A wrapped (negative) delta also compares unsigned-above
    /// and takes the fallback.
    fn interpolate(a: &mut Asm, fb: usize) {
        a.b(&[0x4C, 0x29, 0xC0]); //     sub rax,r8       delta tsc
        a.b(&[0x49, 0x8B, 0x53, 0x34]); // mov rdx,[r11+52] max_interp_tsc
        a.b(&[0x48, 0x39, 0xD0]); //     cmp rax,rdx
        a.jcc(0x77, fb); //     ja  fallback (also catches wrapped delta)
        a.b(&[0x48, 0xF7, 0xE1]); //     mul rcx          rdx:rax
        a.b(&[0x48, 0x0F, 0xAC, 0xD0, 0x20]); // shrd rax,rdx,32   nom_delta
        a.b(&[0x4C, 0x01, 0xC8]); //     add rax,r9       + base_mono_nom
        a.b(&[0x48, 0x6B, 0xC0, 0x64]); // imul rax,rax,100  nominal -> ns
    }
    /// ns in rax -> timespec {rax+r10 sec, rdx nsec} stored at rsi.
    fn split_store(a: &mut Asm) {
        a.b(&[0xB9, 0x00, 0xCA, 0x9A, 0x3B]); // mov ecx,1000000000
        a.b(&[0x31, 0xD2]); //     xor edx,edx
        a.b(&[0x48, 0xF7, 0xF1]); // div rcx
        a.b(&[0x4C, 0x01, 0xD0]); // add rax,r10       TAI secs
        a.b(&[0x48, 0x89, 0x06]); // mov [rsi],rax
        a.b(&[0x48, 0x89, 0x56, 0x08]); // mov [rsi+8],rdx
        a.b(&[0x31, 0xC0]); //     xor eax,eax
        a.b(&[0xC3]); //     ret
    }
    /// Clock dispatch. REALTIME(0)/MONOTONIC(1)/RAW(4)/BOOTTIME(7)/TAI(11)
    /// take the fast path; EVERYTHING ELSE — the COARSE clocks (5/6, which
    /// the syscall serves grid-snapped from the same track), CPUTIME ids,
    /// and garbage — goes to the SYSCALL FALLBACK, the reference's shape:
    /// Linux's __vdso_clock_gettime never returns -ENOSYS itself, it
    /// internally falls back to the real syscall for every clock the
    /// fast path doesn't carry (coarse included). Returning the raw
    /// syscall's result (0, or -errno raw) instead of -ENOSYS also keeps
    /// RAW vDSO callers correct: LTP's vdso variants check `ret != 0`
    /// with errno==ENOSYS to skip, but a vDSO function cannot set errno,
    /// and the caller's errno is stale harness state (clock_gettime04's
    /// j=2 read ECHILD left by LTP's own wait() reaping — TFAIL on every
    /// COARSE clock with the -ENOSYS form).
    fn dispatch(a: &mut Asm, wall: usize, mono: usize, tai: usize, fb: usize) {
        a.b(&[0x48, 0x85, 0xFF]); // test rdi,rdi     REALTIME(0)
        a.jcc(0x74, wall);
        a.b(&[0x48, 0x83, 0xFF, 0x01]); // cmp rdi,1  MONOTONIC
        a.jcc(0x74, mono);
        a.b(&[0x48, 0x83, 0xFF, 0x04]); // cmp rdi,4  MONOTONIC_RAW
        a.jcc(0x74, mono);
        a.b(&[0x48, 0x83, 0xFF, 0x07]); // cmp rdi,7  BOOTTIME
        a.jcc(0x74, mono);
        a.b(&[0x48, 0x83, 0xFF, 0x0B]); // cmp rdi,11 TAI
        a.jcc(0x74, tai);
        a.jmp32(fb); // everything else: real syscall
    }

    const L_WALL: usize = 0;
    const L_MONO: usize = 1;
    const L_TAI: usize = 2;
    const L_RETRY_W: usize = 3;
    const L_RETRY_M: usize = 4;
    const L_SPLIT: usize = 5;
    const L_FB_CGI: usize = 6;

    /// `mov eax, nr; syscall; ret` — the bound-exceeded fallback. rdi/rsi
    /// still hold the caller's arguments in the SysV clock/gettimeofday
    /// register contract, which is exactly the syscall ABI too.
    fn syscall_fallback(a: &mut Asm, nr: u32) {
        a.b(&[0xB8]);
        a.b(&nr.to_le_bytes());
        a.b(&[0x0F, 0x05]); // syscall
        a.b(&[0xC3]); //     ret
    }

    pub fn emit_clock_gettime(off: u32) -> Vec<u8> {
        let mut a = Asm::new();
        lea_data_base(&mut a, off);
        a.b(&[0x45, 0x31, 0xD2]); // xor r10d,r10d   extra secs = 0
        dispatch(&mut a, L_WALL, L_MONO, L_TAI, L_FB_CGI);
        a.label(L_TAI);
        a.b(&[0x41, 0xBA, 0x25, 0x00, 0x00, 0x00]); // mov r10d,37
        a.label(L_WALL);
        seqlock_read(&mut a, L_RETRY_W);
        interpolate(&mut a, L_FB_CGI);
        a.b(&[0x49, 0x03, 0x43, 0x18]); // add rax,[r11+24]  + epoch ns
        a.b(&[0xEB, 0x00]); //     jmp L_SPLIT (fixup-free: patched below)
        // Patch the short jmp target manually (single use, no label
        // machinery needed): displacement to the split body.
        let split_at = a.bytes.len();
        a.label(L_MONO);
        seqlock_read(&mut a, L_RETRY_M);
        interpolate(&mut a, L_FB_CGI);
        let after_mono = a.bytes.len();
        let rel = (after_mono as i64 - split_at as i64) as i8;
        a.bytes[split_at - 1] = rel as u8;
        a.label(L_SPLIT);
        split_store(&mut a);
        a.label(L_FB_CGI);
        syscall_fallback(&mut a, 228); // __NR_clock_gettime
        a.finish()
    }

    const L_TV: usize = 0;
    const L_RETRY: usize = 1;
    const L_TAIL: usize = 2;
    const L_RET0: usize = 3;
    const L_FB_GV: usize = 4;

    pub fn emit_gettimeofday(off: u32) -> Vec<u8> {
        let mut a = Asm::new();
        lea_data_base(&mut a, off);
        a.b(&[0x48, 0x85, 0xFF]); // test rdi,rdi
        a.jcc(0x75, L_TV); //     jne L_TV
        // rdi == NULL: skip the tv store, do the tz tail.
        a.b(&[0xEB, 0x00]); //     jmp L_TAIL (patched below)
        let tail_jmp_at = a.bytes.len();
        a.label(L_TV);
        seqlock_read(&mut a, L_RETRY);
        interpolate(&mut a, L_FB_GV);
        a.b(&[0x49, 0x03, 0x43, 0x18]); // add rax,[r11+24]  + epoch ns
        a.b(&[0xB9, 0x00, 0xCA, 0x9A, 0x3B]); // mov ecx,1000000000
        a.b(&[0x31, 0xD2]); //     xor edx,edx
        a.b(&[0x48, 0xF7, 0xF1]); // div rcx          sec / rem-ns
        a.b(&[0x48, 0x89, 0x07]); // mov [rdi],rax    tv_sec
        a.b(&[0x48, 0x89, 0xD0]); // mov rax,rdx
        a.b(&[0x31, 0xD2]); //     xor edx,edx
        a.b(&[0xB9, 0xE8, 0x03, 0x00, 0x00]); // mov ecx,1000
        a.b(&[0x48, 0xF7, 0xF1]); // div rcx          usec
        a.b(&[0x48, 0x89, 0x47, 0x08]); // mov [rdi+8],rax tv_usec
        let tail_target = a.bytes.len();
        let rel = (tail_target as i64 - tail_jmp_at as i64) as i8;
        a.bytes[tail_jmp_at - 1] = rel as u8;
        a.label(L_TAIL);
        a.b(&[0x48, 0x85, 0xF6]); // test rsi,rsi
        a.jcc(0x74, L_RET0); //    je L_RET0
        a.b(&[0x48, 0xC7, 0x06, 0x00, 0x00, 0x00, 0x00]); // mov qword [rsi],0
        a.b(&[0x48, 0xC7, 0x46, 0x08, 0x00, 0x00, 0x00, 0x00]); // mov qword [rsi+8],0
        a.label(L_RET0);
        a.b(&[0x31, 0xC0]); //     xor eax,eax
        a.b(&[0xC3]); //     ret
        a.label(L_FB_GV);
        syscall_fallback(&mut a, 96); // __NR_gettimeofday
        a.finish()
    }

    const L_OK: usize = 0;
    const L_RET0G: usize = 1;

    pub fn emit_clock_getres(off: u32) -> Vec<u8> {
        let mut a = Asm::new();
        lea_data_base(&mut a, off);
        for clk in [0u8, 1, 4, 7, 11] {
            if clk == 0 {
                a.b(&[0x48, 0x85, 0xFF]); // test rdi,rdi
                a.jcc(0x74, L_OK);
            } else {
                a.b(&[0x48, 0x83, 0xFF, clk]); // cmp rdi,clk
                a.jcc(0x74, L_OK);
            }
        }
        a.b(&[0xB8, 0xDA, 0xFF, 0xFF, 0xFF]); // mov eax,-38
        a.b(&[0xC3]); //     ret
        a.label(L_OK);
        a.b(&[0x48, 0x85, 0xF6]); // test rsi,rsi
        a.jcc(0x74, L_RET0G); //    je L_RET0G
        a.b(&[0x48, 0xC7, 0x06, 0x00, 0x00, 0x00, 0x00]); // mov qword [rsi],0
        a.b(&[0x41, 0x8B, 0x43, 0x30]); // mov eax,[r11+48] res_ns
        a.b(&[0x48, 0x89, 0x46, 0x08]); // mov [rsi+8],rax
        a.label(L_RET0G);
        a.b(&[0x31, 0xC0]); //     xor eax,eax
        a.b(&[0xC3]); //     ret
        a.finish()
    }
}

// ============================================================================
// ELF construction
// ============================================================================

/// SysV ELF hash (DT_HASH chains).
fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    for &b in name {
        h = (h << 4).wrapping_add(b as u32);
        let g = h & 0xF000_0000;
        if g != 0 {
            h ^= g >> 24;
        }
        h &= !g;
    }
    h
}

/// Build the code page: ELF header + phdrs + dynamic + DT_HASH + dynsym
/// + dynstr + the three functions.
fn build_code_page() -> [u8; 4096] {
    let mut page = [0u8; 4096];

    // ---- function bodies (fixed offsets) ----
    const F_CLOCK_GETTIME: u32 = 0x800;
    const F_GETTIMEOFDAY: u32 = 0x920;
    const F_CLOCK_GETRES: u32 = 0x9C0;
    #[cfg(not(feature = "x86_64"))]
    {
        let f1 = rv::emit_clock_gettime(F_CLOCK_GETTIME);
        let f2 = rv::emit_gettimeofday(F_GETTIMEOFDAY);
        let f3 = rv::emit_clock_getres(F_CLOCK_GETRES);
        let put = |page: &mut [u8; 4096], off: u32, words: &[u32]| {
            for (i, w) in words.iter().enumerate() {
                let p = off as usize + i * 4;
                page[p..p + 4].copy_from_slice(&w.to_le_bytes());
            }
        };
        put(&mut page, F_CLOCK_GETTIME, &f1);
        put(&mut page, F_GETTIMEOFDAY, &f2);
        put(&mut page, F_CLOCK_GETRES, &f3);
    }
    #[cfg(feature = "x86_64")]
    {
        let f1 = x86::emit_clock_gettime(F_CLOCK_GETTIME);
        let f2 = x86::emit_gettimeofday(F_GETTIMEOFDAY);
        let f3 = x86::emit_clock_getres(F_CLOCK_GETRES);
        let putb = |page: &mut [u8; 4096], off: u32, bytes: &[u8]| {
            let p = off as usize;
            page[p..p + bytes.len()].copy_from_slice(bytes);
        };
        putb(&mut page, F_CLOCK_GETTIME, &f1);
        putb(&mut page, F_GETTIMEOFDAY, &f2);
        putb(&mut page, F_CLOCK_GETRES, &f3);
    }

    // ---- dynstr @ 0x240 ----
    const STRTAB_OFF: usize = 0x240;
    // x86_64: canonical names RESTORED (vDSO re-arm, 2026-11-15). The
    // inert-name export (a6ee2acd5) was the deliberate correctness
    // trade of the live fast path for LTP clock_gettime04: the old
    // publication carried the TSC_CPU_OFF spread between publisher and
    // reader, and the residual µs-scale bidirectional skew made one of
    // the two adjacent-pair directions read negative (observed −4582 ns
    // with the fast path live; the syscall track's per-CPU corrections
    // + ratchet are not reproducible by a raw-TSC interpolation). With
    // the unified track (x86_track above) the vDSO and the syscall
    // compute bit-identical values from the same page words, so the
    // strict adjacent-pair requirement holds structurally and the
    // names come back — glibc and LTP's parser take the fast path
    // again (the 21.3M clock_gettime syscalls per OH boot, ~6.6% of
    // the box, move back to userspace).
    #[cfg(feature = "x86_64")]
    const NAMES: [&str; 3] = [
        "__vdso_clock_gettime",
        "__vdso_gettimeofday",
        "__vdso_clock_getres",
    ];
    #[cfg(not(feature = "x86_64"))]
    const NAMES: [&str; 3] = [
        "__vdso_clock_gettime",
        "__vdso_gettimeofday",
        "__vdso_clock_getres",
    ];
    let mut name_offs = [0usize; 3];
    let mut strtab_len = 1usize; // leading NUL (null symbol name)
    // rwlock-livelock (Go vdso crash): the version strings live in the
    // same strtab — vda_name offsets into it.
    let mut vda_soname_off = 0usize;
    let mut vda_linux26_off = 0usize;
    {
        page[STRTAB_OFF] = 0;
        let mut p = STRTAB_OFF + 1;
        for (i, n) in NAMES.iter().enumerate() {
            name_offs[i] = p - STRTAB_OFF;
            for &b in n.as_bytes() {
                page[p] = b;
                p += 1;
            }
            page[p] = 0;
            p += 1;
        }
        vda_soname_off = p - STRTAB_OFF;
        for &b in b"linux-vdso.so.1" {
            page[p] = b;
            p += 1;
        }
        page[p] = 0;
        p += 1;
        vda_linux26_off = p - STRTAB_OFF;
        for &b in b"LINUX_2.6" {
            page[p] = b;
            p += 1;
        }
        page[p] = 0;
        p += 1;
        strtab_len = p - STRTAB_OFF;
    }

    // ---- SHT_GNU_versym @ 0x2A0: null sym -> 0, the 3 funcs -> ndx 2 ----
    // (LINUX_2.6, the only symbol version; mirrors the reference vDSO's
    // version-scripted dynsym.)
    const VERSYM_OFF: usize = 0x2A0;
    page[VERSYM_OFF..VERSYM_OFF + 2].copy_from_slice(&0u16.to_le_bytes());
    for i in 0..3 {
        let p = VERSYM_OFF + (i + 1) * 2;
        page[p..p + 2].copy_from_slice(&2u16.to_le_bytes());
    }

    // ---- SHT_GNU_verdef @ 0x2C0 (Go vdso crash fix, 2026-11-14) ----
    // Without DT_VERDEF, Go's runtime.vdsoFindVersion walks a NULL
    // verdef pointer and dies at its first clock read (snapd on the
    // ub2404 image: SEGV at vdsoFindVersion+0x33, cr2=0x2 — the
    // vd_flags load off def==nil). glibc is fine either way (an absent
    // DT_VERSYM makes check_match accept the symbol unversioned), but
    // Go REQUIRES the section to exist. Two entries, mirroring Linux
    // (arch/x86/entry/vdso): ndx 1 = BASE soname, ndx 2 = LINUX_2.6 —
    // the version vdsoFindVersion matches for its symbol lookups.
    const VERDEF_OFF: usize = 0x2C0;
    let h_linux26 = elf_hash(b"LINUX_2.6");
    let h_soname = elf_hash(b"linux-vdso.so.1");
    let mut put_vd = |page: &mut [u8; 4096], at: usize, ver: u16, flags: u16, ndx: u16, cnt: u16, hash: u32, aux: u32, next: u32, name: u32| {
        page[at..at + 2].copy_from_slice(&ver.to_le_bytes());
        page[at + 2..at + 4].copy_from_slice(&flags.to_le_bytes());
        page[at + 4..at + 6].copy_from_slice(&ndx.to_le_bytes());
        page[at + 6..at + 8].copy_from_slice(&cnt.to_le_bytes());
        page[at + 8..at + 12].copy_from_slice(&hash.to_le_bytes());
        page[at + 12..at + 16].copy_from_slice(&aux.to_le_bytes());
        page[at + 16..at + 20].copy_from_slice(&next.to_le_bytes());
        let vd_aux_at = at + aux as usize;
        page[vd_aux_at..vd_aux_at + 4].copy_from_slice(&name.to_le_bytes());
        page[vd_aux_at + 4..vd_aux_at + 8].copy_from_slice(&0u32.to_le_bytes());
    };
    // Entry 1 @ +0: BASE soname; aux (Verdaux) at +20; next entry at +28.
    put_vd(
        &mut page,
        VERDEF_OFF,
        1,    // vd_version
        1,    // vd_flags = VER_FLG_BASE
        1,    // vd_ndx
        1,    // vd_cnt
        h_soname,
        20,   // vd_aux: Verdaux directly after this Verdef
        28,   // vd_next: entry2 follows aux (20 + 8)
        vda_soname_off as u32,
    );
    // Entry 2 @ +28: LINUX_2.6 (the matchable version), last in chain.
    put_vd(
        &mut page,
        VERDEF_OFF + 28,
        1, // vd_version
        0, // vd_flags: no BASE — vdsoFindVersion matches this one
        2, // vd_ndx (what DT_VERSYM words above reference)
        1, // vd_cnt
        h_linux26,
        20, // vd_aux
        0,  // vd_next: end of chain
        vda_linux26_off as u32,
    );

    // ---- dynsym @ 0x1C0: null + 3 STT_GLOBAL FUNC syms (24B each) ----
    const SYMTAB_OFF: usize = 0x1C0;
    let sym_values = [F_CLOCK_GETTIME, F_GETTIMEOFDAY, F_CLOCK_GETRES];
    for i in 0..3 {
        let p = SYMTAB_OFF + (i + 1) * 24;
        page[p..p + 4].copy_from_slice(&(name_offs[i] as u32).to_le_bytes());
        page[p + 4] = 0x12; // (STB_GLOBAL << 4) | STT_FUNC
        page[p + 6..p + 8].copy_from_slice(&1u16.to_le_bytes()); // st_shndx
        page[p + 8..p + 16].copy_from_slice(&(sym_values[i] as u64).to_le_bytes());
        // st_size 0 (informational)
    }

    // ---- DT_HASH @ 0x140: nbucket=2, nchain=4, bucket[2], chain[4] ----
    // TERMINATOR IS 0, never 0xFFFFFFFF (106th fix): SysV hash lookups
    // walk `for (i = bucket[h % nbucket]; i; i = chain[i])` — 0 (STN_UNDEF)
    // is the empty-bucket and end-of-chain marker (musl ldso and glibc
    // both). The first cut used u32::MAX sentinels and pid 1 segfaulted
    // at its first vdso lookup: chain 0xFFFFFFFF * sizeof(Elf64_Sym)=24
    // = 0x17_FFFF_FFE8 past the symtab — the exact CR2 delta decoded
    // from the USEGV-FOR dump (ripbytes were musl's hash loop). The
    // u32::MAX convention had never been exercised: the riscv64 mapping
    // it was written for stayed disabled.
    const HASH_OFF: usize = 0x180;
    page[HASH_OFF..HASH_OFF + 4].copy_from_slice(&2u32.to_le_bytes());
    page[HASH_OFF + 4..HASH_OFF + 8].copy_from_slice(&4u32.to_le_bytes());
    // buckets and chains stay ZERO-initialized (0 = empty/end).
    for i in 0..3 {
        let b = (elf_hash(NAMES[i].as_bytes()) % 2) as usize;
        let bucket = u32::from_le_bytes(
            page[HASH_OFF + 8 + b * 4..HASH_OFF + 12 + b * 4].try_into().unwrap(),
        );
        if bucket == 0 {
            page[HASH_OFF + 8 + b * 4..HASH_OFF + 12 + b * 4]
                .copy_from_slice(&((i + 1) as u32).to_le_bytes());
        } else {
            let mut cur = bucket as usize;
            loop {
                let next = u32::from_le_bytes(
                    page[HASH_OFF + 16 + cur * 4..HASH_OFF + 20 + cur * 4].try_into().unwrap(),
                );
                if next == 0 {
                    page[HASH_OFF + 16 + cur * 4..HASH_OFF + 20 + cur * 4]
                        .copy_from_slice(&((i + 1) as u32).to_le_bytes());
                    break;
                }
                cur = next as usize;
            }
        }
    }

    // ---- PT_DYNAMIC @ 0xC0 (9 entries + NULL × 16B = 160B) ----
    // 0xC0+160 = 0x160, clear of HASH @ 0x180 (the 3 added version
    // tags pushed the old 96-byte table into the hash table's slot).
    const DYN_OFF: usize = 0xC0;
    // DT_STRTAB/DT_SYMTAB values were SWAPPED until 2026-11-14
    // (arena-mmap lane): DT_SYMTAB pointed at the string table, so
    // every consumer that resolves symbols through the dynamic table
    // (musl __vdsosym — clock_gettime/gettimeofday fast paths) parsed
    // string bytes as Elf64_Sym entries, matched nothing, and silently
    // fell back to the real syscalls. The clock_gettime fallback turned
    // the FFRT arena pattern's user-mode vDSO store (SEGV → handler
    // installs the page → retry succeeds, reference-kernel behavior)
    // into a plain syscall EFAULT instead — one root of the OH mmi
    // service death family (rip inside the libc time path storing to a
    // PROT_NONE arena page).
    let dyn_entries: [(u64, u64); 10] = [
        (4, HASH_OFF as u64),   // DT_HASH
        (5, STRTAB_OFF as u64), // DT_STRTAB
        (6, SYMTAB_OFF as u64), // DT_SYMTAB
        (10, strtab_len as u64), // DT_STRSZ
        (11, 24),               // DT_SYMENT
        // Version tags (Go vdso crash fix): Go's runtime.vdsoFindVersion
        // dereferences DT_VERDEF unconditionally — a missing section is a
        // nil pointer and every Go binary dies at its first clock read
        // (snapd: SEGV at vdsoFindVersion+0x33, cr2=0x2). glibc is
        // indifferent (unversioned symbols are accepted when DT_VERSYM
        // is absent; with it present the LINUX_2.6 match is exact).
        // Tag values (elf.h): VERDEF 0x6ffffffc, VERDEFNUM 0x6ffffffd,
        // VERSYM 0x6ffffff0. Boot H caught the first cut using 0x6ffffffe
        // (DT_VERNEED!) for VERSYM: ld.so parses the vDSO's dynamic table
        // during startup dependency processing, read the versym array as
        // a Verneed with vn_version garbage and refused to load init
        // ("unsupported version 0 of Verneed record" -> poweroff).
        (0x6ffffffc, VERDEF_OFF as u64),   // DT_VERDEF
        (0x6ffffffd, 2),                   // DT_VERDEFNUM
        (0x6ffffff0, VERSYM_OFF as u64),   // DT_VERSYM
        (0, 0),                            // DT_NULL
        (0, 0),                            // DT_NULL (padding keeps 160B)
    ];
    for (i, (tag, val)) in dyn_entries.iter().enumerate() {
        let p = DYN_OFF + i * 16;
        page[p..p + 8].copy_from_slice(&tag.to_le_bytes());
        page[p + 8..p + 16].copy_from_slice(&val.to_le_bytes());
    }

    // ---- program headers @ 0x40 (Elf64_Phdr = 56 bytes each) ----
    const PHDR_OFF: usize = 0x40;
    let mut put_ph = |page: &mut [u8; 4096], p: usize, t: u32, fl: u32, o: u64, v: u64, fs: u64, ms: u64, al: u64| {
        page[p..p + 4].copy_from_slice(&t.to_le_bytes());
        page[p + 4..p + 8].copy_from_slice(&fl.to_le_bytes());
        page[p + 8..p + 16].copy_from_slice(&o.to_le_bytes());
        page[p + 16..p + 24].copy_from_slice(&v.to_le_bytes());
        page[p + 24..p + 32].copy_from_slice(&v.to_le_bytes()); // paddr = vaddr
        page[p + 32..p + 40].copy_from_slice(&fs.to_le_bytes());
        page[p + 40..p + 48].copy_from_slice(&ms.to_le_bytes());
        page[p + 48..p + 56].copy_from_slice(&al.to_le_bytes());
    };
    // PT_LOAD: whole page, R+X, vaddr 0 (load bias = AT_SYSINFO_EHDR).
    put_ph(&mut page, PHDR_OFF, 1, 5, 0, 0, 4096, 4096, 4096);
    // PT_DYNAMIC: R, at DYN_OFF.
    put_ph(
        &mut page,
        PHDR_OFF + 56,
        2,
        4,
        DYN_OFF as u64,
        DYN_OFF as u64,
        160,
        160,
        8,
    );

    // ---- ELF64 header ----
    {
        let e = &mut page[0..64];
        e[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
        e[4] = 2; // ELFCLASS64
        e[5] = 1; // ELFDATA2LSB
        e[6] = 1; // EV_CURRENT
        e[7] = 0; // ELFOSABI_NONE
        e[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        // e_machine must match the target: loaders sanity-check it against
        // their own arch before trusting the vDSO image. Mirrors
        // fs::elf::Elf64Ehdr::check_machine.
        #[cfg(feature = "aarch64")]
        let e_machine: u16 = crate::fs::elf::ElfMachine::EM_AARCH64 as u16;
        #[cfg(feature = "riscv64")]
        let e_machine: u16 = crate::fs::elf::ElfMachine::EM_RISCV as u16;
        #[cfg(feature = "x86_64")]
        let e_machine: u16 = crate::fs::elf::ElfMachine::EM_X86_64 as u16;
        e[18..20].copy_from_slice(&e_machine.to_le_bytes());
        e[20..24].copy_from_slice(&1u32.to_le_bytes()); // version
        e[24..32].copy_from_slice(&(F_CLOCK_GETTIME as u64).to_le_bytes()); // entry
        e[32..40].copy_from_slice(&64u64.to_le_bytes()); // phoff
        e[40..48].copy_from_slice(&0u64.to_le_bytes()); // shoff
        // e_flags 0 is honest on all three targets: riscv 0 = base ISA with
        // soft-float conventions (the emitted code is integer-only, so no
        // float-ABI byte matters), and aarch64/x86_64 define no e_flags
        // bits at all.
        e[48..52].copy_from_slice(&0u32.to_le_bytes()); // flags
        e[52..54].copy_from_slice(&64u16.to_le_bytes()); // ehsize
        e[54..56].copy_from_slice(&56u16.to_le_bytes()); // phentsize
        e[56..58].copy_from_slice(&2u16.to_le_bytes()); // phnum
        e[58..60].copy_from_slice(&64u16.to_le_bytes()); // shentsize
        e[60..62].copy_from_slice(&0u16.to_le_bytes()); // shnum
        e[62..64].copy_from_slice(&0u16.to_le_bytes()); // shstrndx
    }

    page
}

// ============================================================================
// Init
// ============================================================================

/// Build the vDSO ELF code page and prime the data page. Called once
/// during boot (single-threaded) before the first execve.
pub fn vdso_init() {
    // Boot-time single-threaded init: the code-page prime is the
    // audited edge's INV-MM-VDSO-4 init arm (the page is only read
    // afterwards — user mappings are R+X), and the data-page writes are
    // the seqlock-guarded tick publishes below.
    crate::mm::edges::vdso_code_page_prime(&build_code_page());
    // Prime the snapshot so pre-first-tick readers see sane values.
    vdso_data_tick();
}
