//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 Local APIC driver (SMP): ACPI MADT discovery, xAPIC/x2APIC
//! register access, IPI send, and the per-CPU LAPIC timer.
//!
//! ## Mode selection
//!
//! x2APIC is used when CPUID leaf 1 ECX bit 21 reports it; the mode is
//! switched on every CPU by setting IA32_APIC_BASE[10] (EXTD) before any
//! LAPIC register access.  Without x2APIC the MMIO window at 0xFEE00000
//! (identity-mapped by `setup_device_mappings`) is used.
//!
//! ## External interrupts stay on the 8259 (virtual wire)
//!
//! The IOAPIC migration is a separate phase; after this driver enables
//! the local APIC, LVT LINT0 is programmed to ExtINT so the 8259 PIC
//! lines keep flowing through the local APIC.  Every EOI in the trap
//! path must therefore call [`eoi`] in addition to `pic_send_eoi` (a
//! local APIC left in-service wedges all further interrupt delivery).
//!
//! ## Timer
//!
//! Each CPU runs a periodic LAPIC timer at KERNEL_HZ (vector
//! `LOCAL_TIMER_VECTOR`).  The tick rate is calibrated once on the BSP
//! against PIT channel 2 (the speaker-counter one-shot window), which
//! also yields the TSC frequency for the timekeeping driver
//! (`drivers::timer`).
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use crate::arch::cpu::{inb, outb};

// ---------------------------------------------------------------------------
// Register map
// ---------------------------------------------------------------------------

/// IA32_APIC_BASE MSR
const MSR_IA32_APIC_BASE: u32 = 0x1B;
/// APIC global-enable bit (bit 11 of IA32_APIC_BASE)
const APIC_BASE_ENABLE: u64 = 1 << 11;
/// x2APIC mode bit (bit 10 of IA32_APIC_BASE)
const APIC_BASE_X2APIC: u64 = 1 << 10;

// xAPIC MMIO register offsets (from LAPIC_BASE)
const XAPIC_ID: u32 = 0x020;
const XAPIC_SVR: u32 = 0x0F0;
const XAPIC_EOI: u32 = 0x0B0;
const XAPIC_ICR_LO: u32 = 0x300;
const XAPIC_ICR_HI: u32 = 0x310;
const XAPIC_TIMER_LVT: u32 = 0x320;
const XAPIC_TIMER_INIT: u32 = 0x380;
const XAPIC_TIMER_CURR: u32 = 0x390;
const XAPIC_TIMER_DIV: u32 = 0x3E0;
const XAPIC_LVT_LINT0: u32 = 0x350;
/// LVT error entry (xAPIC / x2APIC MSR form) — the reference's APIC_LVTERR.
const XAPIC_LVT_ERROR: u32 = 0x370;
const X2APIC_LVT_ERROR: u32 = 0x83F;
/// The local APIC error vector: the ESR self-report (the reference's
/// ERROR_APIC_VECTOR role). Routed by the 0xE6 stub into
/// esr_error_handler below.
pub const APIC_ERROR_VECTOR: u8 = 0xE6;
const XAPIC_LVT_LINT1: u32 = 0x356;
const XAPIC_TPR: u32 = 0x080;
// xAPIC ISR/IRR bits 255:224 (SP-5 r5 trap: vector 0xE0 lives there)
const XAPIC_ISR7: u32 = 0x170;
const XAPIC_IRR7: u32 = 0x270;

// x2APIC MSR indices
const X2APIC_ID: u32 = 0x802;
const X2APIC_TPR: u32 = 0x808;
const X2APIC_EOI: u32 = 0x80B;
const X2APIC_SVR: u32 = 0x80F;
const X2APIC_ICR: u32 = 0x830;
const X2APIC_TIMER_LVT: u32 = 0x832;
const X2APIC_TIMER_INIT: u32 = 0x838;
const X2APIC_TIMER_CURR: u32 = 0x839;
const X2APIC_TIMER_DIV: u32 = 0x83E;
const X2APIC_LVT_LINT0: u32 = 0x835;
const X2APIC_LVT_LINT1: u32 = 0x836;
// x2APIC ISR/IRR bits 255:224 (SP-5 r5 trap: vector 0xE0 lives there)
const X2APIC_ISR7: u32 = 0x817;
const X2APIC_IRR7: u32 = 0x827;

/// Spurious-interrupt vector (SVR): must match the IDT catch-all.
const SPURIOUS_VECTOR: u32 = 0xFF;

/// LAPIC timer divide configuration: divide by 16 (encoding 0x3).
const TIMER_DIV_16: u64 = 0x3;

/// LVT mask bit.
const LVT_MASKED: u32 = 1 << 16;
/// LVT timer mode bits [18:17]: 1 = periodic.
const LVT_TIMER_PERIODIC: u32 = 1 << 17;
/// LVT delivery mode ExtINT (bits [10:8] = 7) for LINT0 virtual wire.
const LVT_EXTINT: u32 = 0x7 << 8;

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// x2APIC active (per-machine: all CPUs switch together).
pub(crate) static X2APIC: AtomicBool = AtomicBool::new(false);
/// Driver initialized on this CPU (guards MSR writes that would #GP
/// before x2APIC is enabled).
static READY: AtomicBool = AtomicBool::new(false);

/// LAPIC id per kernel CPU number (BSP renumbered to 0).
static CPU_LAPIC_IDS: [AtomicU32; crate::config::MAX_CPUS] =
    [const { AtomicU32::new(u32::MAX) }; crate::config::MAX_CPUS];
/// Number of discovered enabled CPUs (>= 1 after init).
static DISCOVERED_CPUS: AtomicU32 = AtomicU32::new(1);

/// Calibrated LAPIC timer input frequency (Hz, before the divider).
pub static LAPIC_TIMER_FREQ: AtomicU64 = AtomicU64::new(0);

/// RT-R4: per-CPU "the timer LVT/divide are already programmed for
/// one-shot at our vector" — lets timer_arm_oneshot skip the two mode
/// WRMSRs (VM exits) on re-arms, keeping the `now`-read-to-TMICT gap at
/// one exit (see timer_arm_oneshot). Cleared whenever another op
/// reprograms the LVT (periodic start, mask).
static ONESHOT_LVT_LIVE: [core::sync::atomic::AtomicBool; crate::config::MAX_CPUS] =
    [const { core::sync::atomic::AtomicBool::new(false) }; crate::config::MAX_CPUS];

/// Invalidate the per-CPU one-shot-LVT cache (called by the ops that
/// reprogram the LVT away from plain one-shot).
fn ONESHOT_LVT_LIVE_INVALIDATE() {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < crate::config::MAX_CPUS {
        ONESHOT_LVT_LIVE[cpu].store(false, Ordering::Release);
    }
}
/// Calibrated TSC frequency (Hz).
pub static TSC_FREQ: AtomicU64 = AtomicU64::new(0);


/// Acknowledge the highest-priority in-service interrupt on this CPU's
/// local APIC.  No-op until the driver is initialized (an EOI MSR write
/// with x2APIC disabled would #GP).
#[inline]
pub fn eoi() {
    if READY.load(Ordering::Acquire) {
        reg_write(XAPIC_EOI, X2APIC_EOI, 0);
    }
}

/// Is the driver initialized (LAPIC enabled on this CPU)?
#[inline]
pub fn ready() -> bool {
    READY.load(Ordering::Acquire)
}

/// Number of CPUs the MADT listed as enabled (BSP included).
#[inline]
pub fn cpu_count() -> usize {
    DISCOVERED_CPUS.load(Ordering::Acquire) as usize
}

/// LAPIC id of a kernel CPU number.
#[inline]
pub fn lapic_id(cpu: usize) -> u32 {
    if cpu < crate::config::MAX_CPUS {
        CPU_LAPIC_IDS[cpu].load(Ordering::Acquire)
    } else {
        u32::MAX
    }
}

// ---------------------------------------------------------------------------
// IPI
// ---------------------------------------------------------------------------

// ICR delivery commands (fixed physical mode, assert level, edge).
const ICR_INIT: u32 = 0x0500;
const ICR_STARTUP: u32 = 0x0600;
const ICR_LEVEL_ASSERT: u32 = 1 << 14;
/// Delivery mode 100b (SDM Vol 3 10.6.1, ICR bits 10:8): NMI. The
/// target takes it through its IDT NMI vector (2) regardless of IF —
/// the interrupt class the cross-NMI hard-lockup watchdog
/// (debug/hardlockup.rs) exists for: it must interrupt a CPU spinning
/// with IRQs off, which no FIXED IPI (and no REMOTE-BT IRQ_WORK) can.
/// The vector field carries NMI_VECTOR (2); implementations that
/// ignore the vector field for NMI delivery still land on vector 2.
pub const ICR_NMI: u32 = 0x0400;
/// The architectural NMI vector (IDT entry 2).
pub const NMI_VECTOR: u8 = 0x02;

