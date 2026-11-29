//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF kprobe program type — BPF_PROG_TYPE_KPROBE (Phase 2 Part B).
//!
//! ctx contract (the reference's `struct pt_regs *` verbatim in
//! layout): the ctx blob is the ARCH's pt_regs image — x86_64 168
//! bytes (rdi/rsi/rdx/rcx/r8/r9 = args 0..5 at their pt_regs offsets),
//! riscv64 288 bytes (a0..a7 @ 0x50..), aarch64 320 bytes (x0.. @ 0).
//! A program written against the reference's PT_REGS_PARM1..6 macro
//! offsets reads the right words on every arch this port builds.
//!
//! Dispatch interface (the integration surface for the kprobe
//! machinery): the reference fires bpf kprobe programs from the
//! instruction-level kprobe trampoline with the FULL register file.
//! The instruction-level machinery (int3/breakpoint patching) is the
//! dbg-active lane's deliverable and is NOT on origin/main yet — this
//! module defines the dispatch interface it will feed, plus the
//! static-site stand-in this port ships today:
//!
//! - `declare_site(name, pc)` / `site_by_name(name)`: the site table.
//!   The static sites are declared once from the instrumented
//!   functions themselves (currently exactly one: `rux:uname` at the
//!   uname(2) handler); when the kprobe lane lands, its registration
//!   path calls the same declare function per dynamic probe and its
//!   trampoline calls `fire_pt_regs(site, &arch::PtRegs)` — the
//!   full-register fire — instead of `fire_static`.
//! - `fire_static(name, args)`: the static-site fire. The instrumented
//!   function hands the C-ABI integer arguments it received; the blob
//!   gets the argument registers + the site pc filled, everything else
//!   zero (documented: callee-saved/misc registers read 0 on static
//!   sites until the real trampoline exists — fail-visible, not
//!   garbage).
//! - `fire_ret(name, retval)`: the ret-probe contract — ctx = pt_regs
//!   with the return value in the arch's return register (rax/a0/x0).
//!   No static ret site is wired yet; the contract completes the
//!   reference shape so ret-probe programs verify and run the day a
//!   site exists.
//!
//! Attach (the shim): perf_event_open with the port's kprobe flavor —
//! `PERF_TYPE_KPROBE = 6`, the first dynamic-pmu slot (the reference
//! allocates dynamic pmu type ids upward from PERF_TYPE_MAX; the
//! kprobe pmu lands first) — with `attr.config1` = user pointer to the
//! NUL-terminated site name (the reference's kprobe_func field).
//! SET_BPF stores the prog, ENABLE attaches + arms the slot, DISABLE
//! disarms + detaches (the same arm-switch coupling as the tracepoint
//! flavor, D-BPF-3).
//!
//! Fire path cost: `KP_ANY` is one relaxed load per probe-site call
//! when nothing is attached anywhere (same model as the tracepoint
//! TP_ANY hook); the fire itself is allocation-free (frame-local blob,
//! INV-BPF-NOALLOC-1) with the per-CPU recursion guard
//! (INV-BPF-NORECURSE-1, KP_IN_FIRE — separate from the tracepoint
//! guard: a nested tp-fire/prog run is a legitimate different-program
//! nest, and the frame-local interpreter stack makes it safe).

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use alloc::string::ToString;
use alloc::sync::Arc;

use crate::sync::spinlock::Spinlock;

use super::interp;
use super::prog::BpfProg;
use crate::bpf_edges as unsafe_edge;

