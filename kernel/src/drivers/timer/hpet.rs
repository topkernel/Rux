//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 HPET clocksource — exact wall-time tracking under QEMU TCG.
//!
//! X86-TIMEBASE: TCG's `rdtsc` is derived from the raw HOST TSC
//! (`cpu_get_ticks()` in QEMU's system/cpu-timers.c), while every
//! device timer — PIT, LAPIC timer, and the HPET main counter — runs on
//! QEMU_CLOCK_VIRTUAL, which tracks host CLOCK_MONOTONIC. On
//! WSL2/Hyper-V those two host clock domains drift against each other
//! by percent level under load (measured: guest mono 3-4% fast over
//! 60 s with a boot-time TSC-vs-PIT calibration), so a calibrated TSC
//! can never hold the kernel clock near wall time on this platform.
//!
//! The HPET main counter IS the virtual clock (`hpet_get_ticks()` in
//! hw/timer/hpet.c = ns_to_ticks(QEMU_CLOCK_VIRTUAL)), so deriving
//! `read_time()` from it makes CLOCK_MONOTONIC exact by construction:
//! sleeps expire on the same clock that advances the counter, and the
//! host observes guest seconds equal to wall seconds.
//!
//! The TSC stays in use for short busy delays (`apic::delay_ms`), where
//! percent-level rate drift is irrelevant.
//!
//! QEMU facts used here (v8.2, q35 default config):
//! - base 0xFED00000, 1 KB register block, inside the identity-mapped
//!   uncached PCI MMIO hole installed by `setup_device_mappings`;
//! - counter period 10 ns (HPET_PERIOD = 10,000,000 fs) → 100 MHz tick;
//! - 32-bit accesses only (memory region min_access_size 4), so the
//!   64-bit counter is read as two halves with a wraparound re-read;
//! - the counter is frozen at its latched value (0 after reset) until
//!   GEN_CFG.ENABLE_CNF (bit 0) is set; enabling it makes the counter
//!   start at the latched value and track virtual time;
//! - GEN_CFG.LEGACY_RT_CNF (bit 1) must stay CLEAR so the PIT (IRQ0
//!   fallback tick + calibration window) keeps working.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicU64, Ordering};

use crate::config::TIMER_CLOCK_FREQ_HZ;

/// Fixed q35 HPET base (fallback when no ACPI HPET table is found).
const HPET_FIXED_BASE: usize = 0xFED0_0000;

// Register offsets within the HPET block.
const HPET_ID: usize = 0x000; // capabilities (low) / PERIOD fs (high)
const HPET_CFG: usize = 0x010; // general configuration
const HPET_CNTR_LO: usize = 0x0F0; // main counter, low 32 bits
const HPET_CNTR_HI: usize = 0x0F4; // main counter, high 32 bits

/// CAP bits: COUNT_SIZE_CAP (bit 15) — 64-bit main counter supported.
const ID_COUNT_SIZE_CAP: u32 = 1 << 15;
/// CFG bit 0: ENABLE_CNF — main counter runs.
const CFG_ENABLE: u32 = 1;

/// MMIO base (identity-mapped VA) once initialized; 0 = not present.
static BASE: AtomicU64 = AtomicU64::new(0);
/// Timekeeper statics: each value is stored beside its bitwise
/// complement and every read cross-checks the pair. All of them are
/// written once by `init`, with interrupts off and no secondary CPU
/// online, so an inconsistent pair is a wild write into the kernel
/// image. The read path reports it and stops; it does not patch the
/// value back.
#[repr(C, align(4096))]
struct WildGuardCluster {
    base_locked: AtomicU64,
    base_locked_inv: AtomicU64,
    div: AtomicU64,
    div_inv: AtomicU64,
    boot_offset: AtomicU64,
    boot_offset_inv: AtomicU64,
    _pad: [u64; 506],
}
static GUARD: WildGuardCluster = WildGuardCluster {
    base_locked: AtomicU64::new(0),
    base_locked_inv: AtomicU64::new(u64::MAX),
    div: AtomicU64::new(0),
    div_inv: AtomicU64::new(u64::MAX),
    boot_offset: AtomicU64::new(0),
    boot_offset_inv: AtomicU64::new(u64::MAX),
    _pad: [0; 512 - 6],
};