/// Send an NMI (delivery mode 100b) to the CPU whose LAPIC id is
/// `dest`. Physical destination mode, same ICR discipline as
/// `send_ipi` (x2APIC MSR write or MMICR write after delivery-status
/// clears). NOTE: the KVM PV-IPI hypercall has no NMI delivery mode —
/// this path always takes the raw ICR write.
pub fn send_nmi(dest: u32) {
    send_icr(dest, ICR_NMI | NMI_VECTOR as u32);
}

/// Send a fixed-mode IPI with `vector` to the CPU whose LAPIC id is
/// `dest`.  Physical destination mode.
///
/// RT-2X item 4: emits EXACTLY the reference's x2APIC ICR shape for a
/// FIXED unicast — `((dest) << 32) | vector`, no trigger-mode bits
/// (bit 14 is meaningless for FIXED edge delivery; the reference never
/// sets it). When the hypervisor advertises KVM_FEATURE_PV_SEND_IPI
/// the FIXED path takes the paravirt hypercall instead — the same
/// `kvm_send_ipi_mask` replacement the reference kernel logs at boot
/// ("kvm-guest: APIC: send_IPI_mask() replaced") — measured to be the
/// reference's ~10x-cheaper IPI send+delivery leg on this AMD/KVM host
/// (rtbench rt_wakesys / rt_preempt, run/RT-2X.md).
pub fn send_ipi(dest: u32, vector: u8) {
    // RT-2X: the PV hypercall path is opt-in via `ipi=pv` — measured
    // NOT faster than the raw ICR write on this host's KVM (both ride
    // the same exit; rt_wakesys 15.0 vs 13.1 us, run/RT-2X.md), but the
    // knob stays for hosts where PV delivery differs and for A/B.
    // Memoized: one cmdline resolution ever, then a byte load per IPI.
    match KVM_PV_IPI_ARMED.load(Ordering::Acquire) {
        0 => {
            let on = KVM_PV_IPI.load(Ordering::Acquire)
                && crate::cmdline::get_param("ipi").as_deref() == Some("pv");
            KVM_PV_IPI_ARMED.store(if on { 1 } else { 2 }, Ordering::Release);
            if on && kvm_pv_send_ipi(dest, vector) {
                return;
            }
        }
        1 => {
            if kvm_pv_send_ipi(dest, vector) {
                return;
            }
        }
        _ => {}
    }
    let cmd = vector as u32;
    send_icr(dest, cmd);
}

// ---------------------------------------------------------------------------
// KVM paravirt IPI (KVM_FEATURE_PV_SEND_IPI, the reference's
// kvm_send_ipi_mask — RT-2X item 4)
// ---------------------------------------------------------------------------

/// Hypercall number (uapi linux/kvm_para.h; stable since introduction —
/// the host KVM interprets this, and 10 has been KVM_HC_SEND_IPI since
/// the 4.16 merge).
const KVM_HC_SEND_IPI: u64 = 10;
/// CPUID leaf carrying KVM_FEATURE_* bits.
const KVM_CPUID_FEATURES: u32 = 0x4000_0001;
/// Bit 11: PV_SEND_IPI.
const KVM_FEATURE_PV_SEND_IPI: u32 = 1 << 11;

/// PV_SEND_IPI negotiated with the hypervisor (set once at init).
static KVM_PV_IPI: AtomicBool = AtomicBool::new(false);
/// Runtime USE of the PV path (0 = undecided, 1 = on, 2 = off) — the
/// `ipi=pv` cmdline knob, memoized on first send (a per-IPI cmdline
/// scan would cost more than the IPI).
static KVM_PV_IPI_ARMED: AtomicU8 = AtomicU8::new(0);
/// Use VMMCALL (SVM) vs VMCALL (VMX) — chosen by the physical CPU
/// vendor at init (KVM intercepts the one its hardware defines).
static KVM_HC_VMMCALL: AtomicBool = AtomicBool::new(false);

/// Probe CPUID for the KVM signature + PV_SEND_IPI feature bit. Called
/// once from `init()` (BSP context, before any IPI is needed).
pub fn kvm_para_init() {
    // Leaf 0x40000000: max leaf + hypervisor signature. KVM's is
    // "KVMKVMKVM" in ebx/ecx/edx.
    let (max_leaf, b, c, d) = crate::arch::x86_64::cpu::cpuid(0x4000_0000, 0);
    if max_leaf < KVM_CPUID_FEATURES || b != 0x4b4d564b || c != 0x564b4d56 || d != 0x4d {
        return; // not KVM (or ancient): keep the bare ICR path
    }
    // KVM_FEATURE_* bits live in EAX of the features leaf.
    let (feat, _, _, _) = crate::arch::x86_64::cpu::cpuid(KVM_CPUID_FEATURES, 0);
    if feat & KVM_FEATURE_PV_SEND_IPI == 0 {
        return;
    }
    // Hypercall instruction: SVM guests must VMMCALL, VMX guests VMCALL.
    // CPUID leaf 0 vendor is the EBX:EDX:ECX convention — measured on
    // this rig: ebx="Auth"(0x68747541), edx="enti"(0x69746e65),
    // ecx="cAMD"(0x444d4163).
    let (_, vb, vc, vd) = crate::arch::x86_64::cpu::cpuid(0, 0);
    let amd = vb == 0x6874_7541 && vd == 0x6974_6e65 && vc == 0x444d_4163;
    KVM_HC_VMMCALL.store(amd, Ordering::Release);
    KVM_PV_IPI.store(true, Ordering::Release);
}

/// One FIXED unicast through the PV hypercall. Returns false (caller
/// falls back to the ICR write) when not negotiated or the hypervisor
/// refuses. The register convention is the KVM pv hypercall ABI:
/// rax=nr, rbx=a1, rcx=a2, rdx=a3, rsi=a4, return rax (0 on success,
/// negative -KVM_E* on refusal).
fn kvm_pv_send_ipi(dest: u32, vector: u8) -> bool {
    if !KVM_PV_IPI.load(Ordering::Acquire) {
        return false;
    }

    let vmmcall = KVM_HC_VMMCALL.load(Ordering::Acquire);
    // SAFETY: register-only protocol, see hc.
    let ret = hc(KVM_HC_SEND_IPI, 1, 0, dest as u64, vector as u64, vmmcall);
    ret == 0
}

/// Send an INIT-deassert... not needed on anything modern; kept for the
/// classic bring-up sequence shape.  Sends INIT assert.
pub fn send_init(dest: u32) {
    send_icr(dest, ICR_INIT | ICR_LEVEL_ASSERT);
}

/// Send a SIPI: `real_mode_page` is the physical 4K page (vector number)
/// the target starts executing (CS = page, IP = 0).
pub fn send_sipi(dest: u32, real_mode_page: u8) {
    send_icr(dest, ICR_STARTUP | ICR_LEVEL_ASSERT | real_mode_page as u32);
}

/// Raw ICR write, waiting for the delivery-status bit to clear first.
fn send_icr(dest: u32, cmd: u32) {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    if X2APIC.load(Ordering::Acquire) {
        // Delivery status bit is reserved/RAZ in x2APIC: the write is
        // posted; back-to-back MSR writes serialize sufficiently.
        let icr = ((dest as u64) << 32) | cmd as u64;
        // SAFETY: x2APIC ICR write.
        crate::drivers::edges::msr_write(X2APIC_ICR, icr);
    } else {
        // Wait for Delivery Status (bit 12) to clear.
        while reg_read(XAPIC_ICR_LO, X2APIC_ICR) & (1 << 12) != 0 {
            core::hint::spin_loop();
        }
        reg_write(XAPIC_ICR_HI, 0, (dest & 0xFF) << 24);
        reg_write(XAPIC_ICR_LO, 0, cmd);
    }
}

// ---------------------------------------------------------------------------
// Timer
// ---------------------------------------------------------------------------

/// Timer vector owned by this driver (registered in the IDT by the arch
/// trap layer; must stay in sync with trap.rs's `vec::LOCAL_TIMER`).
pub const LOCAL_TIMER_VECTOR: u8 = 0xE0;