/// The arch's pt_regs ctx extent (the verifier's ctx-size table entry
/// for BPF_PROG_TYPE_KPROBE) and the argument-register offsets.
pub(crate) mod layout {
    /// pt_regs blob size in bytes.
    #[cfg(feature = "x86_64")]
    pub(crate) const CTX_SIZE: usize = crate::arch::x86_64::pt_regs::PT_REGS_SIZE;
    #[cfg(feature = "riscv64")]
    pub(crate) const CTX_SIZE: usize = crate::arch::riscv64::pt_regs::PT_REGS_SIZE;
    #[cfg(feature = "aarch64")]
    pub(crate) const CTX_SIZE: usize = crate::arch::aarch64::pt_regs::PT_REGS_SIZE;
    /// Byte offsets of C-ABI integer args 0..5 in the blob.
    #[cfg(feature = "x86_64")]
    pub(crate) const ARG_OFF: [usize; 6] = [
        0x70, // rdi
        0x68, // rsi
        0x60, // rdx
        0x58, // rcx
        0x48, // r8
        0x40, // r9
    ];
    #[cfg(feature = "riscv64")]
    pub(crate) const ARG_OFF: [usize; 6] = [
        0x50, // a0 (x10)
        0x58, // a1
        0x60, // a2
        0x68, // a3
        0x70, // a4
        0x78, // a5
    ];
    #[cfg(feature = "aarch64")]
    pub(crate) const ARG_OFF: [usize; 6] = [
        0x00, // x0
        0x08, // x1
        0x10, // x2
        0x18, // x3
        0x20, // x4
        0x28, // x5
    ];
    /// Return-value register offset (ret-probe ctx: $retval here).
    #[cfg(feature = "x86_64")]
    pub(crate) const RET_OFF: usize = 0x50; // rax
    #[cfg(feature = "riscv64")]
    pub(crate) const RET_OFF: usize = 0x50; // a0
    #[cfg(feature = "aarch64")]
    pub(crate) const RET_OFF: usize = 0x00; // x0
    /// Program-counter field offset in the blob.
    #[cfg(feature = "x86_64")]
    pub(crate) const PC_OFF: usize = 0x80; // rip
    #[cfg(feature = "riscv64")]
    pub(crate) const PC_OFF: usize = 0x00; // epc
    #[cfg(feature = "aarch64")]
    pub(crate) const PC_OFF: usize = 31 * 8; // pc (after regs[31])
    /// Stack-pointer field offset in the blob (used by the
    /// instruction-level trampoline; the static-site fire carries no
    /// sp — asserted by the layout pins).
    #[allow(dead_code)]
    #[cfg(feature = "x86_64")]
    pub(crate) const SP_OFF: usize = 0x98; // rsp
    #[cfg(feature = "riscv64")]
    pub(crate) const SP_OFF: usize = 0x10; // sp (x2)
    #[cfg(feature = "aarch64")]
    pub(crate) const SP_OFF: usize = 31 * 8; // sp (field after regs[31])
}

/// The site table's declared-site row.
struct Site {
    id: u32,
    name: &'static str,
    pc: u64,
}

static SITES: Spinlock<alloc::vec::Vec<Site>> = Spinlock::new(alloc::vec::Vec::new());
static NEXT_SITE: AtomicU32 = AtomicU32::new(1);

/// The static probe sites this kernel ships (name → the pc the blob
/// carries). Registered lazily on first site-table access.
fn static_sites() -> alloc::vec::Vec<(&'static str, u64)> {
    let mut v = alloc::vec::Vec::new();
    v.push((
        "rux:uname",
        crate::syscall::process::sys_uname
            as fn(crate::syscall::SyscallArgs) -> i64 as u64,
    ));
    v
}

fn ensure_static_sites() {
    let mut sites = SITES.lock();
    if !sites.is_empty() {
        return;
    }
    for (name, pc) in static_sites() {
        let id = NEXT_SITE.fetch_add(1, Ordering::Relaxed);
        sites.push(Site { id, name, pc });
    }
}

/// Declare a DYNAMIC probe site (the dbg-active kprobe lane's
/// registration edge, per this module's integration contract): the
/// lane calls this once per created probe, then fires from its
/// dispatch with `fire_static`/`fire_ret`. Returns the site id; an
/// already-declared name returns the existing id (idempotent).
pub fn declare_site(name: &str, pc: u64) -> u32 {
    ensure_static_sites();
    let mut sites = SITES.lock();
    if let Some(s) = sites.iter().find(|s| s.name == name) {
        return s.id;
    }
    let id = NEXT_SITE.fetch_add(1, Ordering::Relaxed);
    sites.push(Site {
        id,
        // Leaked: the site registry is kernel-lifetime (D-BPF-2).
        name: alloc::boxed::Box::leak(name.to_string().into_boxed_str()),
        pc,
    });
    id
}