/// The value BASE held at successful init. The HPET is a FIXED MMIO
/// block — this value can never legitimately change after init. b77
/// capture: a wild kernel write changed BASE 0xffff8900fed00000 →
/// 0xffff89004ed00000 mid-boot (one byte of the physical address); every
/// subsequent clock read dereferenced an unmapped physmap address and
/// the whole boot graph froze (all tasks crawling, serial silent).
/// wt1: BASE and BASE_LOCKED taken together in one smash — see the
/// GUARD cluster doc above (wildwrite-hunt attribution trap).
#[allow(non_snake_case)]
fn BASE_LOCKED() -> &'static AtomicU64 {
    &GUARD.base_locked
}
/// Redundant encoding of BASE_LOCKED (bitwise complement) — see GUARD.
#[allow(non_snake_case)]
fn BASE_LOCKED_INV() -> &'static AtomicU64 {
    &GUARD.base_locked_inv
}
/// HPET ticks per nominal-domain tick (CLOCK_FREQ units). QEMU: 100 MHz
/// HPET / 10 MHz nominal = 10. 0 until `init` validated the period.
#[allow(non_snake_case)]
fn DIV() -> &'static AtomicU64 {
    &GUARD.div
}
/// Redundant encoding of DIV (bitwise complement).
#[allow(non_snake_case)]
fn DIV_INV() -> &'static AtomicU64 {
    &GUARD.div_inv
}
/// Value added to the HPET-derived reading so switching the timebase
/// onto it cannot move the clock backward (same discipline as the TSC
/// switch in x86_64.rs).
#[allow(non_snake_case)]
fn BOOT_OFFSET() -> &'static AtomicU64 {
    &GUARD.boot_offset
}
/// Redundant encoding of BOOT_OFFSET (bitwise complement).
#[allow(non_snake_case)]
fn BOOT_OFFSET_INV() -> &'static AtomicU64 {
    &GUARD.boot_offset_inv
}
/// A timekeeper pair that does not match: report both halves and stop.
/// The clock read path may run with the TIMERS lock held (R34
/// discipline: direct console only, never printk).
fn bug_guard(what: &[u8], value: u64, complement: u64) -> ! {
    use core::fmt::Write;
    let mut w = crate::debug::backtrace::ConsoleWriter::new();
    let _ = write!(
        w,
        "BUG: hpet timekeeper static corrupted: {} value={:#x} complement={:#x}\n",
        core::str::from_utf8(what).unwrap_or("?"),
        value,
        complement
    );
    crate::bug!()
}

/// The MMIO base to read, cross-checked against its complement copy.
#[inline]
fn validated_read_base() -> usize {
    let locked = BASE_LOCKED().load(Ordering::Acquire);
    let inv = BASE_LOCKED_INV().load(Ordering::Acquire);
    if locked == 0 || locked != !inv {
        bug_guard(b"base", locked, inv);
    }
    locked as usize
}

/// True once the HPET is the active timekeeper.
#[inline]
pub fn ready() -> bool {
    BASE.load(Ordering::Acquire) != 0
}

/// 32-bit MMIO read at `base + off`.
///
/// SAFETY (caller): `base` must be an initialized, mapped HPET block.
#[inline]
fn r32(base: usize, off: usize) -> u32 {
    // INV-MMIO-1: the HPET register file is mapped at the fixed alias
    // this module computes (see init); single u32 inside that mapping.
    crate::safety::mmio::MmioRegion::new(base + off, 4).read_u32(0)
}

/// 32-bit MMIO write at `base + off`.
///
/// SAFETY (caller): `base` must be an initialized, mapped HPET block.
#[inline]
fn w32(base: usize, off: usize, v: u32) {
    crate::safety::mmio::MmioRegion::new(base + off, 4).write_u32(0, v)
}

/// Read the 64-bit main counter (two 32-bit halves).  The HPET-spec
/// discipline compares the HIGH halves around the low-half read: at
/// 100 MHz the low 32 bits advance between any two MMIO reads (so
/// comparing low halves would loop forever), while the high half
/// changes once every 2^32 / 1e8 s ~= 42.9 s.
///
/// The counter is 64-bit on QEMU (COUNT_SIZE_CAP) and at 100 MHz wraps
/// after ~5.8 kyr, so u64 arithmetic needs no wrap handling.
#[inline]
pub fn read_counter() -> u64 {
    // The read address comes from the validated locked pair; BASE is
    // only the ready flag.
    let base = validated_read_base();
    loop {
        // SAFETY: validated_read_base returned a validated, mapped block.
        let hi1 =  r32(base, HPET_CNTR_HI)  as u64;
        let lo =  r32(base, HPET_CNTR_LO)  as u64;
        let hi2 =  r32(base, HPET_CNTR_HI)  as u64;
        if hi1 == hi2 {
            return (hi1 << 32) | lo;
        }
    }
}

/// Current time in the nominal CLOCK_FREQ domain (HPET-based). The
/// three timekeeper statics (base, divisor, boot offset) are
/// cross-checked against their complement copies; a mismatch is
/// reported and stops the kernel.
#[inline]
pub fn read_time_nominal() -> u64 {
    let div = DIV().load(Ordering::Acquire);
    let div_inv = DIV_INV().load(Ordering::Acquire);
    if div == 0 || div != !div_inv {
        bug_guard(b"div", div, div_inv);
    }
    let offset = BOOT_OFFSET().load(Ordering::Acquire);
    let offset_inv = BOOT_OFFSET_INV().load(Ordering::Acquire);
    if offset != !offset_inv {
        bug_guard(b"boot offset", offset, offset_inv);
    }
    read_counter() / div + offset
}