/// Arm the periodic LAPIC timer on this CPU at KERNEL_HZ.  Idempotent.
///
/// Returns true when the timer is actually armed. A false return (no
/// calibrated frequency / zero tick count) means this CPU has no LAPIC
/// tick — the caller must keep another tick source alive (PIT IRQ0) or
/// the system boots completely tick-less (X86-CLK: sleeps then hang
/// forever because nothing raises the timer softirq).
pub fn timer_start() -> bool {
    if !READY.load(Ordering::Acquire) {
        return false;
    }
    let freq = LAPIC_TIMER_FREQ.load(Ordering::Acquire);
    if freq == 0 {
        return false; // calibration never ran: keep the timer masked
    }
    // WT4 (vsync-starvation hunt, 2026-10-19): the old expression divided
    // by TIMER_DIVISOR (16) AGAIN — but LAPIC_TIMER_FREQ is the CALIBRATED
    // CCR DECREMENT RATE, already measured with the divide configuration
    // armed (and in x2APIC mode, where this kernel runs, the divide
    // register is ignored entirely). The double division programmed the
    // initial count 16x too small: the periodic tick ran at ~1550 Hz per
    // CPU instead of HZ=100, and every tick raised Timer+Hrtimer softirqs
    // — wakewatch measured 3100 softirq passes/s, si_busy growing from
    // 12% to >90% of both CPUs as the timer wheel and TCP lists grew,
    // until task scheduling starved completely (picks frozen at ~60 s:
    // the compose-content 41.5 s dead stop / 0.5-0.7 s usleep blowouts
    // and the appspawn sleeps-through-socket-events shape).
    let ticks = freq / (crate::config::KERNEL_HZ as u64);
    if ticks == 0 {
        return false;
    }
    reg_write(XAPIC_TIMER_DIV, X2APIC_TIMER_DIV, TIMER_DIV_16 as u32);
    reg_write(XAPIC_TIMER_INIT, X2APIC_TIMER_INIT, ticks as u32);
    let lvt = (LOCAL_TIMER_VECTOR as u32) | LVT_TIMER_PERIODIC;
    reg_write(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT, lvt);
    // RT-R4: the LVT now carries PERIODIC — the one-shot fast arm's
    // cached "LVT already one-shot" state is stale.
    ONESHOT_LVT_LIVE_INVALIDATE();
    timer_event_record(
        crate::arch::cpu_id() as usize,
        TIMER_OP_PERIODIC,
        0,
        ticks as u32,
    );
    true
}

/// Mask the LAPIC timer on this CPU.
pub fn timer_mask() {
    if READY.load(Ordering::Acquire) {
        let lvt = (LOCAL_TIMER_VECTOR as u32) | LVT_TIMER_PERIODIC | LVT_MASKED;
        reg_write(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT, lvt);
        ONESHOT_LVT_LIVE_INVALIDATE();
        timer_event_record(crate::arch::cpu_id() as usize, TIMER_OP_MASK, 0, 0);
    }
}

/// Arm the LAPIC timer on this CPU in ONE-SHOT mode to fire at an
/// absolute nominal-domain deadline (TIMER_CLOCK_FREQ_HZ ticks).
///
/// Perf lane pd (2026-10-31): the periodic-only timer made every
/// high-resolution deadline (nanosleep/clock_nanosleep hres entries)
/// wait for the next 10 ms grid tick — on SMP the sleeper woke at the
/// FIRST of either CPU's ticks (pbench p7_sleep1ms med 1103 µs vs the
/// reference kernel's 16.6 µs, 66x). The riscv64 twin arms
/// min(next grid tick, earliest hres) via SBI set_timer; this is the
/// x86_64 mirror: `set_next_trigger()` computes that deadline and this
/// function programs it. After the switch, EVERY LOCAL_TIMER IRQ must
/// re-arm (`set_next_trigger()` from the tick handler) or this CPU's
/// tick stops entirely — a one-shot LAPIC fires once and stays quiet.
///
/// The deadline is in the read_time() (nominal 10 MHz) domain; the
/// calibrated CCR decrement rate converts it to an initial count. A
/// deadline at or before "now" clamps to the minimum count (fires
/// immediately; the Hrtimer softirq sweep then delivers the expiry).
/// Returns true when armed (APIC ready + calibration ran).
pub fn timer_arm_oneshot(deadline_nominal: u64) -> bool {
    if !READY.load(Ordering::Acquire) {
        return false;
    }
    let freq = LAPIC_TIMER_FREQ.load(Ordering::Acquire);
    if freq == 0 {
        return false; // calibration never ran: caller keeps periodic
    }
    // RT-R4 (R2 residual, fire side): program the MODE registers first,
    // then read `now` as late as possible — the TMICT write STARTS the
    // countdown, so every VM exit between the `now` read and the TMICT
    // write is un-announced dead time the fire pays back as lateness
    // (each x2APIC WRMSR is a VM exit, µs-class under load). The old
    // order (now → DIV write → LVT write → TMICT) started every countdown
    // ~2 exits late on EVERY arm; with the redundant DIV/LVT writes
    // skipped on re-arm (ONESHOT_LVT_LIVE below) the gap is one exit.
    // Divide register: ignored in x2APIC, calibrated-in for xAPIC — write
    // only on the first arm (or after a periodic/mask re-program).
    let cpu = crate::arch::cpu_id() as usize;
    let live = cpu < crate::config::MAX_CPUS
        && ONESHOT_LVT_LIVE[cpu].swap(true, Ordering::AcqRel);
    if !live {
        reg_write(XAPIC_TIMER_DIV, X2APIC_TIMER_DIV, TIMER_DIV_16 as u32);
        let lvt = LOCAL_TIMER_VECTOR as u32; // mode bits [18:17] = 0: one-shot
        reg_write(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT, lvt);
    }
    let now = crate::drivers::timer::read_time();
    let delta = deadline_nominal.saturating_sub(now).max(1);
    // counts = delta_seconds x freq, in u128 (delta up to a grid tick is
    // tiny, but a far-future hres deadline must not wrap).
    let counts = ((delta as u128) * (freq as u128)
        / crate::config::TIMER_CLOCK_FREQ_HZ as u128) as u64;
    let counts = counts.clamp(1, u32::MAX as u64) as u32;
    // Writing TMICT (re)starts the count.
    reg_write(XAPIC_TIMER_INIT, X2APIC_TIMER_INIT, counts);
    // SP-5 r5 arm trail: who programmed this CPU's timer last, with what.
    // r6: the recording (scalar fields + freeze ring) is unified in
    // timer_event_record.
    timer_event_record(
        crate::arch::cpu_id() as usize,
        TIMER_OP_ONESHOT,
        deadline_nominal,
        counts,
    );
    true
}

// ---------------------------------------------------------------------------
// SP-5 round 6 (LTP r24 kill10 handoff): freeze-face arm/service ring
// ---------------------------------------------------------------------------
// The both-CPU interrupt-freeze face leaves NOTHING executing in-guest —
// every print-based instrument (ticktrap included) is dead at the exact
// moment it is needed. This ring keeps the last TICK_ARM_RING_SLOTS
// timer events per CPU in plain memory; init() publishes its physical
// address so the HOST can dump it through the QEMU monitor after a
// freeze (HMP `xp/<n>x <phys>` — no guest involvement; NMI proved it
// does not resume the machine, k10-rux-nmi1). Ops 1-3 come from the
// programming sites below, TIMER_OP_SERVICE from the LOCAL_TIMER IRQ
// entry: the service->arm->service heartbeat is legible in the dump —
// a ring ending on an ARM entry with no following SERVICE = the timer
// was programmed but never fired (delivery loss); ending on a SERVICE
// with no re-arm = the nobody-re-arms face (a) of the r5 trap header.
pub const TIMER_OP_SERVICE: u32 = 4;
pub const TICK_ARM_RING_SLOTS: usize = 16;