/// Resolve a site id by name (the perf-flavor attach edge). None when
/// no such probe point exists — the reference's kprobe registration
/// answers ENOENT for an unknown symbol.
pub fn site_by_name(name: &str) -> Option<u32> {
    ensure_static_sites();
    let sites = SITES.lock();
    sites.iter().find(|s| s.name == name).map(|s| s.id)
}

/// The site's pc (the blob's PC field for static fires).
pub fn site_pc(id: u32) -> u64 {
    let sites = SITES.lock();
    sites.iter().find(|s| s.id == id).map(|s| s.pc).unwrap_or(0)
}

// ==================== attachment slots ====================
//
// The tp-style slot table (one slot per site id bound to a prog; the
// registry's kernel-lifetime model keeps the Arc alive — D-BPF-2).

const KP_SLOTS_MAX: usize = 16;

struct KpSlot {
    /// The claimed site id (0 = unclaimed; claimed once via
    /// compare_exchange and never reassigned).
    site: AtomicU32,
    /// Arc::into_raw of the attached prog (0 = none). Same
    /// INV-BPF-SLOTARC-1 discipline as the tracepoint slots.
    prog: AtomicUsize,
    /// The perf arm switch (ENABLE/DISABLE own the fire gate).
    armed: AtomicBool,
}

impl KpSlot {
    const fn new() -> Self {
        KpSlot {
            site: AtomicU32::new(0),
            prog: AtomicUsize::new(0),
            armed: AtomicBool::new(false),
        }
    }
}

static KP_SLOTS: [KpSlot; KP_SLOTS_MAX] = [const { KpSlot::new() }; KP_SLOTS_MAX];

/// The fire hook's cheap gate (one relaxed load per probe call when
/// nothing is attached anywhere).
pub static KP_ANY: AtomicBool = AtomicBool::new(false);

/// Per-CPU fire recursion guard (INV-BPF-NORECURSE-1, kprobe side).
static KP_IN_FIRE: [AtomicBool; crate::config::MAX_CPUS] =
    [const { AtomicBool::new(false) }; crate::config::MAX_CPUS];

/// Attach `prog` to a kprobe site. Replaces any previous attachment on
/// that site's slot. 0 or negative errno (ENOENT unknown site, ENOSPC
/// slot table full).
pub fn kp_attach(site: u32, prog: Arc<BpfProg>) -> i32 {
    ensure_static_sites();
    // Claim an existing slot for this site, else a fresh one (site
    // assignment happens once — the slot's site never changes after).
    let slot = match KP_SLOTS.iter().find(|s| s.site.load(Ordering::Acquire) == site) {
        Some(s) => s,
        None => match KP_SLOTS
            .iter()
            .find(|s| s.site.compare_exchange(0, site, Ordering::AcqRel, Ordering::Acquire).is_ok())
        {
            Some(s) => s,
            None => return -(crate::errno::constants::ENOSPC as i32),
        },
    };
    let old = slot.prog.swap(0, Ordering::AcqRel);
    slot.prog.store(Arc::into_raw(prog) as usize, Ordering::Release);
    KP_ANY.store(true, Ordering::Relaxed);
    if old != 0 {
        // INV-BPF-SLOTARC-1 (single-owner take, slot cleared first).
        drop(unsafe_edge::slot_prog_take(old));
    }
    0
}

/// Detach the site's prog (perf DISABLE / close). True when one was
/// attached (the Arc drops here).
pub fn kp_detach(site: u32) -> bool {
    let Some(slot) = KP_SLOTS.iter().find(|s| s.site.load(Ordering::Acquire) == site) else {
        return false;
    };
    let ptr = slot.prog.swap(0, Ordering::Acquire);
    slot.armed.store(false, Ordering::Relaxed);
    if ptr == 0 {
        return false;
    }
    drop(unsafe_edge::slot_prog_take(ptr));
    let any = KP_SLOTS.iter().any(|s| s.prog.load(Ordering::Relaxed) != 0);
    KP_ANY.store(any, Ordering::Relaxed);
    true
}