/// Discover, enable, and verify the HPET.  Idempotent; returns true when
/// the HPET became (or already was) the active timekeeper.
///
/// Runs with interrupts disabled on the BSP before any secondary CPU is
/// online (called from main.rs right after the device mappings exist),
/// so the BASE/DIV/BOOT_OFFSET publication order needs no locking.
pub fn init() -> bool {
    if ready() {
        return true;
    }
    // Debugging gate (dfx discipline): "nohpet" keeps the calibrated-TSC
    // timebase so clocksource behavior can be A/B compared.
    if crate::cmdline::get_param("nohpet").is_some() {
        return false;
    }

    // ACPI HPET table: header (36 bytes) + timer block ID (8) + generic
    // address structure (12, address u64 at +8) + counter/flags.  Fall
    // back to the fixed q35 base when the table is missing.
    let base = crate::drivers::intc::apic::find_hpet_base().unwrap_or(HPET_FIXED_BASE);
    if base == 0 || base & 0xFFF != 0 {
        return false;
    }
    // Runtime counter reads happen from timer-interrupt context under
    // USER CR3s — route them through the kernel-half device alias (Linux
    // fixmap discipline), never through a low identity VA. The alias
    // window [0xb0000000, 4GB) covers q35's fixed HPET base; an ACPI
    // table outside it gets one explicit alias page.
    let alias_va = {
        use crate::arch::mm::memory_layout::{
            device_alias, DEVICE_ALIAS_PHYS_BASE,
        };
        let in_window = (base as u64) >= DEVICE_ALIAS_PHYS_BASE as u64
            && (base as u64) < 0x1_0000_0000;
        if !in_window {
            let flags = crate::arch::mm::pagetable::PageTableEntry::P
                | crate::arch::mm::pagetable::PageTableEntry::RW
                | crate::arch::mm::pagetable::PageTableEntry::ACCESSED
                | crate::arch::mm::pagetable::PageTableEntry::DIRTY
                | crate::arch::mm::pagetable::PageTableEntry::IO;
            // Mapping one uncached alias page for the HPET block in the
            // kernel half (reserved firmware region, never RAM) — the
            // map walker is a safe fn since round 1.
            {
                let va = 0xffff_8a00_0000_0000u64 + (base as u64 & 0xF_FFFF_F000);
                crate::arch::mm::mmu_init::map_kernel_region(
                    va,
                    base as u64 & !0xFFFu64,
                    0x1000,
                    flags,
                );
                va
            }
        } else {
            device_alias(base as u64)
        }
    };
    let base = alias_va as usize;

    // Validate the block: vendor ID nonzero, 64-bit counter capability,
    // period within the HPET spec bound (<= 100 ns) and an integer
    // multiple of the nominal 10 MHz domain.
    // SAFETY: base validated above.
    let id =  r32(base, HPET_ID) ;
    if id >> 16 == 0 || id & ID_COUNT_SIZE_CAP == 0 {
        return false;
    }
    let period_fs =  r32(base, HPET_ID + 4)  as u64;
    // 1 fs .. 100 ns; zero or huge periods mean no HPET / broken model.
    if period_fs == 0 || period_fs > 100_000_000 {
        return false;
    }
    let hpet_hz = 1_000_000_000_000_000 / period_fs;
    if hpet_hz < TIMER_CLOCK_FREQ_HZ || hpet_hz % TIMER_CLOCK_FREQ_HZ != 0 {
        // Nominal-domain conversion would not be exact (real HW with a
        // non-decade period): keep the calibrated-TSC timebase instead.
        return false;
    }
    let div = hpet_hz / TIMER_CLOCK_FREQ_HZ;

    // Enable the main counter (LEGACY stays clear: the PIT must keep
    // ticking for the IRQ0 fallback path and the TSC/LAPIC calibration).
    // SAFETY: base validated above.
    let cfg =  r32(base, HPET_CFG) ;
     w32(base, HPET_CFG, cfg | CFG_ENABLE) ;

    // Verify it actually counts: at >= 10 MHz the counter must advance
    // during a short bounded spin.  Retry with a longer spin before
    // giving up (first MMIO reads after device bring-up can be slow).
    let mut ok = false;
    for spin in [20_000u64, 2_000_000] {
        // SAFETY: base validated above.
        let c0 =  read_counter_raw(base) ;
        for _ in 0..spin {
            core::hint::spin_loop();
        }
        // SAFETY: base validated above.
        let c1 =  read_counter_raw(base) ;
        if c1 > c0 {
            ok = true;
            break;
        }
    }
    if !ok {
        // Disable again — do not leave a half-initialized counter.
        // SAFETY: base validated above.
         w32(base, HPET_CFG, cfg) ;
        return false;
    }

    // Publish: offset first (the pre-HPET clock value at the switch
    // instant), then the base that flips read_time() onto the HPET.
    // Interrupts are off and APs are parked, so this is race-free.
    // The complement copies arm the read-path cross-check.
    let continuity = crate::drivers::timer::x86_64::pre_hpet_time();
    DIV().store(div, Ordering::Release);
    DIV_INV().store(!div, Ordering::Release);
    BOOT_OFFSET().store(continuity, Ordering::Release);
    BOOT_OFFSET_INV().store(!continuity, Ordering::Release);
    BASE.store(base as u64, Ordering::Release);
    BASE_LOCKED().store(base as u64, Ordering::Release);
    BASE_LOCKED_INV().store(!(base as u64), Ordering::Release);
    true
}