/// One timer programming/service event (atomics-per-field, the
/// page_desc TEXT_EVT_RING pattern — no locks on the tick path).
pub struct TickArmEvent {
    /// TIMER_ARM_SEQ value at this event (monotone per CPU).
    pub seq: AtomicU64,
    /// read_time() at the event.
    pub tb: AtomicU64,
    /// Return address one frame above the recording site (frame
    /// pointers are forced on) — symbolize with addr2line.
    pub ra: AtomicU64,
    /// One-shot deadline (nominal ticks); 0 for service/mask/periodic.
    pub deadline: AtomicU64,
    /// Initial count written to TMICT.
    pub counts: AtomicU32,
    /// TIMER_OP_*.
    pub op: AtomicU32,
}
const fn tick_arm_new() -> TickArmEvent {
    TickArmEvent {
        seq: AtomicU64::new(0),
        tb: AtomicU64::new(0),
        ra: AtomicU64::new(0),
        deadline: AtomicU64::new(0),
        counts: AtomicU32::new(0),
        op: AtomicU32::new(0),
    }
}
const TICK_ARM_NEW: TickArmEvent = tick_arm_new();
const TICK_ARM_ROW: [TickArmEvent; TICK_ARM_RING_SLOTS] =
    [TICK_ARM_NEW; TICK_ARM_RING_SLOTS];
pub static TICK_ARM_RING: [[TickArmEvent; TICK_ARM_RING_SLOTS]; crate::config::MAX_CPUS] =
    [TICK_ARM_ROW; crate::config::MAX_CPUS];
pub static TICK_ARM_IDX: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];


/// Record one timer event: refresh the scalar last-* fields the TICKTRAP
/// line reads AND append to the freeze ring (single SEQ bump per event).
pub fn timer_event_record(cpu: usize, op: u32, deadline: u64, counts: u32) {
    if cpu >= crate::config::MAX_CPUS {
        return;
    }
    let seq = TIMER_ARM_SEQ[cpu].fetch_add(1, Ordering::Relaxed) + 1;
    let tb = crate::drivers::timer::read_time();
    TIMER_ARM_OP[cpu].store(op, Ordering::Relaxed);
    // rt-r4: a SERVICE stamp (IRQ entry heartbeat) does not program the
    // timer — writing its 0 deadline would erase the arm the CURRENT fire
    // should be judged against (last_arm_deadline, the CYC-FIRE-LATE
    // armdl discriminator). Only real programming ops refresh the scalar;
    // the ring entry below still records the raw event.
    if op != TIMER_OP_SERVICE {
        TIMER_ARM_DEADLINE[cpu].store(deadline, Ordering::Relaxed);
    }
    TIMER_ARM_COUNTS[cpu].store(counts, Ordering::Relaxed);
    TIMER_ARM_TB[cpu].store(tb, Ordering::Relaxed);
    let idx =
        TICK_ARM_IDX[cpu].fetch_add(1, Ordering::Relaxed) as usize % TICK_ARM_RING_SLOTS;
    let e = &TICK_ARM_RING[cpu][idx];
    e.seq.store(seq, Ordering::Relaxed);
    e.tb.store(tb, Ordering::Relaxed);
    e.ra.store(tick_arm_ra(), Ordering::Relaxed);
    e.deadline.store(deadline, Ordering::Relaxed);
    e.counts.store(counts, Ordering::Relaxed);
    e.op.store(op, Ordering::Relaxed);
}

/// Physical address of the ring for the boot-time host-side forensics
/// line (kernel image VMA-LMA constant, linker.ld KERNEL_VMA).
pub fn tick_arm_ring_phys() -> usize {
    (&TICK_ARM_RING as *const _ as usize).wrapping_sub(0xffff_ffff_8000_0000)
}

// ---------------------------------------------------------------------------
// SP-5 round 5: frozen-tick trap (timers/interrupts guarded domain)
// ---------------------------------------------------------------------------
//
// During the memory-exhaustion ramp the per-CPU timer-IRQ counters freeze on
// BOTH CPUs while the timebase keeps advancing (round-4 clock boot: tb
// 6.17M -> 7.05M, irq0/irq1 stuck at 46/50). The four candidate causes:
//   (a) LAPIC timer programmed off / one-shot exhausted with nobody re-arming
//   (b) IF=0 stuck on the CPU (interrupts enabled flag never restored)
//   (c) IRR bit stuck (APIC accepted the IRQ but delivery is blocked:
//       TPR/SVR priority gate or a pending higher-priority ISR bit)
//   (d) halt wakeup lost (CPU halted, one-shot exhausted, nothing re-armed)
// The live register snapshot discriminates all four in one read.

/// Timer-programming op tags for the arm trail.
pub const TIMER_OP_ONESHOT: u32 = 1;
pub const TIMER_OP_MASK: u32 = 2;
pub const TIMER_OP_PERIODIC: u32 = 3;

/// Per-CPU count of LAPIC timer programming events (arm/mask/start).
pub static TIMER_ARM_SEQ: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];
/// Last op kind (TIMER_OP_*).
pub static TIMER_ARM_OP: [AtomicU32; crate::config::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::config::MAX_CPUS];
/// Last one-shot deadline (nominal ticks) programmed.
pub static TIMER_ARM_DEADLINE: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];
/// Last initial count written to TMICT.
pub static TIMER_ARM_COUNTS: [AtomicU32; crate::config::MAX_CPUS] =
    [const { AtomicU32::new(0) }; crate::config::MAX_CPUS];
/// Timebase value at the last programming event.
pub static TIMER_ARM_TB: [AtomicU64; crate::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::config::MAX_CPUS];

/// The deadline this CPU's LAPIC was last armed at (0 = never armed).
/// Read by the tick-trap diagnostics to separate "one-shot armed at a
/// LATER deadline" (kernel coarse arm) from "armed at the deadline,
/// KVM delivered late" (host term).
pub fn last_arm_deadline(cpu: usize) -> u64 {
    if cpu >= crate::config::MAX_CPUS {
        return 0;
    }
    TIMER_ARM_DEADLINE[cpu].load(Ordering::Relaxed)
}

/// Live LAPIC timer + delivery state of THIS CPU, for the frozen-tick trap.
#[derive(Clone, Copy, Debug)]
pub struct LapicTimerSnapshot {
    /// Timer LVT entry (vector | mode<<17 | mask<<16).
    pub lvt: u32,
    /// Timer initial count register (reads back the last TMICT write).
    pub tmict: u32,
    /// Timer CURRENT count register (live; 0 = counter exhausted).
    pub tmcct: u32,
    /// Timer divide configuration.
    pub tdcr: u32,
    /// Spurious-vector register (bit 8 = APIC software enable).
    pub svr: u32,
    /// Task-priority register (blocks vectors below its class).
    pub tpr: u32,
    /// IRR bits 255:224 (vector 0xE0 = bit 0): IRQ accepted, not serviced.
    pub irr7: u32,
    /// ISR bits 255:224: IRQ in service.
    pub isr7: u32,
}

impl LapicTimerSnapshot {
    /// IRR pending for the local-timer vector.
    #[inline]
    pub fn irr_timer(&self) -> bool {
        self.irr7 & (1 << (LOCAL_TIMER_VECTOR & 31)) != 0
    }
    /// In-service for the local-timer vector.
    #[inline]
    pub fn isr_timer(&self) -> bool {
        self.isr7 & (1 << (LOCAL_TIMER_VECTOR & 31)) != 0
    }
    /// LVT mask bit.
    #[inline]
    pub fn lvt_masked(&self) -> bool {
        self.lvt & LVT_MASKED != 0
    }
    /// LVT mode bits [18:17]: 0 = one-shot, 1 = periodic.
    #[inline]
    pub fn lvt_periodic(&self) -> bool {
        self.lvt & LVT_TIMER_PERIODIC != 0
    }
}

/// Read THIS CPU's live LAPIC timer state. `None` when the APIC driver is
/// not up (pre-init context — no trap to arm there).
pub fn lapic_timer_snapshot() -> Option<LapicTimerSnapshot> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    Some(LapicTimerSnapshot {
        lvt: reg_read(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT),
        tmict: reg_read(XAPIC_TIMER_INIT, X2APIC_TIMER_INIT),
        tmcct: reg_read(XAPIC_TIMER_CURR, X2APIC_TIMER_CURR),
        tdcr: reg_read(XAPIC_TIMER_DIV, X2APIC_TIMER_DIV),
        svr: reg_read(XAPIC_SVR, X2APIC_SVR),
        tpr: reg_read(XAPIC_TPR, X2APIC_TPR),
        irr7: reg_read(XAPIC_IRR7, X2APIC_IRR7),
        isr7: reg_read(XAPIC_ISR7, X2APIC_ISR7),
    })
}