/// The perf ENABLE/DISABLE arm switch (the fire gate — D-BPF-3's
/// coupling model).
pub fn kp_set_armed(site: u32, armed: bool) -> bool {
    let Some(slot) = KP_SLOTS.iter().find(|s| s.site.load(Ordering::Acquire) == site) else {
        return false;
    };
    slot.armed.store(armed, Ordering::Release);
    true
}

// ==================== fire paths ====================

/// Compose the pt_regs blob for a static fire: argument registers +
/// pc filled, everything else zero (module docs — the static-site
/// contract until the instruction-level trampoline lands).
fn build_blob(pc: u64, words: &[(usize, u64)], blob: &mut [u8]) {
    for (off, v) in words {
        let o = *off;
        if o + 8 <= blob.len() {
            blob[o..o + 8].copy_from_slice(&v.to_le_bytes());
        }
    }
    if layout::PC_OFF + 8 <= blob.len() {
        blob[layout::PC_OFF..layout::PC_OFF + 8].copy_from_slice(&pc.to_le_bytes());
    }
}

/// Run the site's prog against the blob (shared tail of both fire
/// variants).
fn fire_blob(site: u32, blob: &[u8]) {
    let Some(slot) = KP_SLOTS.iter().find(|s| s.site.load(Ordering::Acquire) == site) else {
        return;
    };
    if !slot.armed.load(Ordering::Acquire) {
        return;
    }
    let ptr = slot.prog.load(Ordering::Acquire);
    if ptr == 0 {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= crate::config::MAX_CPUS {
        return;
    }
    if KP_IN_FIRE[cpu].swap(true, Ordering::Relaxed) {
        return;
    }
    // INV-BPF-SLOTARC-1 (shared view; the slot's Arc keeps the pointee
    // alive for the whole kernel lifetime in v1).
    let prog: &BpfProg = unsafe_edge::slot_prog_ref(ptr);
    interp::run(prog, blob);
    KP_IN_FIRE[cpu].store(false, Ordering::Relaxed);
}

/// The static-site fire: `name` = the site, `args` = the C-ABI integer
/// arguments the instrumented function received (up to 6 land in the
/// blob's argument registers). Idle cost when no kprobe is attached:
/// one relaxed load of KP_ANY.
pub fn fire_static(name: &str, args: &[u64]) {
    if !KP_ANY.load(Ordering::Relaxed) {
        return;
    }
    let Some(site) = site_by_name(name) else {
        return;
    };
    let mut blob = [0u8; layout::CTX_SIZE];
    let mut words: [(usize, u64); 6] = [(0, 0); 6];
    for (i, a) in args.iter().take(6).enumerate() {
        words[i] = (layout::ARG_OFF[i], *a);
    }
    let pc = site_pc(site);
    build_blob(pc, &words, &mut blob);
    fire_blob(site, &blob);
}

/// The ret-probe fire: ctx = pt_regs with `retval` in the arch's
/// return register (the reference's $retval contract).
pub fn fire_ret(name: &str, retval: u64) {
    if !KP_ANY.load(Ordering::Relaxed) {
        return;
    }
    let Some(site) = site_by_name(name) else {
        return;
    };
    let mut blob = [0u8; layout::CTX_SIZE];
    build_blob(
        site_pc(site),
        &[(layout::RET_OFF, retval)],
        &mut blob,
    );
    fire_blob(site, &blob);
}

/// Test bridge: fire a site's prog directly from a fully-built blob
/// (the unit suite pins the ctx layout and the capture path without a
/// syscall round trip). Honors the armed gate + recursion guard.
#[cfg(feature = "unit-test")]
pub fn test_fire_blob(site: u32, blob: &[u8]) {
    fire_blob(site, blob);
}

/// Test bridge: is anything attached + armed on this site?
#[cfg(feature = "unit-test")]
pub fn test_armed(site: u32) -> bool {
    KP_SLOTS
        .iter()
        .find(|s| s.site.load(Ordering::Acquire) == site)
        .map(|s| s.armed.load(Ordering::Acquire) && s.prog.load(Ordering::Relaxed) != 0)
        .unwrap_or(false)
}