/// Calibrate the TSC against the initialized HPET and promote the TSC to
/// timekeeper (sc109: the OH launcher has no vDSO clock_gettime — every
/// call paid a syscall AND an HPET MMIO read, a VM exit under KVM, and
/// the launcher burned its whole 3 s appspawn watchdog in that path).
///
/// KVM's TSC is invariant and vCPU-synchronized; both clocks derive from
/// QEMU's virtual clock, so the only error is measurement skew (~us)
/// across a 20 ms window (≪ 1 ppm). A 1 Hz resync
/// (x86_64::resync_tsc_against_hpet) bounds residual drift.
pub fn calibrate_tsc() -> bool {
    use crate::drivers::timer::x86_64::{promote_tsc_timekeeper, CLOCK_FREQ, TSC_MULSHIFT};
    if !ready() {
        return false;
    }
    // Validated DIV/offset (same discipline as read_time_nominal).
    let (div, offset) = {
        let d = DIV().load(Ordering::Acquire);
        let dinv = DIV_INV().load(Ordering::Acquire);
        let o = BOOT_OFFSET().load(Ordering::Acquire);
        if d == 0 || d != !dinv {
            return false; // not a validated clock — keep the MMIO path
        }
        (d, o)
    };
    // 20 ms calibration window at 100 MHz HPET counts.
    const WINDOW: u64 = 2_000_000;
    let h0 = read_counter();
    let t0 = crate::arch::cpu::read_counter();
    let mut h1 = read_counter();
    while h1.saturating_sub(h0) < WINDOW {
        h1 = read_counter();
    }
    let t1 = crate::arch::cpu::read_counter();
    let dh = h1.saturating_sub(h0);
    let dt = t1.saturating_sub(t0);
    let nom_delta = dh / div;
    if nom_delta < WINDOW / div / 2 || dt == 0 {
        return false;
    }
    let tsc_hz = (dt as u128) * (CLOCK_FREQ as u128) / (nom_delta as u128);
    if tsc_hz == 0 || tsc_hz > 16_000_000_000u128 {
        return false;
    }
    // Nearest rounding, NOT ceil (sc110-114: a ceiled mult at shift 12
    // ran the mapping 4.796% fast — see the TSC_MULSHIFT note in
    // x86_64.rs). u128 math: CLOCK_FREQ << 32 = 4.3e16 fits, but the
    // u128 path keeps the tsc_hz divide exact.
    let mult = ((((CLOCK_FREQ as u128) << TSC_MULSHIFT) + (tsc_hz as u128) / 2)
        / (tsc_hz as u128)) as u64;
    let nominal_at_t1 = h1 / div + offset;
    promote_tsc_timekeeper(mult, t1, nominal_at_t1);
    crate::pr_info!(
        "hpet: TSC timekeeper promoted (tsc {} Hz, mult {}, 20ms window)",
        tsc_hz,
        mult
    );
    true
}

/// One 64-bit counter read against an explicit base (init-time verify).
/// Same high-half discipline as [`read_counter`]; at most one re-read
/// when the 429 s high-half boundary lands mid-read.
///
/// SAFETY (caller): `base` must be a mapped HPET block.
fn read_counter_raw(base: usize) -> u64 {
    
        let hi1 = r32(base, HPET_CNTR_HI) as u64;
        let lo = r32(base, HPET_CNTR_LO) as u64;
        let hi2 = r32(base, HPET_CNTR_HI) as u64;
        if hi1 == hi2 {
            (hi1 << 32) | lo
        } else {
            let hi = r32(base, HPET_CNTR_HI) as u64;
            let lo = r32(base, HPET_CNTR_LO) as u64;
            (hi << 32) | lo
        }
    
}