/// Adjudicate a snapshot into the four-way discrimination. Returns a short
/// reason string for the trap line (used by the regression test tooling).
pub fn tick_trap_adjudicate(s: &LapicTimerSnapshot) -> &'static str {
    if s.lvt_masked() {
        return "lvt-masked";
    }
    if s.svr & 0x100 == 0 {
        return "apic-disabled";
    }
    // TPR blocks the vector when its class exceeds the timer's class
    // (vector 0xE0 = class 0xE).
    if (s.tpr >> 4) > ((LOCAL_TIMER_VECTOR >> 4) as u32) {
        return "tpr-blocked";
    }
    if s.isr_timer() {
        return "in-service";
    }
    if s.irr_timer() {
        // Accepted but never dispatched: delivery blocked while the CPU
        // runs (IF=0 stuck is the leading producer — the peer IPI probe
        // in the same trap separates CPU-stuck from APIC-side).
        return "irr-stuck";
    }
    if s.tmcct == 0 && s.tmict != 0 {
        // Counter exhausted and no IRR bit: the one-shot fired (or was
        // never re-armed) and the interrupt is GONE — re-arm path dead
        // or the count was consumed by another LVT mode flip.
        return "oneshot-exhausted";
    }
    if s.tmcct != 0 {
        // Armed and counting: when it reaches zero the IRQ should fire —
        // a stale far-future count means the arm math was wrong.
        return "counting";
    }
    "unknown"
}

// ---------------------------------------------------------------------------
// Delay (post-calibration)
// ---------------------------------------------------------------------------

/// Busy-wait `ms` milliseconds using the calibrated TSC.  Only valid
/// after `init()` (BSP) has calibrated.
pub fn delay_ms(ms: u64) {
    let freq = TSC_FREQ.load(Ordering::Acquire);
    if freq == 0 {
        // Uncalibrated fallback: a fixed generous spin.
        for _ in 0..ms.saturating_mul(100_000) {
            core::hint::spin_loop();
        }
        return;
    }
    let start = crate::arch::cpu::read_counter();
    let target = freq / 1000 * ms;
    while crate::arch::cpu::read_counter().wrapping_sub(start) < target {
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// Calibration (PIT channel 2 one-shot window)
// ---------------------------------------------------------------------------

const PIT_CH2_DATA: u16 = 0x42;
const PIT_MODE_CMD: u16 = 0x43;
const PIT_CH2_GATE_PORT: u16 = 0x61;
/// PIT input gate frequency (fixed 1193182 Hz crystal).
const PIT_INPUT_FREQ: u64 = 1_193_182;
/// Calibration window in milliseconds (longer = tighter calibration;
/// boot-time cost under TCG is acceptable up to ~50ms).
const CAL_MS: u64 = 50;

/// Run one PIT channel-2 one-shot window and return the elapsed TSC and
/// LAPIC-timer counts inside it.
fn calibration_window() -> (u64, u64) {
    // Fixed 8254 ports; IF is off during early bring-up (the port-IO
    // primitives are safe fns — INV-XE-PIO-1; the protocol ORDER is the
    // reference's i8254 dance).
    {
        // Gate off + speaker off, then re-program for a clean reload.
        let p61 = inb(PIT_CH2_GATE_PORT);
        outb(PIT_CH2_GATE_PORT, p61 & !0x03);
        // Mode 0 (interrupt on terminal count), lo/hi bytes.
        outb(PIT_MODE_CMD, 0xB0);
        let count = (PIT_INPUT_FREQ / 1000 * CAL_MS) as u16;
        outb(PIT_CH2_DATA, (count & 0xFF) as u8);
        outb(PIT_CH2_DATA, (count >> 8) as u8);

        let tsc0 = crate::arch::cpu::read_counter();
        let ccr0 = reg_read(XAPIC_TIMER_CURR, X2APIC_TIMER_CURR) as u64;

        // Gate on, speaker output disconnected.  OUT2 (port 0x61 bit 5)
        // goes high when the counter reaches zero.
        outb(PIT_CH2_GATE_PORT, (p61 & !0x02) | 0x01);
        while inb(PIT_CH2_GATE_PORT) & 0x20 == 0 {
            core::hint::spin_loop();
        }

        let tsc1 = crate::arch::cpu::read_counter();
        let ccr1 = reg_read(XAPIC_TIMER_CURR, X2APIC_TIMER_CURR) as u64;
        (tsc1.wrapping_sub(tsc0), ccr0.wrapping_sub(ccr1))
    }
}

/// Calibrate the TSC and the LAPIC timer input against PIT ch2.  Must
/// run with interrupts disabled, after the LAPIC is enabled and the
/// timer LVT is masked.
fn calibrate() {
    // Free-run the timer (huge initial count) while masked.
    reg_write(XAPIC_TIMER_DIV, X2APIC_TIMER_DIV, TIMER_DIV_16 as u32);
    let lvt_masked = (LOCAL_TIMER_VECTOR as u32) | LVT_MASKED;
    reg_write(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT, lvt_masked);
    reg_write(XAPIC_TIMER_INIT, X2APIC_TIMER_INIT, u32::MAX);

    // Two windows: a transiently stuck CCR/OUT2 (observed under TCG when
    // the register interface is half-broken) must not leave the system
    // uncalibrated — the second window re-arms the free-running counter.
    let mut tsc_delta = 0;
    let mut lapic_delta = 0;
    for _ in 0..2 {
        reg_write(XAPIC_TIMER_DIV, X2APIC_TIMER_DIV, TIMER_DIV_16 as u32);
        reg_write(XAPIC_TIMER_LVT, X2APIC_TIMER_LVT, lvt_masked);
        reg_write(XAPIC_TIMER_INIT, X2APIC_TIMER_INIT, u32::MAX);
        let (t, l) = calibration_window();
        if t > 0 {
            tsc_delta = t;
        }
        if l > 0 {
            lapic_delta = l;
        }
        if tsc_delta > 0 && lapic_delta > 0 {
            break;
        }
    }
    let secs = CAL_MS as f64 / 1000.0;

    if lapic_delta > 0 && tsc_delta > 0 {
        let lapic = (lapic_delta as f64 / secs) as u64;
        let tsc = (tsc_delta as f64 / secs) as u64;
        // Sanity clamps: a 25MHz..10GHz window keeps garbage calibrations
        // (stuck counter, broken OUT2) from arming a lunatic timer.
        if (25_000_000..=10_000_000_000).contains(&lapic) {
            LAPIC_TIMER_FREQ.store(lapic, Ordering::Release);
        }
        if (25_000_000..=10_000_000_000).contains(&tsc) {
            TSC_FREQ.store(tsc, Ordering::Release);
        }
    }
    // Leave the timer masked; timer_start() arms it per CPU.
    crate::drivers::timer::lapic_time_calibrated(
        LAPIC_TIMER_FREQ.load(Ordering::Acquire),
        TSC_FREQ.load(Ordering::Acquire),
    );

    // Boot diagnostic (Linux prints the same numbers): which rates the
    // timekeeping chain actually calibrated to. A failed TSC calibration
    // here means CLOCK_MONOTONIC stays on the coarse PIT clock; a failed
    // LAPIC calibration means the periodic tick falls back to PIT IRQ0.
    let tsc = TSC_FREQ.load(Ordering::Acquire);
    let lapic = LAPIC_TIMER_FREQ.load(Ordering::Acquire);
    crate::print_status(
        "timer",
        &alloc::format!(
            "TSC {} MHz (raw {} Hz), LAPIC {} MHz (raw {} Hz) ({} APIC)",
            tsc / 1_000_000,
            tsc,
            lapic / 1_000_000,
            lapic,
            if X2APIC.load(Ordering::Acquire) { "x2" } else { "MMIO" }
        ),
        tsc != 0 && lapic != 0,
    );
}

// ---------------------------------------------------------------------------
// ACPI MADT discovery
// ---------------------------------------------------------------------------

#[repr(C, packed)]
struct Rsdp {
    signature: [u8; 8], // "RSD PTR "
    checksum: u8,
    oem_id: [u8; 6],
    revision: u8,
    rsdt_addr: u32,
    length: u32,
    xsdt_addr: u64,
}

#[repr(C, packed)]
struct SdtHeader {
    signature: [u8; 4],
    length: u32,
    revision: u8,
    checksum: u8,
    _oem: [u8; 6],
    _oem_table_id: [u8; 8],
    _oem_rev: u32,
    _creator_id: u32,
    _creator_rev: u32,
}

/// Validate the checksum over the first `len` bytes at `vaddr`
/// (INV-MMIO-1: the linear-map table windows this module established).
fn checksum_ok(vaddr: usize, len: usize) -> bool {
    let region = crate::safety::mmio::MmioRegion::new(vaddr, len);
    let mut sum: u8 = 0;
    for i in 0..len {
        sum = sum.wrapping_add(region.read_u8(i));
    }
    sum == 0
}

/// Volatile 16-bit read from a linear-mapped physical address.
///
/// For 2-byte-aligned firmware fields (the EBDA segment word at 0x40E):
/// a u32 read there would trip INV-MMIO natural alignment — f2913fd03's
/// detector-as-assertion exposed exactly that latent violation (debug
/// x86_64 boots panicked in find_rsdp before this split).
fn read_phys_u16(phys: usize) -> u16 {
    let va = crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(phys as u64),
    );
    crate::safety::mmio::MmioRegion::new(va.as_usize(), 2).read_u16(0)
}

/// Byte-composed 64-bit read for PACKED firmware-table fields at
/// non-8-aligned physical addresses (XSDT entries at table+36).
fn read_phys_packed_u64(phys: usize) -> u64 {
    let va = crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(phys as u64),
    );
    crate::safety::mmio::MmioRegion::new(va.as_usize(), 8).read_packed_u64(0)
}

/// Map the ACPI table scan windows into the linear map.  The firmware
/// table area (0xE0000..0x100000) and the EBDA are e820-reserved, so
/// `setup_linear_mapping` (usable regions only) skips them — map them
/// here with the same flags the linear map uses.
pub(crate) fn map_acpi_windows() {
    // Legacy EBDA area (segment read from 0x40E, up to 0x9FC00+1K).
    ensure_phys_mapped(0x9_F000, 0x1_000);
    // Firmware ACPI table area.
    ensure_phys_mapped(0xE_0000, 0x2_0000);
}

/// Last physical page mapped by `ensure_phys_mapped` (skips redundant
/// remaps of the same window — the RSDP scan never calls this).
static LAST_MAPPED_START: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_MAPPED_END: AtomicU64 = AtomicU64::new(0);

/// Map `[phys, phys+len)` into the linear map (firmware tables live in
/// e820-reserved regions the linear map skipped).  Re-mapping an
/// already-mapped PTE rewrites the same value (idempotent).
fn ensure_phys_mapped(phys: usize, len: usize) {
    const PAGE: usize = 4096;
    let start = phys & !(PAGE - 1);
    let end = (phys + len.max(1) + PAGE - 1) & !(PAGE - 1);
    if end <= start {
        return;
    }
    // Skip when the requested range sits inside the last mapped window.
    let (ls, le) = (
        LAST_MAPPED_START.load(Ordering::Acquire),
        LAST_MAPPED_END.load(Ordering::Acquire),
    );
    if ls != u64::MAX && start >= ls as usize && end <= le as usize {
        return;
    }
    let flags = crate::arch::mm::pagetable::PageTableEntry::P
        | crate::arch::mm::pagetable::PageTableEntry::RW
        | crate::arch::mm::pagetable::PageTableEntry::ACCESSED
        | crate::arch::mm::pagetable::PageTableEntry::DIRTY;
    let page_offset = crate::arch::mm::memory_layout::PAGE_OFFSET as u64;
    // Kernel-only linear-map VAs for reserved firmware-table regions
    // cross the audited INV-DRV-MAP edge.
    crate::drivers::edges::map_reserved_region(
        page_offset + start as u64,
        start as u64,
        (end - start) as u64,
        flags,
    );
    LAST_MAPPED_START.store(start as u64, Ordering::Release);
    LAST_MAPPED_END.store(end as u64, Ordering::Release);
}

/// Map a page around `phys` and read the u32 at `phys` (safe for ACPI
/// header fields before the table length is known). PACKED: ACPI table
/// bases are not guaranteed naturally aligned — QEMU's legacy blob
/// points rev-0 RSDPs at an RSDT on an odd address (observed
/// 0x7ffe23bd: +4 lands 1-mod-4 and trips INV-MMIO in debug builds).
fn read_table_u32(phys: usize) -> u32 {
    ensure_phys_mapped(phys & !0xFFF, 8);
    read_phys_packed_u32(phys)
}

/// Byte-composed 32-bit read for PACKED firmware-table fields at
/// non-naturally-aligned physical addresses (see MmioRegion::read_packed_u32).
fn read_phys_packed_u32(phys: usize) -> u32 {
    let va = crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(phys as u64),
    );
    crate::safety::mmio::MmioRegion::new(va.as_usize(), 4).read_packed_u32(0)
}

/// Find the RSDP in the EBDA / legacy BIOS ROM area.  Returns its
/// physical address.
fn find_rsdp() -> Option<usize> {
    // EBDA base is a real-mode segment word (u16) at 0x40E — read it with
    // the width it has (2-byte aligned); a u32 read at 0x40E violates
    // INV-MMIO natural alignment and panics debug builds (f2913fd03).
    let ebda_seg = read_phys_u16(0x40E) as usize;
    let candidates: [usize; 2] = [(ebda_seg as usize) << 4, 0xE_0000];
    let sizes: [usize; 2] = [1024, 0x2_0000];

    for (base, size) in candidates.iter().zip(sizes.iter()) {
        let mut a = *base & !0xF;
        while a + 36 <= base + size {
            let va = crate::arch::mm::memory_layout::phys_to_virt(
                crate::arch::mm::memory_layout::PhysAddr::new(a as u64),
            )
            .as_usize();
            // Mapped candidate region (INV-MMIO-1).
            let region = crate::safety::mmio::MmioRegion::new(va, 36);
            let mut sig = [0u8; 8];
            for (i, b) in sig.iter_mut().enumerate() {
                *b = region.read_u8(i);
            }
            if &sig == b"RSD PTR " {
                let len = {
                    // Revision 0 (ACPI 1.0) checksums only the first 20
                    // bytes; later revisions use the Length field.
                    let rev = region.read_u8(15);
                    if rev >= 2 {
                        let l = region.read_u32(20);
                        (l as usize).min(64)
                    } else {
                        20
                    }
                };
                if checksum_ok(va, len) {
                    return Some(a);
                }
            }
            a += 16;
        }
    }
    None
}

/// Walk RSDT/XSDT entries and return the physical address of the table
/// with the given signature.
fn find_table(rsdp_phys: usize, want: &[u8; 4]) -> Option<usize> {
    let rsdp_va = crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(rsdp_phys as u64),
    )
    .as_usize();
    // Validated RSDP (INV-MMIO-1 window over the checked structure).
    let rsdp_region = crate::safety::mmio::MmioRegion::new(rsdp_va, core::mem::size_of::<Rsdp>());
    let rsdp_rev = rsdp_region.read_u8(15);

    let (entries_phys, entry_size, count): (usize, usize, usize) = if rsdp_rev >= 2 {
        // Packed field read through the region.
        let xsdt = rsdp_region.read_u64(24) as usize;
        if xsdt == 0 {
            return None;
        }
        let hdr_len = read_table_u32(xsdt + 4).min(0x2_0000) as usize;
        ensure_phys_mapped(xsdt, hdr_len.max(64));
        let xsdt_va = crate::arch::mm::memory_layout::phys_to_virt(
            crate::arch::mm::memory_layout::PhysAddr::new(xsdt as u64),
        )
        .as_usize();
        if !checksum_ok(xsdt_va, hdr_len) {
            return None;
        }
        (xsdt + core::mem::size_of::<SdtHeader>(), 8, (hdr_len - 36) / 8)
    } else {
        // SAFETY: packed field read.
        let rsdt = rsdp_region.read_u32(16) as usize;
        if rsdt == 0 {
            return None;
        }
        let hdr_len = read_table_u32(rsdt + 4).min(0x2_0000) as usize;
        ensure_phys_mapped(rsdt, hdr_len.max(64));
        let rsdt_va = crate::arch::mm::memory_layout::phys_to_virt(
            crate::arch::mm::memory_layout::PhysAddr::new(rsdt as u64),
        )
        .as_usize();
        if !checksum_ok(rsdt_va, hdr_len) {
            return None;
        }
        (rsdt + core::mem::size_of::<SdtHeader>(), 4, (hdr_len - 36) / 4)
    };

    for i in 0..count {
        let tbl = if entry_size == 8 {
            // XSDT entries start at +36 (SdtHeader): 4-mod-8 — packed
            // field, byte-composed read (a natural u64 here would trip
            // INV-MMIO on every 8-aligned XSDT).
            read_phys_packed_u64(entries_phys + i * 8) as usize
        } else {
            // RSDT entries — packed (table bases not aligned, see
            // read_table_u32).
            read_phys_packed_u32(entries_phys + i * 4) as usize
        };
        if tbl == 0 {
            continue;
        }
        // Map the header page before touching it (entry tables live in
        // reserved firmware regions).
        ensure_phys_mapped(tbl, 64);
        let tbl_va = crate::arch::mm::memory_layout::phys_to_virt(
            crate::arch::mm::memory_layout::PhysAddr::new(tbl as u64),
        )
        .as_usize();
        // Header-sized mapped read (INV-MMIO-1).
        let region = crate::safety::mmio::MmioRegion::new(tbl_va, 4);
        let mut sig = [0u8; 4];
        for (i, b) in sig.iter_mut().enumerate() {
            *b = region.read_u8(i);
        }
        if &sig == want {
            let len = read_table_u32(tbl + 4) as usize;
            ensure_phys_mapped(tbl, len.max(64));
            return Some(tbl);
        }
    }
    None
}

/// Find the HPET MMIO base from the ACPI HPET table (used by the timer
/// driver's HPET clocksource; the fixed q35 base 0xFED00000 is the
/// caller's fallback).  Returns None when no table exists or the base
/// address is not a system-memory address.
pub fn find_hpet_base() -> Option<usize> {
    // The RSDP scan touches the e820-reserved firmware windows, which
    // the linear map skips — map them first (idempotent).
    map_acpi_windows();
    let tbl = find_rsdp().and_then(|rsdp| find_table(rsdp, b"HPET"))?;
    // ACPI HPET table: 36-byte header, 8-byte event timer block ID,
    // then a Generic Address Structure whose u64 address sits at
    // offset 48 (space id at 44; 0 = system memory).
    // HPET GAS fields at table+44/48/52 — packed reads (unaligned table
    // bases; the u64 address is read as two u32 halves because the
    // field itself sits at 4-mod-8 when the table base is odd).
    let space = read_phys_packed_u32(tbl + 44) as u8;
    if space != 0 {
        return None;
    }
    let lo = read_phys_packed_u32(tbl + 48) as usize;
    let hi = read_phys_packed_u32(tbl + 52) as usize;
    let addr = lo | (hi << 32);
    if addr == 0 {
        None
    } else {
        Some(addr)
    }
}

/// Parse the MADT: fill `CPU_LAPIC_IDS` with enabled CPU ids, BSP first.
fn parse_madt(madt_phys: usize) -> usize {
    let va = crate::arch::mm::memory_layout::phys_to_virt(
        crate::arch::mm::memory_layout::PhysAddr::new(madt_phys as u64),
    )
    .as_usize();
    let hdr_len = read_table_u32(madt_phys + 4).min(0x1_0000) as usize;
    ensure_phys_mapped(madt_phys, hdr_len.max(64));
    if !checksum_ok(va, hdr_len) {
        return 0;
    }
    // Mapped MADT (INV-MMIO-1 window over the checksummed table).
    let madt = crate::safety::mmio::MmioRegion::new(va, hdr_len);
    let mut apic_sig = [0u8; 4];
    for (i, b) in apic_sig.iter_mut().enumerate() {
        *b = madt.read_u8(i);
    }
    if &apic_sig != b"APIC" {
        return 0;
    }

    let bsp_id = this_lapic_id_raw();
    let mut ids = [0u32; crate::config::MAX_CPUS];
    let mut n = 0usize;

    let body = va + core::mem::size_of::<SdtHeader>() + 8; // skip lapic_addr+flags
    let mut off = body;
    let end = va + hdr_len;
    while off + 2 <= end && n < crate::config::MAX_CPUS {
        // Entry header read inside the validated table.
        let (etype, elen) = (madt.read_u8(off - va), madt.read_u8(off + 1 - va));
        if elen < 2 || off + elen as usize > end {
            break;
        }
        match etype {
            0 => {
                // Processor Local APIC: [u8 acpi_id][u8 apic_id][u32 flags]
                if elen >= 8 {
                    let (apic_id, flags) = (
                        madt.read_u8(off + 3 - va) as u32,
                        // Packed field: entry offsets walk variable-length
                        // predecessors (10-byte ISOs et al.), so off+4 is
                        // not naturally aligned — byte-composed read.
                        madt.read_packed_u32(off + 4 - va),
                    );
                    // bit 0 = enabled (ACPI < 5.1); bit 1 = online-capable.
                    if flags & 0x3 != 0 {
                        ids[n] = apic_id;
                        n += 1;
                    }
                }
            }
            9 => {
                // Local x2APIC: [u16 rsvd][u32 uid][u32 flags][u32 acpi_id]
                if elen >= 16 {
                    let (uid, flags) = (
                        // Packed fields — see the type-0 arm.
                        madt.read_packed_u32(off + 4 - va),
                        madt.read_packed_u32(off + 8 - va),
                    );
                    if flags & 0x3 != 0 {
                        ids[n] = uid;
                        n += 1;
                    }
                }
            }
            _ => {}
        }
        off += elen as usize;
    }

    // Renumber: BSP (this CPU) becomes kernel CPU 0, the rest follow in
    // MADT order.
    let mut k = 0usize;
    CPU_LAPIC_IDS[k].store(bsp_id, Ordering::Release);
    crate::arch::smp::PER_CPU[k].lapic_id.store(bsp_id, Ordering::Release);
    k += 1;
    for &id in ids.iter().take(n) {
        if id != bsp_id && k < crate::config::MAX_CPUS {
            CPU_LAPIC_IDS[k].store(id, Ordering::Release);
            k += 1;
        }
    }
    k
}

/// Read the local APIC id without the READY guard (used during MADT
/// parsing while the APIC is globally enabled but the driver is not yet
/// marked ready).
fn this_lapic_id_raw() -> u32 {
    if X2APIC.load(Ordering::Acquire) {
        // SAFETY: x2APIC enabled by init_x2apic_or_mmio before this runs.
        crate::drivers::edges::msr_read(X2APIC_ID) as u32
    } else {
        reg_read(XAPIC_ID, X2APIC_ID) >> 24
    }
}

/// This CPU's LAPIC id.
pub fn this_lapic_id() -> u32 {
    this_lapic_id_raw()
}

// ---------------------------------------------------------------------------
// Init
// ---------------------------------------------------------------------------

/// Enable x2APIC when the CPU reports it; returns the new mode.
///
/// X86-CLK fix: the feature test reads CPUID leaf 1 ECX bit 21 (the
/// actual x2APIC bit). The old inline-asm probe left EAX at 0, so it
/// tested bit 21 of the LEAF-0 ECX — a third of the VENDOR STRING
/// ("ntel" for GenuineIntel has bit 21 set, "cAMD" for AuthenticAMD
/// does not). Every Intel-vendor CPU was therefore switched to x2APIC
/// MSR mode whether or not x2APIC was real, and on QEMU TCG models
/// where the MSR interface is not backed (Skylake-Client) every
/// register access returned 0: dead LAPIC timer, failed calibration,
/// and (because the boot path then masked the PIT fallback) a
/// completely tick-less system — nanosleep hung forever.
///
/// Even a correctly advertised x2APIC is verified before use: after
/// setting EXTD, the SVR MSR must read back nonzero (its reset value is
/// 0xFF). A dead interface falls back to MMIO xAPIC, which works on
/// every model seen so far.
fn init_x2apic_or_mmio() -> bool {
    // CPUID leaf 1, ECX bit 21 = x2APIC. The cmdline override
    // `apic=xapic` forces MMIO xAPIC mode even when x2APIC exists
    // (RT-2X probe knob: hypervisor IPI-virtualization classes — AMD
    // AVIC virtualizes xAPIC-window writes, x2APIC MSR writes always
    // exit; see run/RT-2X.md).
    let has_x2 = crate::arch::cpu::cpuid(1, 0).2 & (1 << 21) != 0
        && crate::cmdline::get_param("apic").as_deref() != Some("xapic");

    // IA32_APIC_BASE programming of this CPU crosses the audited
    // INV-DRV-MSR edge (msr_read/msr_write).
    {
        let base = crate::drivers::edges::msr_read(MSR_IA32_APIC_BASE);
        let mut new = base | APIC_BASE_ENABLE;
        if has_x2 {
            new |= APIC_BASE_X2APIC;
        }
        crate::drivers::edges::msr_write(MSR_IA32_APIC_BASE, new);
    }

    if has_x2 {
        // Verify the MSR interface actually responds before committing
        // to it: any functioning APIC reads SVR nonzero (reset 0xFF);
        // an unbacked range reads 0.
        // SAFETY: x2APIC MSR read gated on the EXTD write above.
        let svr = crate::drivers::edges::msr_read(X2APIC_SVR);
        if svr == 0 {
            // Fall back to MMIO xAPIC: clear EXTD, keep global enable.
            // IA32_APIC_BASE programming of this CPU (INV-DRV-MSR edge).
            {
                let base = crate::drivers::edges::msr_read(MSR_IA32_APIC_BASE);
                crate::drivers::edges::msr_write(MSR_IA32_APIC_BASE, base & !APIC_BASE_X2APIC | APIC_BASE_ENABLE);
            }
            return false;
        }
    }
    has_x2
}

/// BSP bring-up: enable the local APIC, discover CPUs from the ACPI
/// MADT, calibrate the timer, and program the LVTs.  Called from
/// `drivers::intc::init()` with interrupts disabled, after the linear
/// map and device mappings exist.
pub fn init() {
    let x2 = init_x2apic_or_mmio();
    X2APIC.store(x2, Ordering::Release);
    // RT-2X item 4: negotiate the KVM paravirt IPI before any FIXED
    // IPI can be sent (secondary bring-up SIPIs are not FIXED and stay
    // on the raw ICR path by construction — they predate READY anyway).
    kvm_para_init();
    if KVM_PV_IPI.load(Ordering::Acquire) {
        crate::pr_info!(
            "apic: KVM PV_SEND_IPI negotiated ({} hypercall)",
            if KVM_HC_VMMCALL.load(Ordering::Acquire) { "vmmcall" } else { "vmcall" }
        );
    }
    READY.store(true, Ordering::Release);

    // Spurious vector + enable; TPR = 0 (accept everything).
    reg_write(XAPIC_SVR, X2APIC_SVR, SPURIOUS_VECTOR | 0x100);
    reg_write(XAPIC_TPR, X2APIC_TPR, 0);

    // LINT0 = ExtINT (virtual wire keeps the 8259 flowing), LINT1 masked.
    reg_write(XAPIC_LVT_LINT0, X2APIC_LVT_LINT0, LVT_EXTINT);
    reg_write(XAPIC_LVT_LINT1, X2APIC_LVT_LINT1, LVT_MASKED);
    // LVT error entry: ESR self-report on THIS cpu (the reference arms
    // LVTERR on every cpu in setup_local_APIC). Bad ICR writes (the
    // INIT-face candidate) latch the ESR on the SENDING cpu and fire
    // this vector — the sender names its own bad write.
    reg_write(
        XAPIC_LVT_ERROR,
        X2APIC_LVT_ERROR,
        APIC_ERROR_VECTOR as u32,
    );

    // Discover CPUs (MADT); a missing table degrades to single-CPU.
    map_acpi_windows();
    let found = find_rsdp()
        .and_then(|rsdp| find_table(rsdp, b"APIC"))
        .map(|madt| parse_madt(madt))
        .unwrap_or(1);
    DISCOVERED_CPUS.store(found.max(1) as u32, Ordering::Release);

    // One-time calibration (TSC + LAPIC timer vs PIT ch2).
    calibrate();

    // SP-5 r6: publish the freeze-face ring for host-side forensics
    // (one line; the QEMU monitor `xp` dump needs the address BEFORE
    // any freeze can silence the console).
    crate::println!(
        "TICKARM-RING va={:#x} phys={:#x} slots={} stride={}",
        &TICK_ARM_RING as *const _ as usize,
        tick_arm_ring_phys(),
        TICK_ARM_RING_SLOTS,
        core::mem::size_of::<TickArmEvent>()
    );
}

/// Per-CPU bring-up on an AP: enable the local APIC in the same mode the
/// BSP chose, program the LVTs, and arm the timer (the CPU still runs
/// with IF clear until the caller enables interrupts).
pub fn init_secondary() {
    // IA32_APIC_BASE programming of this CPU (INV-DRV-MSR edge).
    {
        let base = crate::drivers::edges::msr_read(MSR_IA32_APIC_BASE)
            | APIC_BASE_ENABLE
            | if X2APIC.load(Ordering::Acquire) { APIC_BASE_X2APIC } else { 0 };
        crate::drivers::edges::msr_write(MSR_IA32_APIC_BASE, base);
    }
    READY.store(true, Ordering::Release);

    reg_write(XAPIC_SVR, X2APIC_SVR, SPURIOUS_VECTOR | 0x100);
    reg_write(XAPIC_TPR, X2APIC_TPR, 0);
    // Only the BSP takes the 8259's INT on LINT0 (the reference's
    // setup_local_APIC: every cpu other than cpu 0 gets
    // APIC_DM_EXTINT | APIC_LVT_MASKED). An AP with LINT0 unmasked
    // accepts the same PIC interrupt as the BSP: two cpus then race
    // the INTA, both run the line's handler, and one cpu's EOI clears
    // the ISR bit the other has just claimed, so the second entry finds
    // no in-service line, never runs the handler, and the device's
    // level never produces another edge. On 2026-12-03 that killed the
    // serial console on three Ubuntu boots while a file was pasted
    // (KVM trace: vCPU0 EOI at +3 us after vCPU6's INTA of IRQ4; UART
    // FIFO stayed full, line high, no further interrupt).
    reg_write(XAPIC_LVT_LINT0, X2APIC_LVT_LINT0, LVT_EXTINT | LVT_MASKED);
    reg_write(XAPIC_LVT_LINT1, X2APIC_LVT_LINT1, LVT_MASKED);
    // LVT error entry on the AP too (same ESR self-report; the reference
    // arms LVTERR on every cpu).
    reg_write(
        XAPIC_LVT_ERROR,
        X2APIC_LVT_ERROR,
        APIC_ERROR_VECTOR as u32,
    );

    timer_start();
}

/// sysvec_error_interrupt (the reference's shape): tickle the ESR first
/// (write 0 — Pentium erratum 3AP), read it, decode the 8 reason bits.
/// Runs on the LOCAL vector (hardirq, IF=0): console print with the
/// standing budget discipline (static-N cap — an error storm cannot
/// flood the console).
pub fn esr_error_handler() {
    // First tickle the hardware, only then report what went on. The
    // tickle is a ZERO write to the ESR ITSELF (0x280/0x803) — that is
    // what clears the latched bits (the reference's apic_write(APIC_ESR,
    // 0)); rewriting the LVT ERR entry leaves the latch set and the
    // vector refires forever (the interrupt storm that stalled the
    // first armed boot behind the print cap).
    reg_write(0x280, 0x803, 0);
    let v = reg_read(0x280, 0x803) & 0xff;
    if v == 0 {
        return;
    }
    static ESR_N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let n = ESR_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if n >= 32 {
        return;
    }
    static REASONS: [&str; 8] = [
        "Send CS error",             /* APIC Error Bit 0 */
        "Receive CS error",          /* APIC Error Bit 1 */
        "Send accept error",         /* APIC Error Bit 2 */
        "Receive accept error",      /* APIC Error Bit 3 */
        "Redirectable IPI",          /* APIC Error Bit 4 */
        "Send illegal vector",       /* APIC Error Bit 5 */
        "Received illegal vector",   /* APIC Error Bit 6 */
        "Illegal register address",  /* APIC Error Bit 7 */
    ];
    let mut bits = v;
    let mut reasons = alloc::string::String::new();
    let mut i = 0usize;
    while bits != 0 {
        if bits & 0x1 != 0 {
            reasons.push_str(" : ");
            reasons.push_str(REASONS[i]);
        }
        i += 1;
        bits >>= 1;
    }
    crate::pr_err!(
        "APIC error on CPU{}: {:02x}{}",
        crate::arch::cpu_id(),
        v,
        reasons
    );
}

fn reg_read(reg_xapic: u32, msr_x2apic: u32) -> u32 {
    crate::drivers::edges::apic_reg_read(reg_xapic, msr_x2apic)
}

fn reg_write(reg_xapic: u32, msr_x2apic: u32, value: u32) {
    crate::drivers::edges::apic_reg_write(reg_xapic, msr_x2apic, value)
}

fn hc(nr: u64, a1: u64, a2: u64, a3: u64, a4: u64, vmmcall: bool) -> i64 {
    crate::drivers::edges::hc(nr, a1, a2, a3, a4, vmmcall)
}

#[inline(always)]
fn tick_arm_ra() -> u64 {
    crate::drivers::edges::tick_arm_ra_raw()
}
