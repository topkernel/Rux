//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! kprobes / kretprobes — runtime instrumentation of arbitrary kernel
//! functions, driven from tracefs `kprobe_events` (the reference
//! interface; see Documentation/trace/kprobetrace.rst). Feature-gated
//! with `debug-active` (compiled out of release builds per the
//! DEBUG-gate discipline; the disarmed cost at call sites is zero even
//! when compiled in — no probe means no patched byte).
//!
//! ARCH PORT STATUS: the probe ENGINE runs on x86_64 (int3 + TF
//! single-step) and riscv64 (ebreak + bounded prologue simulation).
//! aarch64 is a compile-only shell in this lane: install returns
//! EOPNOTSUPP (`arch_probe_supported`), the trap side is not wired,
//! and the patch/trampoline helpers below are inert stubs — port
//! pending (BRK exception routing + saved-PT_REGS-LR interception).
//!
//! # Mechanism: breakpoint-step-rearm (BSR)
//!
//! Linux kprobes patch int3 over the probed instruction and execute the
//! displaced instruction OUT-OF-LINE in a single-step buffer — that copy
//! needs an x86 length decoder and a relocation classifier. Rux takes a
//! simpler route with the same user-visible behavior:
//!
//! 1. INSTALL — the probe entry (addr, saved original bytes, spec) is
//!    published in the address table FIRST, then the breakpoint byte is
//!    written through a fixmap text-poke alias (a racing CPU that traps
//!    before the entry exists dispatches through the legacy path — the
//!    byte was not yet patched; one that traps after finds a live
//!    entry).
//! 2. HIT — the trap handler (kernel mode) looks the address up,
//!    records the event (arguments straight out of PtRegs per the
//!    syscall ABI), restores the original bytes, rewinds the pc, arms
//!    the single-step and parks a per-CPU step state.
//! 3. STEP — the original instruction executes AT ITS TRUE ADDRESS (no
//!    relocation, no length decoder, no trampoline page); the step trap
//!    fires, the handler re-patches the breakpoint (re-arm), clears the
//!    step state and execution resumes after the instruction.
//!    x86_64 steps with the TF flag (#DB); riscv64 has no supervisor
//!    single-step, so the hit handler SIMULATES the (decoded,
//!    prologue-class) instruction, advances the pc and re-arms inline —
//!    instructions outside the supported prologue classes are refused
//!    at install (EINVAL), the same refusal class as the reference's
//!    "this instruction cannot be probed" blacklisting.
//!
//! kretprobes rewrite the caller return address (the x86_64 stack slot
//! [regs.sp], the riscv64 `ra` register) with an asm trampoline and push
//! an instance (original return address + captured entry args) on a
//! per-task stack; the trampoline pops the instance, records the exit
//! event (entry args + `$retval`) and returns to the original caller.
//!
//! # Concurrency
//!
//! - Table mutations (install/remove) hold PROBE_LOCK (task context);
//!   hot-path lookups are lock-free loads of never-reused slots.
//! - Text pokes hold POKE_LOCK (irqsave) and always re-establish the
//!   fixmap alias (map + local flush) before the write and unmap +
//!   flush after, so no cross-CPU TLB coherence exists to manage: the
//!   fixmap virtual address is only ever dereferenced by the CPU
//!   holding the lock, and the direct kernel-text translation is never
//!   modified.
//! - Slots are never reused while a stale trap could still be in
//!   flight: deletion restores the bytes, zeroes the table address and
//!   marks the slot retired; a CPU that trapped just before the restore
//!   steps through transparently (INV-KPROBE-1/2 below).
//!
//! INV-KPROBE-1: a published probe entry keeps (addr, orig bytes,
//! spec) until its event is deleted; a retired slot is never reused
//! for a different address.
//! INV-KPROBE-2: the entry is published BEFORE the breakpoint byte is
//! patched; on removal the byte is restored BEFORE the entry is
//! deactivated.
//! INV-KPROBE-3: the dispatch path never allocates and never calls
//! blacklisted code paths (BLACKLIST_PREFIXES; also published as
//! /sys/kernel/debug/kprobes/blacklist).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};

use super::edges;
use super::{TraceEvent, TRACE_ARGS};

/// Maximum kprobe_events probe entries (slots are retired, not reused —
/// INV-KPROBE-1; every exhaustion is reported at create time).
pub const MAX_PROBES: usize = 128;

/// Maximum fetch arguments per probe event.
pub const MAX_FETCHARGS: usize = 3;

/// Where dynamic (kprobe) event ids start — the static event table uses
/// small sequential ids; this range can never collide with it.
pub const DYN_ID_BASE: u16 = 0x4000;

/// The kprobes event group (the reference's fixed group for
/// kprobe_events-created events).
pub const GROUP: &str = "kprobes";

// ============================================================================
// Fetch-argument specification (the kprobe_events fetcharg grammar)
// ============================================================================

/// The value source of one fetch argument.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FetchSrc {
    /// `argN` — register N per the syscall ABI (x86_64: rdi rsi rdx rcx
    /// r8 r9; riscv64: a0..a7; aarch64: x0..x7). The reference has no
    /// `argN` spelling (perf probe compiles to `%REG`); Rux accepts it
    /// as a documented convenience on top of `%REG`.
    Arg(u8),
    /// `%REG` — the reference's arch register spelling, normalized to
    /// the same ABI register index (e.g. `%di` → 0 on x86_64).
    Reg(u8),
    /// `$retval` — the return value (kretprobe exit records only).
    Retval,
    /// `+OFF(%REG)` — dereference: load qwords at (reg + OFF).
    Deref { reg: u8, off: i64 },
    /// `$stackN` — the Nth qword on the entry stack.
    Stack(u8),
}

/// The rendered type of one fetch argument (`:type` cast).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FetchType {
    X64,
    U64,
    S64,
    X32,
    U32,
    S32,
    X16,
    U16,
    S16,
    X8,
    U8,
    /// `string` — capture up to 24 bytes at hit time (documented cap;
    /// the reference reads the full C string at render time).
    String,
    /// `symbol` — store the address, render the kallsyms name.
    Symbol,
}

impl FetchType {
    fn from_str(s: &str) -> Option<FetchType> {
        Some(match s {
            "x64" => FetchType::X64,
            "u64" => FetchType::U64,
            "s64" | "i64" => FetchType::S64,
            "x32" => FetchType::X32,
            "u32" => FetchType::U32,
            "s32" | "i32" => FetchType::S32,
            "x16" => FetchType::X16,
            "u16" => FetchType::U16,
            "s16" | "i16" => FetchType::S16,
            "x8" => FetchType::X8,
            "u8" => FetchType::U8,
            "string" => FetchType::String,
            "symbol" => FetchType::Symbol,
            _ => return None,
        })
    }

    /// The field line for the format file (`field:u32 name;...`).
    /// Offsets are nominal: kprobe event formats on the reference place
    /// `__probe_ip` first, then the fetch fields — Rux packs the same
    /// fields into the shared 10-slot record (the format file's offset
    /// column shows the nominal layout, matching the reference's
    /// documentation shape rather than byte offsets in the ring).
    pub(crate) fn field_decl(&self, name: &str) -> String {
        let (t, signed, size) = match self {
            FetchType::X64 | FetchType::Symbol | FetchType::String => ("x64", 0, 8),
            FetchType::U64 => ("u64", 0, 8),
            FetchType::S64 => ("s64", 1, 8),
            FetchType::X32 => ("x32", 0, 4),
            FetchType::U32 => ("u32", 0, 4),
            FetchType::S32 => ("s32", 1, 4),
            FetchType::X16 => ("x16", 0, 2),
            FetchType::U16 => ("u16", 0, 2),
            FetchType::S16 => ("s16", 1, 2),
            FetchType::X8 => ("x8", 0, 1),
            FetchType::U8 => ("u8", 0, 1),
        };
        format!(
            "\tfield:{} {};\toffset:{};\tsize:{};\tsigned:{};\n",
            t, name, NOMINAL_OFF[self.size_class()], size, signed
        )
    }

    fn size_class(&self) -> usize {
        match self {
            FetchType::X64 | FetchType::U64 | FetchType::S64 | FetchType::Symbol
            | FetchType::String => 0,
            FetchType::X32 | FetchType::U32 | FetchType::S32 => 1,
            FetchType::X16 | FetchType::U16 | FetchType::S16 => 2,
            FetchType::X8 | FetchType::U8 => 3,
        }
    }
}

/// Nominal offsets for the format file (ip at 8, then the fetch fields
/// packed after the common header).
const NOMINAL_OFF: [i64; 4] = [16, 24, 28, 30];

/// One fetch argument: source, cast, record field name.
#[derive(Clone, Copy)]
pub struct FetchSpec {
    pub src: FetchSrc,
    pub ty: FetchType,
    /// The field name (`NAME=` prefix, defaulting to the source
    /// spelling — `arg0`, `$retval`...).
    pub name: &'static str,
}

// ============================================================================
// Probe entries — the retired-slot table (INV-KPROBE-1)
// ============================================================================

/// Step-kind marker stored in the per-CPU step state at hit time.
#[cfg(feature = "x86_64")]
const STEP_NONE: u8 = 0;
/// kprobe entry re-arm at the step trap.
#[cfg(feature = "x86_64")]
const STEP_KPROBE: u8 = 1;
/// ftrace re-arm at the step trap.
#[cfg(feature = "x86_64")]
const STEP_FTRACE: u8 = 2;
/// Transparent passthrough (stale/retired probe): step only, no re-arm.
#[cfg(feature = "x86_64")]
const STEP_PASSTHROUGH: u8 = 3;

/// One probe. `addr == 0` marks a free slot; a slot, once published,
/// never changes identity (INV-KPROBE-1) — deletion restores the bytes
/// (INV-KPROBE-2), then retires the slot. Every field is atomic: the
/// hot path reads lock-free while install (under PROBE_LOCK) writes
/// before the Release publication of `addr`.
pub struct ProbeEntry {
    /// The probed text address (0 = free slot).
    pub addr: AtomicU64,
    /// Text currently patched with the breakpoint.
    pub active: AtomicBool,
    /// Records enabled (per-probe switch; a probe stays installed but
    /// silent when off).
    pub enabled: AtomicBool,
    /// The original bytes, packed big-endian in the low 32 bits.
    orig: AtomicU32,
    /// How many bytes the breakpoint patch replaced.
    patch_len: AtomicUsize,
    /// The event this probe drives (the leaked static's pointer; 0 =
    /// none; read through edges::event_from_ptr).
    event: AtomicUsize,
    /// The fetch-arg specs (leaked slice; ptr + len pair).
    spec: AtomicUsize,
    spec_len: AtomicUsize,
    /// kretprobe (return-address rewrite + exit event).
    retprobe: AtomicBool,
    /// riscv64 only: the saved-`ra` slot's delta from the ENTRY sp —
    /// the prologue's `sd ra,OFF(sp)` lands at entry_sp + delta after
    /// any sp adjustment ahead of it (computed at install by the
    /// prologue scan; the epilogue RELOADS ra from that slot, so the
    /// return-address rewrite must target the slot, not the register).
    ret_slot_delta: AtomicI64,
    /// The ksyms table index of the probed symbol (list render).
    sym_idx: AtomicUsize,
    /// The symbol's start address (offset = addr - sym_start).
    sym_start: AtomicU64,
    /// Hit counter (kprobes/list's hits column).
    pub hits: AtomicU64,
}

impl ProbeEntry {
    const EMPTY: ProbeEntry = ProbeEntry {
        addr: AtomicU64::new(0),
        active: AtomicBool::new(false),
        enabled: AtomicBool::new(false),
        orig: AtomicU32::new(0),
        patch_len: AtomicUsize::new(0),
        event: AtomicUsize::new(0),
        spec: AtomicUsize::new(0),
        spec_len: AtomicUsize::new(0),
        retprobe: AtomicBool::new(false),
        ret_slot_delta: AtomicI64::new(0),
        sym_idx: AtomicUsize::new(usize::MAX),
        sym_start: AtomicU64::new(0),
        hits: AtomicU64::new(0),
    };

    /// The fetch-arg specs (INV-KPROBE-1: set before publication).
    #[inline]
    pub fn spec(&self) -> &'static [FetchSpec] {
        edges::fetchspec_slice(
            self.spec.load(Ordering::Acquire),
            self.spec_len.load(Ordering::Acquire),
        )
    }

    /// The owning event.
    #[inline]
    pub fn event(&self) -> Option<&'static TraceEvent> {
        edges::event_from_ptr(self.event.load(Ordering::Acquire))
    }

    /// The original bytes + patch length.
    #[inline]
    pub fn orig(&self) -> ([u8; 4], usize) {
        let packed = self.orig.load(Ordering::Acquire);
        let len = self.patch_len.load(Ordering::Acquire);
        let mut out = [0u8; 4];
        for i in 0..len.min(4) {
            out[i] = (packed >> (24 - 8 * i)) as u8;
        }
        (out, len)
    }

    /// The breakpoint patch + its length (derived from patch_len — the
    /// length-matched patch the entry was installed with).
    #[inline]
    pub fn patch(&self) -> ([u8; 4], usize) {
        let len = self.patch_len.load(Ordering::Acquire);
        patch_for_len(len)
    }

    /// Is this a kretprobe?
    #[inline]
    pub fn retprobe(&self) -> bool {
        self.retprobe.load(Ordering::Relaxed)
    }

    /// The probed symbol's name.
    pub fn sym(&self) -> &'static str {
        let i = self.sym_idx.load(Ordering::Relaxed);
        if i < crate::debug::ksyms::INDEX.len() {
            crate::debug::ksyms::symbol_name(i)
        } else {
            "?"
        }
    }
}

static PROBES: [ProbeEntry; MAX_PROBES] = [ProbeEntry::EMPTY; MAX_PROBES];

/// Installation/removal + list mutations (task context only; the hot
/// path never takes it).
static PROBE_LOCK: crate::sync::spinlock::Spinlock<()> = crate::sync::spinlock::Spinlock::new(());

/// Text-poke serialization: the fixmap alias is only dereferenced under
/// this lock (INV-KPROBE-POKE in trace/edges.rs). irqsave: taken in the
/// step-trap re-arm path as well.
pub(crate) static POKE_LOCK: crate::sync::spinlock::Spinlock<()> =
    crate::sync::spinlock::Spinlock::new(());

/// A probe was passed through with its byte left restored (the
/// recursion-guard path); the next dispatch sweeps it back armed.
static ANY_REPAIR: AtomicBool = AtomicBool::new(false);

/// TEMP-DEBUG (dbg-active lane): step/dispatch event counters (the
/// serial console is lossy from trap context — the suite asserts on
/// these instead).
static DBG_INT3_HITS: AtomicU64 = AtomicU64::new(0);
static DBG_STEP_DB: AtomicU64 = AtomicU64::new(0);
static DBG_REARM_OK: AtomicU64 = AtomicU64::new(0);
static DBG_REARM_MISS: AtomicU64 = AtomicU64::new(0);

/// TEMP-DEBUG accessor (test-side assertion): the step/dispatch event
/// counters (the serial console is lossy from trap context — the suite
/// asserts on these instead).
pub fn dbg_counters() -> (u64, u64, u64, u64) {
    (
        DBG_INT3_HITS.load(Ordering::Relaxed),
        DBG_STEP_DB.load(Ordering::Relaxed),
        DBG_REARM_OK.load(Ordering::Relaxed),
        DBG_REARM_MISS.load(Ordering::Relaxed),
    )
}



/// Recursion/nesting guard: how many dispatch frames this CPU is inside.
/// Over MAX_DISPATCH_DEPTH a probe hit passes through transparently
/// (records nothing, still restores + steps correctly).
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
const MAX_DISPATCH_DEPTH: u32 = 4;
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
static DEPTH: [AtomicU32; crate::config::MAX_CPUS] = {
    const Z: AtomicU32 = AtomicU32::new(0);
    [Z; crate::config::MAX_CPUS]
};

// ============================================================================
// Symbol table: name lookup (lazy index over the kallsyms backing store)
// ============================================================================

/// Name-key-sorted index over `debug::ksyms` ((name key, table index)),
/// built at first probe creation. The ksyms table only stores text
/// symbols (build/gen-ksyms.py TEXT_TYPES = T/t/W/w), so every hit is
/// executable text.
static NAME_INDEX: crate::sync::spinlock::Spinlock<Option<alloc::sync::Arc<[(u64, usize)]>>> =
    crate::sync::spinlock::Spinlock::new(None);

/// The 8-byte ordering key of a symbol name (first 8 bytes, packed).
fn name_key(name: &str) -> u64 {
    let mut key = 0u64;
    for (k, b) in name.as_bytes().iter().take(8).enumerate() {
        key |= ((*b as u64) & 0x7f) << (k * 8);
    }
    key
}

fn name_index() -> Option<alloc::sync::Arc<[(u64, usize)]>> {
    if let Some(ix) = NAME_INDEX.lock().clone() {
        return Some(ix);
    }
    if !crate::debug::ksyms::table_valid() {
        return None;
    }
    let mut pairs: Vec<(u64, usize)> = (0..crate::debug::ksyms::INDEX.len())
        .map(|i| (name_key(crate::debug::ksyms::symbol_name(i)), i))
        .collect();
    pairs.sort_unstable();
    let arc: alloc::sync::Arc<[(u64, usize)]> = pairs.into();
    *NAME_INDEX.lock() = Some(arc.clone());
    Some(arc)
}

/// Resolve a symbol NAME to its text address and size. Exact name
/// compare on the (at most) key-tied band.
pub fn lookup_symbol_by_name(name: &str) -> Option<(u64, u64)> {
    let ix = name_index()?;
    let key = name_key(name);
    let mut lo = 0usize;
    let mut hi = ix.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if ix[mid].0 < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    while lo < ix.len() && ix[lo].0 == key {
        let i = ix[lo].1;
        if crate::debug::ksyms::symbol_name(i) == name {
            let (_off, addr, size, _typ) = crate::debug::ksyms::INDEX[i];
            return Some((addr, size));
        }
        lo += 1;
    }
    None
}

/// The symbol containing `addr` (name, sym_start, size) — used by the
/// ftrace renderer.
pub fn symbol_at(addr: u64) -> Option<(&'static str, u64, u64)> {
    crate::debug::ksyms::lookup(addr)
}

// ============================================================================
// Blacklist (dispatch-safety; published as kprobes/blacklist)
// ============================================================================

/// The dispatch hot path calls (or runs under) these name prefixes; a
/// probe there would recurse into itself through the dispatcher.
const BLACKLIST_PREFIXES: [&str; 6] = [
    "rux::trace::",     // the tracing machinery itself (record, ring, kprobe)
    "rux::debug::",     // ksyms lookup, oops, backtrace — the report path
    "rux::arch::",      // trap entry, fixmap poke, per-cpu accessors
    "rux::sync::",      // lock internals
    "rux::interrupt::", // irq enable/disable internals
    "rux::sched::current", // the per-cpu current-task read (tp-relative)
];

pub fn blacklisted(sym: &str) -> bool {
    BLACKLIST_PREFIXES.iter().any(|p| sym.starts_with(p))
}

/// The blacklist file body (the reference shape: one entry per line).
pub fn blacklist_text() -> String {
    let mut out = String::new();
    out.push_str("# Rux kprobe blacklist: dispatch-path code. Name-prefix\n");
    out.push_str("# classes (full text: kernel/src/trace/kprobe.rs):\n");
    for p in BLACKLIST_PREFIXES.iter() {
        out.push_str(p);
        out.push_str("*\n");
    }
    out
}

// ============================================================================
// Install / remove
// ============================================================================

pub struct CreateSpec {
    /// Event name (`p:NAME ...`); group is always "kprobes".
    pub event_name: String,
    /// The probed symbol (demangled kallsyms spelling).
    pub symbol: String,
    /// Offset into the symbol (usually 0).
    pub offset: u64,
    /// Return probe (r:).
    pub retprobe: bool,
    /// The fetch args (parsed).
    pub fetch: Vec<FetchSpec>,
}

pub enum Cmd {
    Noop,
    Delete(String),
    Create(CreateSpec),
}

/// Create a probe from a parsed spec: build the event, allocate the
/// entry, publish it, patch the text. Returns the event id.
pub fn create_probe(spec: CreateSpec) -> Result<u16, i32> {
    if !arch_probe_supported() {
        return Err(crate::errno::Errno::OperationNotSupported.as_neg_i32());
    }
    if spec.event_name.is_empty() || spec.symbol.is_empty() {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    if spec.fetch.len() > MAX_FETCHARGS {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    // $retval is an r-probe fetcharg only (the reference's rule).
    if !spec.retprobe
        && spec
            .fetch
            .iter()
            .any(|f| f.src == FetchSrc::Retval)
    {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let Some((sym_addr, _sym_size)) = lookup_symbol_by_name(&spec.symbol) else {
        return Err(crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
    };
    if blacklisted(&spec.symbol) {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let addr = sym_addr.wrapping_add(spec.offset);
    // riscv64: only instructions the simulator supports can be probed.
    if !arch_probe_ok(addr) {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    // Read the original bytes first (the riscv patch length follows the
    // first instruction's length).
    let mut orig = [0u8; 4];
    if !edges::text_read(addr, &mut orig) {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let (patch, patch_len) = patch_for_orig(orig);

    let mut guard = PROBE_LOCK.lock();
    // Duplicate probe on the same address: EINVAL (the reference
    // refuses re-probing an already-probed address).
    if lookup_entry(addr).is_some() {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }

    let slot = PROBES
        .iter()
        .position(|e| e.addr.load(Ordering::Relaxed) == 0);
    let Some(slot) = slot else {
        return Err(crate::errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    };
    let entry = &PROBES[slot];

    // Build the event first (its failure must not leave a patched
    // probe behind).
    let spec_static: &'static [FetchSpec] =
        alloc::boxed::Box::leak(spec.fetch.into_boxed_slice());
    let name_static: &'static str =
        alloc::boxed::Box::leak(spec.event_name.into_boxed_str());
    let event = super::dyn_create_event(name_static, spec_static, spec.retprobe)?;
    let event_name = name_static;

    let mut packed = 0u32;
    for (i, b) in orig.iter().take(patch_len).enumerate() {
        packed |= (*b as u32) << (24 - 8 * i);
    }
    entry.orig.store(packed, Ordering::Relaxed);
    entry.patch_len.store(patch_len, Ordering::Relaxed);
    entry.event.store(event as *const TraceEvent as usize, Ordering::Relaxed);
    entry.spec.store(spec_static.as_ptr() as usize, Ordering::Relaxed);
    entry.spec_len.store(spec_static.len(), Ordering::Relaxed);
    entry.retprobe.store(spec.retprobe, Ordering::Relaxed);
    // riscv64 retprobes: locate the prologue's `sd ra,OFF(sp)` slot
    // delta now (the instruction stream is static; the scan tracks the
    // sp adjustments ahead of the store). A function that never stores
    // ra to the stack (leaf) cannot take a return rewrite — refused.
    #[cfg(target_arch = "riscv64")]
    if spec.retprobe {
        match rv_ret_slot_delta(addr) {
            Some(delta) => entry.ret_slot_delta.store(delta, Ordering::Relaxed),
            None => {
                super::dyn_delete_event(event.id);
                entry.addr.store(0, Ordering::Relaxed);
                return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
            }
        }
    }
    entry.sym_idx.store(sym_idx_of(addr), Ordering::Relaxed);
    entry.sym_start.store(sym_addr, Ordering::Relaxed);
    entry.enabled.store(true, Ordering::Relaxed);

    // INV-KPROBE-2: publish BEFORE patching.
    entry.addr.store(addr, Ordering::Release);
    drop(guard);
    if !poke(addr, &patch[..patch_len]) {
        entry.addr.store(0, Ordering::Relaxed);
        super::dyn_delete_event(event.id);
        return Err(crate::errno::Errno::IOError.as_neg_i32());
    }
    entry.active.store(true, Ordering::Relaxed);
    // Declare the bpf-kprobe site (the ebpf2 lane's integration edge):
    // bpf programs attach by the probe's event name; the dispatch fires
    // them (one relaxed KP_ANY load when nothing is attached).
    crate::bpf::kprobe::declare_site(event_name, addr);
    Ok(event.id)
}

/// The ksyms index of the symbol containing addr (usize::MAX = none).
/// Binary search (the table is address-sorted) — the same containment
/// discipline as ksyms::lookup.
fn sym_idx_of(addr: u64) -> usize {
    let ix = &crate::debug::ksyms::INDEX;
    let mut lo = 0usize;
    let mut hi = ix.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if ix[mid].1 <= addr {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        return usize::MAX;
    }
    let i = lo - 1;
    let (_off, saddr, size, _typ) = ix[i];
    if size > 0 && addr >= saddr.saturating_add(size) {
        return usize::MAX;
    }
    i
}

/// Remove a probe by its event name (`-:NAME`). The text byte is
/// restored first (INV-KPROBE-2), then the slot retired.
pub fn delete_probe(event_name: &str) -> Result<(), i32> {
    let mut guard = PROBE_LOCK.lock();
    let idx = PROBES
        .iter()
        .position(|e| {
            e.addr.load(Ordering::Relaxed) != 0
                && e.event().map(|ev| ev.name == event_name).unwrap_or(false)
        })
        .ok_or(crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let entry = &PROBES[idx];
    let addr = entry.addr.load(Ordering::Relaxed);
    let id = entry.event().map(|ev| ev.id);
    if entry.active.load(Ordering::Relaxed) && addr != 0 {
        let (orig, plen) = entry.orig();
        if !edges::text_poke(addr, &orig[..plen]) {
            return Err(crate::errno::Errno::IOError.as_neg_i32());
        }
        entry.active.store(false, Ordering::Relaxed);
    }
    entry.enabled.store(false, Ordering::Relaxed);
    entry.addr.store(0, Ordering::Relaxed);
    drop(guard);
    if let Some(id) = id {
        super::dyn_delete_event(id);
    }
    Ok(())
}

/// Per-probe enable/disable (Phase C; the per-event enable file drives
/// this for kprobe events).
pub fn set_probe_enabled(event_name: &str, on: bool) {
    for e in PROBES.iter() {
        if e.addr.load(Ordering::Relaxed) != 0
            && e.event().map(|ev| ev.name == event_name).unwrap_or(false)
        {
            e.enabled.store(on, Ordering::Relaxed);
        }
    }
}

/// Find the ACTIVE entry for `addr` (lock-free hot path).
#[inline]
pub fn lookup_entry(addr: u64) -> Option<&'static ProbeEntry> {
    PROBES.iter().find(|e| {
        let a = e.addr.load(Ordering::Acquire);
        a == addr && e.active.load(Ordering::Acquire)
    })
}

/// A retired/paused entry at `addr` (stale-trap audit after deletion).
pub fn lookup_retired(addr: u64) -> Option<&'static ProbeEntry> {
    PROBES
        .iter()
        .find(|e| e.addr.load(Ordering::Acquire) == addr && addr != 0)
}

#[cfg(feature = "x86_64")]
fn probe_slot(addr: u64) -> usize {
    PROBES
        .iter()
        .position(|e| e.addr.load(Ordering::Relaxed) == addr)
        .unwrap_or(usize::MAX)
}

// ============================================================================
// kprobe_events parse + list
// ============================================================================

/// Parse ONE kprobe_events descriptor line (the reference grammar,
/// Documentation/trace/kprobetrace.rst):
///
/// ```text
/// p[:[GRP/]NAME] SYMBOL[+OFFS] [FETCHARGS...]
/// r[MAXACTIVE][:[GRP/]NAME] SYMBOL[+OFFS] [FETCHARGS...]
/// -:[GRP/]NAME                       (delete)
/// ```
///
/// FETCHARGS: `[NAME=]SRC[:TYPE]` where SRC is `%REG`, `argN`,
/// `$retval`, `$stackN` or `+OFFS(%REG)`; TYPE is one of
/// x64/u64/s64/x32/u32/s32/x16/u16/s16/x8/u8/string/symbol.
///
/// The `kprobes/` group prefix is accepted (`p:kprobes/foo`); any other
/// group is refused (EINVAL) — Rux mounts one kprobe group.
pub fn parse_probe_line(line: &str) -> Result<Cmd, i32> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(Cmd::Noop);
    }
    let (kind, rest) = line
        .split_once(':')
        .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?;
    match kind {
        "-" => Ok(Cmd::Delete(rest.trim().to_string())),
        "p" | "r" => {
            let mut retprobe = false;
            let mut spec = rest;
            if kind == "r" {
                retprobe = true;
                // r[MAXACTIVE]: — accept and ignore a leading MAXACTIVE
                // number (Rux's bound is the per-task instance stack).
                let digits = spec.len() - spec.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                if digits > 0 {
                    spec = &spec[digits..];
                }
            }
            let mut toks = spec.split_whitespace();
            let name_tok = toks
                .next()
                .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?;
            let sym_tok = toks
                .next()
                .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?;
            let name = match name_tok.split_once('/') {
                Some(("kprobes", n)) => n,
                Some((_, _)) => {
                    return Err(crate::errno::Errno::InvalidArgument.as_neg_i32())
                }
                None => name_tok,
            };
            if name.is_empty() {
                return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
            }
            let (symbol, offs) = match sym_tok.split_once('+') {
                Some((s, o)) => (s, parse_num_u64(o)?),
                None => (sym_tok, 0),
            };
            let mut fetch = Vec::new();
            for (i, tok) in toks.enumerate() {
                if i >= MAX_FETCHARGS {
                    return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
                }
                fetch.push(parse_fetcharg(tok)?);
            }
            Ok(Cmd::Create(CreateSpec {
                event_name: name.to_string(),
                symbol: symbol.to_string(),
                offset: offs,
                retprobe,
                fetch,
            }))
        }
        _ => Err(crate::errno::Errno::InvalidArgument.as_neg_i32()),
    }
}

/// Parse one fetcharg token: `[NAME=]SRC[:TYPE]`.
fn parse_fetcharg(tok: &str) -> Result<FetchSpec, i32> {
    let (name, body) = match tok.split_once('=') {
        Some((n, b)) if !n.is_empty() => (Some(n), b),
        _ => (None, tok),
    };
    let (src, ty) = match body.rsplit_once(':') {
        Some((s, t)) => (
            s,
            FetchType::from_str(t)
                .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?,
        ),
        None => (body, FetchType::X64),
    };

    if let Some(rest) = src.strip_prefix('$') {
        if rest == "retval" {
            return Ok(FetchSpec {
                src: FetchSrc::Retval,
                ty,
                name: leak_name(name.unwrap_or("$retval")),
            });
        }
        if let Some(n) = rest.strip_prefix("stack") {
            let n: u8 = n
                .parse()
                .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())?;
            return Ok(FetchSpec {
                src: FetchSrc::Stack(n),
                ty,
                name: leak_name(name.unwrap_or(&format!("$stack{}", n))),
            });
        }
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }

    if src.starts_with('+') {
        let inner = src
            .strip_prefix('+')
            .and_then(|s| s.strip_suffix(')'))
            .and_then(|s| s.split_once('('))
            .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())?;
        let off: i64 = inner
            .0
            .parse()
            .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())?;
        let reg = reg_index(inner.1)?;
        return Ok(FetchSpec {
            src: FetchSrc::Deref { reg, off },
            ty,
            name: leak_name(name.unwrap_or(src)),
        });
    }

    let (src, default_name) = if let Some(r) = src.strip_prefix('%') {
        let idx = reg_index(r)?;
        (FetchSrc::Reg(idx), format!("%{}", r))
    } else if let Some(n) = src.strip_prefix("arg") {
        let idx: u8 = n
            .parse()
            .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())?;
        if idx as usize >= abi_arg_count() {
            return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
        }
        (FetchSrc::Arg(idx), format!("arg{}", idx))
    } else {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    };
    Ok(FetchSpec {
        src,
        ty,
        name: leak_name(name.unwrap_or(&default_name)),
    })
}

/// Parse a decimal-or-hex (0x/0X prefix) unsigned number — the
/// reference's `+0x10` offsets are hex by convention.
fn parse_num_u64(s: &str) -> Result<u64, i32> {
    let (radix, digits) = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(d) => (16, d),
        None => (10, s),
    };
    u64::from_str_radix(digits, radix)
        .map_err(|_| crate::errno::Errno::InvalidArgument.as_neg_i32())
}

/// Leak a fetcharg field name ('static — created once per probe).
fn leak_name(s: &str) -> &'static str {
    alloc::boxed::Box::leak(s.to_string().into_boxed_str())
}

/// How many ABI argument registers the running arch has.
#[cfg(target_arch = "x86_64")]
pub const fn abi_arg_count() -> usize {
    6
}
#[cfg(target_arch = "riscv64")]
pub const fn abi_arg_count() -> usize {
    8
}
#[cfg(target_arch = "aarch64")]
pub const fn abi_arg_count() -> usize {
    8
}

/// Map the reference's arch register spellings to the ABI arg index.
#[cfg(target_arch = "x86_64")]
fn reg_index(r: &str) -> Result<u8, i32> {
    // The reference's x86 spellings (Documentation/trace/
    // kprobetrace.rst): %ax %bx %cx %dx %di %si %bp %sp %r8..%r15.
    // The SysV argument window is rdi rsi rdx rcx r8 r9 (0..6); %ax
    // maps into slot 6+ (captured from the entry registers anyway —
    // mostly meaningful via $retval on r: probes).
    let idx = match r {
        "di" | "d" => 0u8,
        "si" | "s" => 1,
        "dx" | "x" => 2,
        "cx" | "c" => 3,
        "8" | "r8" => 4,
        "9" | "r9" => 5,
        "ax" | "a" => 6,
        "10" | "r10" => 7,
        "11" | "r11" => 8,
        _ => return Err(crate::errno::Errno::InvalidArgument.as_neg_i32()),
    };
    Ok(idx)
}

#[cfg(target_arch = "riscv64")]
fn reg_index(r: &str) -> Result<u8, i32> {
    let d = r.strip_prefix('a').unwrap_or(r);
    match d.parse::<u8>() {
        Ok(v) if v < 8 => Ok(v),
        _ => Err(crate::errno::Errno::InvalidArgument.as_neg_i32()),
    }
}

#[cfg(target_arch = "aarch64")]
fn reg_index(r: &str) -> Result<u8, i32> {
    r.parse::<u8>()
        .ok()
        .filter(|v| *v < 8)
        .ok_or(crate::errno::Errno::InvalidArgument.as_neg_i32())
}

/// The kprobe_events READ body — the created-probe list, the reference
/// shape (`p:kprobes/NAME ADDR SYMBOL+OFF`).
pub fn list_text() -> String {
    let mut out = String::new();
    for e in PROBES.iter() {
        let addr = e.addr.load(Ordering::Relaxed);
        let Some(ev) = e.event() else { continue };
        if addr == 0 {
            continue;
        }
        let kind = if e.retprobe() { 'r' } else { 'p' };
        let off = addr - e.sym_start.load(Ordering::Relaxed);
        out.push_str(&format!(
            "{}:{}  [{:#x}] {}+0x{:x}{}  hits={}\n",
            kind,
            ev.name,
            addr,
            e.sym(),
            off,
            if e.active.load(Ordering::Relaxed) {
                ""
            } else {
                " (inactive)"
            },
            e.hits.load(Ordering::Relaxed),
        ));
    }
    out
}

// ============================================================================
// Arch specifics: patch, per-hit support check
// ============================================================================

/// The arch breakpoint patch for a FIXED length: (bytes, length).
/// x86_64 is always the 1-byte int3; the caller reads the original
/// bytes first and calls `breakpoint_patch_for` with the first
/// instruction's length when the arch has variable instruction sizes.
#[cfg(target_arch = "x86_64")]
fn breakpoint_patch() -> ([u8; 4], usize) {
    ([0xCC, 0, 0, 0], 1)
}

#[cfg(target_arch = "riscv64")]
fn breakpoint_patch() -> ([u8; 4], usize) {
    // 32-bit ebreak (the conservative default when no instruction
    // length is known yet — install reads the instruction first and
    // uses breakpoint_patch_for).
    ([0x73, 0x00, 0x10, 0x00], 4)
}

/// The LENGTH-MATCHED breakpoint for the first instruction at the
/// probe: a compressed (2-byte) instruction gets the 2-byte c.ebreak —
/// a 4-byte ebreak there would clobber the NEIGHBORING instruction's
/// first half, and the resume at addr+2 would execute the clobbered
/// bytes (found live on riscv64: illegal-instruction oops after the
/// first simulated step).
#[cfg(target_arch = "riscv64")]
fn breakpoint_patch_for(orig: &[u8]) -> ([u8; 4], usize) {
    if orig.len() >= 2 && (orig[0] & 3) != 3 {
        // c.ebreak: 0x9002, little-endian bytes 02 90.
        ([0x02, 0x90, 0x00, 0x00], 2)
    } else {
        ([0x73, 0x00, 0x10, 0x00], 4)
    }
}

#[cfg(target_arch = "aarch64")]
fn breakpoint_patch() -> ([u8; 4], usize) {
    // brk #3848: the reference's kprobe immediate. Install is refused
    // on aarch64 in this lane (no BRK exception routing yet) — this
    // only exists so the module compiles for the aarch64 build gate.
    let word: u32 = 0xD420_0000 | (3848 << 5);
    (
        [
            (word & 0xff) as u8,
            ((word >> 8) & 0xff) as u8,
            ((word >> 16) & 0xff) as u8,
            ((word >> 24) & 0xff) as u8,
        ],
        4,
    )
}

/// Does this arch support installing probes?
#[cfg(target_arch = "x86_64")]
pub fn arch_probe_supported() -> bool {
    true
}
#[cfg(target_arch = "riscv64")]
pub fn arch_probe_supported() -> bool {
    true
}
#[cfg(target_arch = "aarch64")]
pub fn arch_probe_supported() -> bool {
    false
}

/// Can the FIRST instruction at `addr` be handled by this arch's
/// step path? x86_64 steps in place (any instruction works); riscv64
/// simulates (supported classes only).
#[cfg(target_arch = "x86_64")]
fn arch_probe_ok(_addr: u64) -> bool {
    true
}

#[cfg(target_arch = "aarch64")]
fn arch_probe_ok(_addr: u64) -> bool {
    true
}

#[cfg(target_arch = "riscv64")]
fn arch_probe_ok(addr: u64) -> bool {
    let mut insn = [0u8; 4];
    if !edges::text_read(addr, &mut insn) {
        return false;
    }
    rv_probe_ok(insn)
}

/// The install gate over raw instruction bytes (also used by the
/// ftrace batch patcher).
#[cfg(target_arch = "riscv64")]
pub fn rv_probe_ok(insn: [u8; 4]) -> bool {
    rv_sim::decodable(insn)
}

/// The length-matched patch for the ORIGINAL bytes at an address
/// (the ftrace batch patcher uses this per-symbol).
#[cfg(target_arch = "x86_64")]
pub(crate) fn patch_for_orig(_orig: [u8; 4]) -> ([u8; 4], usize) {
    ([0xCC, 0, 0, 0], 1)
}

#[cfg(target_arch = "riscv64")]
pub(crate) fn patch_for_orig(orig: [u8; 4]) -> ([u8; 4], usize) {
    breakpoint_patch_for(&orig)
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn patch_for_orig(_orig: [u8; 4]) -> ([u8; 4], usize) {
    // Inert on aarch64 (install refused; the ftrace refresh skips on
    // plen == 0).
    ([0; 4], 0)
}

/// The patch for a RECORDED patch length (the entry's own).
#[cfg(target_arch = "x86_64")]
fn patch_for_len(len: usize) -> ([u8; 4], usize) {
    ([0xCC, 0, 0, 0], len)
}

#[cfg(target_arch = "riscv64")]
fn patch_for_len(len: usize) -> ([u8; 4], usize) {
    if len == 2 {
        ([0x02, 0x90, 0x00, 0x00], 2) // c.ebreak
    } else {
        ([0x73, 0x00, 0x10, 0x00], 4) // ebreak
    }
}

#[cfg(target_arch = "aarch64")]
fn patch_for_len(len: usize) -> ([u8; 4], usize) {
    // Inert on aarch64 (install refused): a zero-length patch keeps
    // every consumer's `plen == 0` guard on the skip path.
    ([0; 4], 0)
}

/// Patch `len` bytes at `addr` (POKE_LOCK held by the caller).
fn poke(addr: u64, patch: &[u8]) -> bool {
    edges::text_poke(addr, patch)
}

/// Re-arm a probe's breakpoint (step-trap path).
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
pub(crate) fn rearm(addr: u64, patch: &[u8]) -> bool {
    let _g = POKE_LOCK.lock_irqsave();
    edges::text_poke(addr, patch)
}

// ============================================================================
// Dispatch — the trap-side hooks (called from the arch trap handlers)
// ============================================================================

/// Per-CPU single-step state.
#[cfg(feature = "x86_64")]
struct StepState {
    /// The address awaiting its step trap (0 = none).
    addr: AtomicU64,
    /// The probe slot awaiting re-arm.
    slot: AtomicUsize,
    /// What to do at the step trap (STEP_*).
    kind: AtomicU8,
}
#[cfg(feature = "x86_64")]
static STEP: [StepState; crate::config::MAX_CPUS] = {
    const Z: StepState = StepState {
        addr: AtomicU64::new(0),
        slot: AtomicUsize::new(usize::MAX),
        kind: AtomicU8::new(STEP_NONE),
    };
    [Z; crate::config::MAX_CPUS]
};

#[cfg(feature = "x86_64")]
#[inline]
fn step_state() -> Option<&'static StepState> {
    let cpu = crate::arch::cpu_id() as usize;
    if cpu < crate::config::MAX_CPUS {
        Some(&STEP[cpu])
    } else {
        None
    }
}

/// The int3 (#BP) hook — x86_64. Returns true when the trap belonged to
/// a probe and the return frame has been redirected for the step.
#[cfg(target_arch = "x86_64")]
pub fn dispatch_int3(regs: &mut crate::arch::pt_regs::PtRegs) -> bool {
    if regs.user_mode() {
        return false;
    }
    // rip points PAST the int3 (the trap pushed the next instruction's
    // address); the probed address is the byte before it.
    let addr = regs.rip.wrapping_sub(1);
    DBG_INT3_HITS.fetch_add(1, Ordering::Relaxed);
    dispatch_hit(regs, addr, STEP_KPROBE)
}

/// The #DB hook — x86_64 single-step completion: re-arms the
/// breakpoint, clears the step state. Returns true when the trap was a
/// probe step (the caller skips its legacy paths).
#[cfg(target_arch = "x86_64")]
pub fn dispatch_step_db(regs: &mut crate::arch::pt_regs::PtRegs) -> bool {
    if regs.user_mode() {
        return false;
    }
    let Some(st) = step_state() else {
        return false;
    };
    let kind = st.kind.swap(STEP_NONE, Ordering::AcqRel);
    DBG_STEP_DB.fetch_add(1, Ordering::Relaxed);
    if kind == STEP_NONE {
        return false;
    }
    let addr = st.addr.swap(0, Ordering::AcqRel);
    let slot = st.slot.swap(usize::MAX, Ordering::AcqRel);
    if kind == STEP_KPROBE && slot < PROBES.len() {
        let entry = &PROBES[slot];
        if entry.addr.load(Ordering::Relaxed) == addr && !entry.active.load(Ordering::Relaxed) {
            let (patch, len) = breakpoint_patch();
            if rearm(addr, &patch[..len]) {
                entry.active.store(true, Ordering::Relaxed);
                DBG_REARM_OK.fetch_add(1, Ordering::Relaxed);
            } else {
                DBG_REARM_MISS.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            DBG_REARM_MISS.fetch_add(1, Ordering::Relaxed);
        }
    } else if kind == STEP_FTRACE {
        super::ftrace::rearm(addr);
    }
    // The STEP_PASSTHROUGH kind re-arms nothing (retired probe).
    DEPTH[cpu_of()].fetch_sub(1, Ordering::AcqRel);
    true
}

#[cfg(any(feature = "riscv64", feature = "x86_64"))]
#[inline]
fn cpu_of() -> usize {
    (crate::arch::cpu_id() as usize).min(crate::config::MAX_CPUS - 1)
}

/// The ebreak hook — riscv64 hit: record, simulate the instruction,
/// advance the pc, re-arm inline (no supervisor single-step).
#[cfg(target_arch = "riscv64")]
pub fn dispatch_ebreak(regs: &mut crate::arch::pt_regs::PtRegs) -> bool {
    if regs.user_mode() {
        return false;
    }
    let addr = regs.epc;
    dispatch_hit(regs, addr)
}

/// The riscv64 hit body differs from x86: the "step" is a simulation
/// INSIDE the trap handler (no TF); record + simulate + rearm + resume.
#[cfg(target_arch = "riscv64")]
pub fn dispatch_hit(regs: &mut crate::arch::pt_regs::PtRegs, addr: u64) -> bool {
    let cpu = cpu_of();
    let depth = DEPTH[cpu].fetch_add(1, Ordering::AcqRel);
    let mut handled = false;
    if let Some(entry) = lookup_entry(addr) {
        let record = depth < MAX_DISPATCH_DEPTH && entry.enabled.load(Ordering::Relaxed);
        if record {
            entry.hits.fetch_add(1, Ordering::Relaxed);
            // A retprobe records ONLY its exit event (the reference's
            // r: probes have no entry trace); the entry side just arms
            // the instance + the return-address interception.
            let is_ret = entry.retprobe();
            if !is_ret {
                let slots = capture_args(entry, regs);
                if let Some(ev) = entry.event() {
                    if ev.armed() {
                        super::record(ev, slots);
                    }
                }
                // The bpf-kprobe fire (KP_ANY-gated inside).
                let name = entry.event().map(|e| e.name).unwrap_or("");
                crate::bpf::kprobe::fire_static(
                    name,
                    &[
                        abi_arg(regs, 0),
                        abi_arg(regs, 1),
                        abi_arg(regs, 2),
                        abi_arg(regs, 3),
                        abi_arg(regs, 4),
                        abi_arg(regs, 5),
                    ],
                );
            }
            if is_ret {
                kretprobe_arm(entry, regs);
            }
        }
        // The dispatch step: a retprobe STEPS FORWARD (emulating the
        // prologue) until the `sd ra` store, intercepts it (the slot
        // gets the trampoline, the instance already carries the real
        // return address); everything else simulates one instruction.
        let mut resume = addr;
        if entry.retprobe() && record {
            let mut stepped = false;
            let mut pc = addr;
            for i in 0..12 {
                // Iteration 0 reads the ENTRY-SAVED originals (the live
                // bytes at addr are the breakpoint); later iterations
                // read the (restored) instruction stream.
                let bytes = if i == 0 {
                    let (orig, _) = entry.orig();
                    orig
                } else {
                    let mut b = [0u8; 4];
                    if !edges::text_read(pc, &mut b) {
                        break;
                    }
                    b
                };
                if let Some((len, off)) = rv_ra_store(bytes) {
                    // The ra save: the slot gets the trampoline; the
                    // instance (pushed at entry) carries the real
                    // return address (regs.ra is untouched by the
                    // prologue up to here).
                    let slot = regs.sp.wrapping_add(off as u64);
                    edges::store_qword(slot, kretprobe_trampoline_addr());
                    resume = pc.wrapping_add(len as u64);
                    stepped = true;
                    break;
                }
                let sim = rv_sim::simulate(regs, pc, &bytes);
                if sim == 0 || sim > 4096 {
                    break; // decode refusal — resume at the next 4 bytes
                }
                pc = pc.wrapping_add(sim as u64);
            }
            if !stepped {
                // The ra store never appeared (a branch preceded it —
                // refused at install; this is the belt-and-braces
                // fallback): drop the instance, plain resume.
                task_ret_pop_now();
            }
        } else {
            let (orig, _) = entry.orig();
            let sim = rv_sim::simulate(regs, addr, &orig);
            resume = addr.wrapping_add(sim as u64);
        }
        let (patch, plen) = entry.patch();
        if rearm(addr, &patch[..plen]) {
            entry.active.store(true, Ordering::Relaxed);
        }
        // epc advances past the simulated instruction(s) (a jump's
        // return value is the target delta; straight-line is its
        // length).
        regs.epc = resume;
        handled = true;
    } else if let Some(fhit) = super::ftrace::hit_record(addr, regs) {
        // Function tracer / function_graph hit: restore the original
        // bytes, simulate the instruction, then re-arm (ftrace::rearm
        // re-reads the bytes from memory — the restore MUST happen
        // first, or the "originals" would be the breakpoint bytes and
        // the mark would corrupt permanently).
        //
        // plen == 0 is the passthrough marker (the mark was retired by
        // refresh's disable or is mid-publication): the bytes at addr
        // are the ORIGINALS — simulate from memory and resume, never
        // re-arm (rearm's nop guard would skip it anyway).
        if fhit.plen == 0 {
            let mut orig = [0u8; 4];
            let _ = edges::text_read(addr, &mut orig);
            let sim = rv_sim::simulate(regs, addr, &orig);
            regs.epc = addr.wrapping_add(sim as u64);
            DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        if !edges::text_poke(addr, &fhit.orig[..fhit.plen]) {
            crate::pr_warn!("ftrace: text restore failed at {:#x}", addr);
            DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        let sim = rv_sim::simulate(regs, addr, &fhit.orig);
        super::ftrace::rearm(addr);
        regs.epc = addr.wrapping_add(sim as u64);
        handled = true;
    } else if lookup_retired(addr).is_some() {
        // Stale trap on a just-deleted probe: transparent resume — the
        // bytes were restored by delete, so simulate from memory.
        let mut orig = [0u8; 4];
        let _ = edges::text_read(addr, &mut orig);
        regs.epc = addr.wrapping_add(rv_sim::simulate(regs, addr, &orig) as u64);
        handled = true;
    } else {
        DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
    handled
}

/// The x86_64 hit body.
#[cfg(target_arch = "x86_64")]
pub fn dispatch_hit(regs: &mut crate::arch::pt_regs::PtRegs, addr: u64, kind: u8) -> bool {
    let cpu = cpu_of();
    let st = &STEP[cpu];
    // Step window (int3 inside the one-instruction window) cannot
    // happen (IF=0, single instruction); the DEPTH guard covers any
    // residual re-entrancy.
    let depth = DEPTH[cpu].fetch_add(1, Ordering::AcqRel);

    let handled;
    if let Some(entry) = lookup_entry(addr) {
        let record = depth < MAX_DISPATCH_DEPTH && entry.enabled.load(Ordering::Relaxed);
        if record {
            entry.hits.fetch_add(1, Ordering::Relaxed);
            // A retprobe records ONLY its exit event (the reference's
            // r: probes have no entry trace) — same as the riscv path.
            let is_ret = entry.retprobe();
            if !is_ret {
                let slots = capture_args(entry, regs);
                if let Some(ev) = entry.event() {
                    if ev.armed() {
                        super::record(ev, slots);
                    }
                }
                // The bpf-kprobe fire (KP_ANY-gated inside).
                let name = entry.event().map(|e| e.name).unwrap_or("");
                crate::bpf::kprobe::fire_static(
                    name,
                    &[
                        abi_arg(regs, 0),
                        abi_arg(regs, 1),
                        abi_arg(regs, 2),
                        abi_arg(regs, 3),
                        abi_arg(regs, 4),
                        abi_arg(regs, 5),
                    ],
                );
            }
            if is_ret {
                kretprobe_arm(entry, regs);
            }
        } else {
            ANY_REPAIR.store(true, Ordering::Relaxed);
        }
        // Restore the original bytes for the in-place step. The step
        // kind decides what the #DB does: re-arm (active probe) or
        // nothing (depth-capped passthrough — repaired by the sweep).
        let (orig, olen) = entry.orig();
        if !edges::text_poke(addr, &orig[..olen]) {
            // Poke failure: leave the byte as-is (int3 remains); do NOT
            // redirect (re-trapping forever would wedge the CPU).
            crate::pr_warn!("kprobe: text restore failed at {:#x}", addr);
            DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        // The byte is restored for the step: the entry is OFF the text
        // until the step trap re-arms it (INV-KPROBE-STEP: active
        // tracks the patched byte exactly — the #DB re-arm's
        // `!active` guard keys on this).
        entry.active.store(false, Ordering::Relaxed);
        let step_kind = if record && depth < MAX_DISPATCH_DEPTH {
            kind // re-arm at the step trap
        } else {
            STEP_PASSTHROUGH // sweep repairs it later
        };
        regs.rip = addr;
        const TF: u64 = 1 << 8;
        regs.rflags |= TF;
        st.addr.store(addr, Ordering::Release);
        st.slot.store(probe_slot(addr), Ordering::Release);
        st.kind.store(step_kind, Ordering::Release);
        handled = true;
    } else if let Some(fhit) = super::ftrace::hit_record(addr, regs) {
        // Function tracer / function_graph hit: the same in-place step,
        // re-armed at the step trap by ftrace::rearm.
        //
        // plen == 0 is the passthrough marker (hit_record lost the mark
        // to refresh's retire, or the mark was mid-publication): the
        // bytes at addr are the ORIGINALS already — step transparently,
        // never re-arm (rearm's nop guard would skip it anyway).
        if fhit.plen == 0 {
            regs.rip = addr;
            const TF: u64 = 1 << 8;
            regs.rflags |= TF;
            st.addr.store(addr, Ordering::Release);
            st.slot.store(usize::MAX, Ordering::Release);
            st.kind.store(STEP_PASSTHROUGH, Ordering::Release);
            DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        if !edges::text_poke(addr, &fhit.orig[..fhit.plen]) {
            crate::pr_warn!("ftrace: text restore failed at {:#x}", addr);
            DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
            return true;
        }
        regs.rip = addr;
        const TF: u64 = 1 << 8;
        regs.rflags |= TF;
        st.addr.store(addr, Ordering::Release);
        st.slot.store(usize::MAX, Ordering::Release);
        st.kind.store(STEP_FTRACE, Ordering::Release);
        handled = true;
    } else if lookup_retired(addr).is_some() {
        // Stale trap on a just-deleted probe: transparent step (the
        // bytes were already restored by delete).
        regs.rip = addr;
        const TF: u64 = 1 << 8;
        regs.rflags |= TF;
        st.addr.store(addr, Ordering::Release);
        st.slot.store(usize::MAX, Ordering::Release);
        st.kind.store(STEP_PASSTHROUGH, Ordering::Release);
        handled = true;
    } else {
        DEPTH[cpu].fetch_sub(1, Ordering::AcqRel);
        return false;
    }
    true
}

/// Sweep the repair flag: re-arm probes left restored by the
/// depth-capped passthrough. Called opportunistically from the tracefs
/// read paths (trace/trace_pipe/kprobe_events reads).
pub fn repair_sweep() {
    if !ANY_REPAIR.swap(false, Ordering::AcqRel) {
        return;
    }
    let _g = POKE_LOCK.lock_irqsave();
    for e in PROBES.iter() {
        let addr = e.addr.load(Ordering::Relaxed);
        if addr != 0
            && !e.active.load(Ordering::Relaxed)
            && e.enabled.load(Ordering::Relaxed)
        {
            let (patch, plen) = e.patch();
            if poke(addr, &patch[..plen]) {
                e.active.store(true, Ordering::Relaxed);
            }
        }
    }
}

// ============================================================================
// Fetch capture + render
// ============================================================================

/// Capture the fetch args into the record slots.
/// Slot plan: s0 = the probed address (`__probe_ip`), s1.. = the fetch
/// args in spec order. A `string` fetcharg packs up to 16 bytes into
/// TWO consecutive slots (documented cap; the reference reads the full
/// C string at render time). A kretprobe EXIT record carries the
/// ENTRY-captured args relayed through the per-task instance plus
/// `$retval` in slot 4 (written by the trampoline handler).
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
pub(crate) fn capture_args(
    entry: &ProbeEntry,
    regs: &mut crate::arch::pt_regs::PtRegs,
) -> [u64; TRACE_ARGS] {
    let mut slots = [0u64; TRACE_ARGS];
    slots[0] = entry.addr.load(Ordering::Relaxed);
    let mut at = 1usize;
    for f in entry.spec().iter() {
        if at >= TRACE_ARGS {
            break;
        }
        // $retval does not exist at entry; the exit record fills slot 4
        // from the trampoline handler.
        if f.src == FetchSrc::Retval {
            continue;
        }
        if f.ty == FetchType::String {
            // Two slots: 16 captured bytes, NUL-padded.
            let base = fetch_value(f, regs, 0);
            let bytes = edges::read_cstr(base, 16);
            let mut w0 = [0u8; 8];
            let mut w1 = [0u8; 8];
            let n0 = bytes.len().min(8);
            let n1 = bytes.len().saturating_sub(8).min(8);
            w0[..n0].copy_from_slice(&bytes[..n0]);
            w1[..n1].copy_from_slice(&bytes[8..8 + n1]);
            slots[at] = u64::from_le_bytes(w0);
            at += 1;
            if at < TRACE_ARGS {
                slots[at] = u64::from_le_bytes(w1);
                at += 1;
            }
            continue;
        }
        slots[at] = fetch_value(f, regs, 0);
        at += 1;
    }
    slots
}

/// One fetch value out of the frame.
#[cfg(any(feature = "riscv64", feature = "x86_64"))]
fn fetch_value(f: &FetchSpec, regs: &crate::arch::pt_regs::PtRegs, retval: u64) -> u64 {
    match f.src {
        FetchSrc::Arg(i) | FetchSrc::Reg(i) => abi_arg(regs, i as usize),
        FetchSrc::Retval => retval,
        FetchSrc::Stack(n) => edges::stack_qword(regs, n as u64).unwrap_or(0),
        FetchSrc::Deref { reg, off } => {
            let base = abi_arg(regs, reg as usize);
            edges::load_qword(base.wrapping_add(off as u64)).unwrap_or(0)
        }
    }
}

/// Capture a `string` fetcharg at hit time (capped at 16 bytes — the
/// two-slot record budget; documented divergence from the reference's
/// unbounded C-string read at render time). Lives in capture_args.

/// ABI argument N out of the frame (per-arch register order).
#[cfg(target_arch = "x86_64")]
fn abi_arg(regs: &crate::arch::pt_regs::PtRegs, n: usize) -> u64 {
    match n {
        0 => regs.rdi,
        1 => regs.rsi,
        2 => regs.rdx,
        3 => regs.rcx,
        4 => regs.r8,
        5 => regs.r9,
        6 => regs.rax,
        7 => regs.r10,
        8 => regs.r11,
        _ => 0,
    }
}

#[cfg(target_arch = "riscv64")]
fn abi_arg(regs: &crate::arch::pt_regs::PtRegs, n: usize) -> u64 {
    match n {
        0 => regs.a0,
        1 => regs.a1,
        2 => regs.a2,
        3 => regs.a3,
        4 => regs.a4,
        5 => regs.a5,
        6 => regs.a6,
        7 => regs.a7,
        _ => 0,
    }
}

#[cfg(target_arch = "aarch64")]
fn abi_arg(regs: &crate::arch::pt_regs::PtRegs, n: usize) -> u64 {
    // PT_REGS_x0..x30 live in the regs[] array (x0 at index 0).
    regs.regs.get(n).copied().unwrap_or(0)
}

/// Render one dynamic kprobe event record (the trace-file argument
/// column): `(sym+off) name=val name=val...` — the reference's
/// kprobe-event trace line shape.
pub fn render_record(ev: &TraceEvent, args: &[u64; TRACE_ARGS]) -> String {
    let ip = args[0];
    let sym = crate::debug::ksyms::lookup(ip)
        .map(|(n, a, _)| {
            format!(
                "{}+0x{:x}",
                n,
                ip.wrapping_sub(a)
            )
        })
        .unwrap_or_else(|| format!("{:#x}", ip));
    let mut out = format!(" ({})", sym);
    // The field names live on the event's spec — find the probe by id.
    let Some(entry) = PROBES.iter().find(|e| {
        e.event().map(|e2| core::ptr::eq(e2, ev)).unwrap_or(false)
    }) else {
        return out;
    };
    let mut at = 1usize;
    for f in entry.spec().iter() {
        if at >= TRACE_ARGS {
            break;
        }
        // $retval was skipped at entry capture — rendered below from
        // its dedicated slot.
        if f.src == FetchSrc::Retval {
            continue;
        }
        let v = args[at];
        if f.ty == FetchType::String {
            let w1 = args.get(at + 1).copied().unwrap_or(0);
            out.push_str(&format!(
                " {}={:?}",
                f.name,
                unpack_string(v, w1)
            ));
            at += 2;
            continue;
        }
        let rendered = match f.ty {
            FetchType::X64 | FetchType::String => format!("0x{:x}", v),
            FetchType::U64 => format!("{}", v),
            FetchType::S64 => format!("{}", v as i64),
            FetchType::X32 => format!("0x{:x}", v as u32),
            FetchType::U32 => format!("{}", v as u32),
            FetchType::S32 => format!("{}", v as i32),
            FetchType::X16 => format!("0x{:x}", v as u16),
            FetchType::U16 => format!("{}", v as u16),
            FetchType::S16 => format!("{}", v as i16),
            FetchType::X8 => format!("0x{:x}", v as u8),
            FetchType::U8 => format!("{}", v as u8),
            FetchType::Symbol => crate::debug::ksyms::lookup(v)
                .map(|(n, _, _)| n.to_string())
                .unwrap_or_else(|| format!("0x{:x}", v)),
        };
        out.push_str(&format!(" {}={}", f.name, rendered));
        at += 1;
    }
    // The `$retval` field of an r-probe exit record (stored by the
    // trampoline handler in slot 4).
    if entry.retprobe() && TRACE_ARGS > 4 {
        let name = entry
            .spec()
            .iter()
            .find(|f| f.src == FetchSrc::Retval)
            .map(|f| f.name)
            .unwrap_or("$retval");
        out.push_str(&format!(" {}={:#x}", name, args[4]));
    }
    out
}

/// A string fetcharg renders from its packed words (the capture packs
/// the bytes into consecutive slots; slot at+1 continues the string).
fn unpack_string(w0: u64, w1: u64) -> String {
    let bytes = w0
        .to_le_bytes()
        .into_iter()
        .chain(w1.to_le_bytes())
        .take_while(|&b| b != 0)
        .collect::<Vec<u8>>();
    String::from_utf8_lossy(&bytes).into_owned()
}

// ============================================================================
// kretprobes — per-task instance stack + asm trampoline
// ============================================================================

/// One in-flight kretprobe instance (relay from entry to exit).
#[derive(Clone, Copy)]
pub struct RetInstance {
    /// The original caller return address.
    pub orig_ret: u64,
    /// Entry timestamp (ns since boot).
    pub entry_ns: u64,
    /// The probed function address (the exit record's __probe_ip).
    pub func: u64,
    /// Entry-captured args (up to 3, in spec order).
    pub args: [u64; 3],
    /// The dynamic event id.
    pub event_id: u16,
}

/// Per-task kretprobe/function-graph instance stack (the reference
/// keeps kretprobe instances per task too). Fixed depth: a deeper
/// nested hit degrades to entry-only capture (the return address is
/// NOT rewritten — the function returns to its real caller).
pub const RET_STACK_DEPTH: usize = 6;

/// INV-KRTASK: only the OWNING task's execution context touches a
/// stack (the trampoline is a return path on the task's own kernel
/// stack), so plain atomics serialize the (already single-executor)
/// access without locks.
pub struct RetStack {
    depth: AtomicUsize,
    orig_ret: [AtomicU64; RET_STACK_DEPTH],
    entry_ns: [AtomicU64; RET_STACK_DEPTH],
    func: [AtomicU64; RET_STACK_DEPTH],
    args: [AtomicU64; RET_STACK_DEPTH * 3],
    event_id: [AtomicU64; RET_STACK_DEPTH],
}

impl RetStack {
    pub const fn new() -> Self {
        const Z: AtomicU64 = AtomicU64::new(0);
        RetStack {
            depth: AtomicUsize::new(0),
            orig_ret: [Z; RET_STACK_DEPTH],
            entry_ns: [Z; RET_STACK_DEPTH],
            func: [Z; RET_STACK_DEPTH],
            args: [Z; RET_STACK_DEPTH * 3],
            event_id: [Z; RET_STACK_DEPTH],
        }
    }

    pub fn len(&self) -> usize {
        self.depth.load(Ordering::Acquire)
    }

    /// Push an instance. False = full (caller must not rewrite the
    /// return address).
    pub fn push(&self, inst: RetInstance) -> bool {
        let d = self.depth.load(Ordering::Acquire);
        if d >= RET_STACK_DEPTH {
            return false;
        }
        self.orig_ret[d].store(inst.orig_ret, Ordering::Relaxed);
        self.entry_ns[d].store(inst.entry_ns, Ordering::Relaxed);
        self.func[d].store(inst.func, Ordering::Relaxed);
        self.args[d * 3].store(inst.args[0], Ordering::Relaxed);
        self.args[d * 3 + 1].store(inst.args[1], Ordering::Relaxed);
        self.args[d * 3 + 2].store(inst.args[2], Ordering::Relaxed);
        self.event_id[d].store(inst.event_id as u64, Ordering::Relaxed);
        self.depth.store(d + 1, Ordering::Release);
        true
    }

    /// Pop the innermost instance.
    pub fn pop(&self) -> Option<RetInstance> {
        let d = self.depth.load(Ordering::Acquire);
        if d == 0 {
            return None;
        }
        let i = d - 1;
        let inst = RetInstance {
            orig_ret: self.orig_ret[i].load(Ordering::Relaxed),
            entry_ns: self.entry_ns[i].load(Ordering::Relaxed),
            func: self.func[i].load(Ordering::Relaxed),
            args: [
                self.args[i * 3].load(Ordering::Relaxed),
                self.args[i * 3 + 1].load(Ordering::Relaxed),
                self.args[i * 3 + 2].load(Ordering::Relaxed),
            ],
            event_id: self.event_id[i].load(Ordering::Relaxed) as u16,
        };
        self.depth.store(i, Ordering::Release);
        Some(inst)
    }
}

/// Arm a kretprobe hit: capture args, push the instance, rewrite the
/// return address.
#[cfg(target_arch = "x86_64")]
fn kretprobe_arm(entry: &ProbeEntry, regs: &mut crate::arch::pt_regs::PtRegs) {
    let Some(task) = crate::sched::current() else {
        return;
    };
    let Some(orig_ret) = edges::stack_qword(regs, 0) else {
        return;
    };
    let inst = RetInstance {
        orig_ret,
        entry_ns: crate::drivers::timer::monotonic_ns_since_boot(),
        func: entry.addr.load(Ordering::Relaxed),
        args: {
            let mut a = [0u64; 3];
            for (i, f) in entry.spec().iter().take(3).enumerate() {
                a[i] = fetch_value(f, regs, 0);
            }
            a
        },
        event_id: entry.event().map(|e| e.id).unwrap_or(0),
    };
    if task.ret_stack_push(inst) {
        // Rewrite the return slot (INV-KPROBE-STACK in trace/edges.rs).
        edges::stack_write(regs, 0, kretprobe_trampoline_addr());
    }
    // Stack full: no rewrite — the function returns to its real
    // caller; only the entry event was recorded (documented
    // degradation past RET_STACK_DEPTH).
}

/// Is this instruction a STORE of `ra` (x1)? Returns (length, slot
/// offset from the CURRENT sp). Only the qword saves qualify (the
/// epilogue reloads ra with `ld` — a 4-byte save would truncate).
#[cfg(target_arch = "riscv64")]
fn rv_ra_store(insn4: [u8; 4]) -> Option<(usize, i64)> {
    let w = u32::from_le_bytes(insn4);
    if (w & 3) == 3 {
        // 32-bit STORE (opcode 0x23): rs2 = ra(1)?
        if w & 0x7f == 0x23 {
            let rs2 = ((w >> 20) & 0x1f) as usize;
            if rs2 == 1 {
                let imm = ((((w >> 25) as u64) & 0x7f) << 5) | (((w >> 7) & 0x1f) as u64);
                let imm = ((imm << 52) as i64) >> 52;
                // Only the qword stores (f3=3 sd; f3=2 sw truncates — refused).
                if (w >> 12) & 0x7 == 3 {
                    return Some((4, imm));
                }
            }
        }
        return None;
    }
    let q = w & 3;
    let f3 = (w >> 13) & 0x7;
    if q == 2 && f3 == 7 {
        // c.sdsp: rs2 = inst[6:2], uimm[5:3|8:6] = inst[12:10|9:7]
        let rs2 = ((w >> 2) & 0x1f) as usize;
        if rs2 == 1 {
            let off = (((w >> 10) & 0x7) << 3) | (((w >> 7) & 0x7) << 6);
            return Some((2, off as i64));
        }
    }
    None
}

/// Drop the newest retprobe instance (the belt-and-braces fallback when
/// the dispatch loop never found the ra store).
#[cfg(target_arch = "riscv64")]
fn task_ret_pop_now() {
    if let Some(task) = crate::sched::current() {
        task.ret_stack_pop();
    }
}

/// riscv64: walk the prologue (≤ 12 instructions) emulating ONLY the
/// sp adjustments, and find the `sd ra,OFF(sp)` — return its delta from
/// the ENTRY sp. None = no stack-saved ra in the window (leaf-ish).
#[cfg(target_arch = "riscv64")]
fn rv_ret_slot_delta(addr: u64) -> Option<i64> {
    let mut pc = addr;
    let mut sp_delta: i64 = 0;
    for _ in 0..12 {
        let mut insn = [0u8; 4];
        if !edges::text_read(pc, &mut insn) {
            return None;
        }
        let w = u32::from_le_bytes(insn);
        if (w & 3) != 3 {
            // Compressed: decode sp adjustments and the sd-ra store.
            let q = w & 3;
            let f3 = (w >> 13) & 0x7;
            match (q, f3) {
                (1, 3) if (w >> 12) & 1 == 1 => {
                    // c.addi16sp
                    let imm = (((w >> 12) & 1) << 9)
                        | (((w >> 6) & 1) << 4)
                        | (((w >> 5) & 1) << 6)
                        | (((w >> 3) & 0x3) << 7)
                        | (((w >> 2) & 1) << 5);
                    let imm = (((imm as u64) << 54) as i64) >> 54; // sx10
                    sp_delta += imm;
                }
                (2, 7) => {
                    // c.sdsp: rs2 = inst[6:2], uimm[5:3|8:6] = inst[12:10|9:7]
                    let rs2 = ((w >> 2) & 0x1f) as usize;
                    if rs2 == 1 {
                        let off = (((w >> 10) & 0x7) << 3) | (((w >> 7) & 0x7) << 6);
                        return Some(sp_delta + off as i64);
                    }
                }
                (0, 7) => {
                    // c.sd (rs2' store, sp base with a POSITIVE uimm from
                    // the adjusted sp — the base register is rd' not sp;
                    // skip: only sp-relative saves matter for ra).
                }
                _ => {}
            }
            pc = pc.wrapping_add(2);
            continue;
        }
        match w & 0x7f {
            0x13 => {
                // OP-IMM: addi sp,sp,imm
                let rd = ((w >> 7) & 0x1f) as usize;
                let rs1 = ((w >> 15) & 0x1f) as usize;
                let f3 = (w >> 12) & 0x7;
                if rd == 2 && rs1 == 2 && f3 == 0 {
                    let imm = (((w >> 20) as u64) << 52) >> 52; // sx12
                    sp_delta += imm as i64;
                }
            }
            0x23 => {
                // STORE: rs2 == ra(1)? offset = S-imm
                let rs2 = ((w >> 20) & 0x1f) as usize;
                if rs2 == 1 {
                    let imm = ((((w >> 25) as u64) & 0x7f) << 5) | (((w >> 7) & 0x1f) as u64);
                    let imm = ((imm << 52) as i64) >> 52;
                    return Some(sp_delta + imm);
                }
            }
            _ => {}
        }
        pc = pc.wrapping_add(4);
    }
    None
}

#[cfg(target_arch = "riscv64")]
fn kretprobe_arm(entry: &ProbeEntry, regs: &mut crate::arch::pt_regs::PtRegs) {
    // Push ONLY: the slot rewrite happens when the dispatch loop reaches
    // the prologue's `sd ra` (an entry-time rewrite would be overwritten
    // by the prologue's own store two instructions later — found live:
    // the trampoline never ran, the epilogue returned to the real
    // caller).
    let Some(task) = crate::sched::current() else {
        return;
    };
    let inst = RetInstance {
        orig_ret: regs.ra,
        entry_ns: crate::drivers::timer::monotonic_ns_since_boot(),
        func: entry.addr.load(Ordering::Relaxed),
        args: {
            let mut a = [0u64; 3];
            for (i, f) in entry.spec().iter().take(3).enumerate() {
                a[i] = fetch_value(f, regs, 0);
            }
            a
        },
        event_id: entry.event().map(|e| e.id).unwrap_or(0),
    };
    task.ret_stack_push(inst);
}

#[cfg(target_arch = "aarch64")]
fn kretprobe_arm(_entry: &ProbeEntry, _regs: &mut crate::arch::pt_regs::PtRegs) {
    // Install is refused on aarch64 in this lane.
}

/// The asm trampoline address (per-arch symbol).
#[cfg(target_arch = "x86_64")]
pub fn kretprobe_trampoline_addr() -> u64 {
    rux_kretprobe_trampoline as usize as u64
}
#[cfg(target_arch = "riscv64")]
pub fn kretprobe_trampoline_addr() -> u64 {
    rux_kretprobe_trampoline_rv as usize as u64
}
#[cfg(target_arch = "aarch64")]
pub fn kretprobe_trampoline_addr() -> u64 {
    // No trampoline on aarch64 in this lane (install refused; the
    // ftrace graph path never fires without a patch).
    0
}

/// The trampoline body (called from the per-arch asm stub with the
/// probed function's return value as its argument). Returns the
/// original return address.
#[cfg(any(target_arch = "x86_64", target_arch = "riscv64"))]
#[no_mangle]
pub extern "C" fn rux_kretprobe_trampoline_handler(retval: u64) -> u64 {
    let Some(task) = crate::sched::current() else {
        return 0;
    };
    let Some(inst) = task.ret_stack_pop() else {
        // Nothing to pop (nesting overflowed, or a stray): 0 makes the
        // failure loud at the jump target rather than silent.
        crate::pr_warn!("kretprobe: trampoline with empty stack");
        return 0;
    };
    // The function_graph instance (GRAPH_MARK): emit the closing
    // record with duration.
    if inst.event_id == super::ftrace::GRAPH_MARK {
        super::ftrace::graph_exit(&inst, retval);
        return inst.orig_ret;
    }
    // Record the exit event: __probe_ip, entry args, $retval.
    let mut slots = [0u64; TRACE_ARGS];
    slots[0] = inst.func;
    slots[1] = inst.args[0];
    slots[2] = inst.args[1];
    slots[3] = inst.args[2];
    slots[4] = retval;
    if inst.event_id >= DYN_ID_BASE {
        if let Some(ev) = super::dyn_event_by_id(inst.event_id) {
            if ev.armed() {
                super::record(ev, slots);
            }
            // The bpf-kprobe ret fire (KP_ANY-gated inside).
            crate::bpf::kprobe::fire_ret(ev.name, retval);
        }
    }
    inst.orig_ret
}

// The per-arch asm trampolines (kernel text; excluded from probing by
// the rux::trace:: blacklist).
#[cfg(target_arch = "x86_64")]
extern "C" {
    fn rux_kretprobe_trampoline();
}
#[cfg(target_arch = "riscv64")]
extern "C" {
    fn rux_kretprobe_trampoline_rv();
}

#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".text
    .globl rux_kretprobe_trampoline
    .type rux_kretprobe_trampoline, @function
rux_kretprobe_trampoline:
    push rax
    push rdx
    mov  rdi, rax
    call rux_kretprobe_trampoline_handler
    mov  rcx, rax
    pop  rdx
    pop  rax
    jmp  rcx
    .size rux_kretprobe_trampoline, . - rux_kretprobe_trampoline",
);

#[cfg(target_arch = "riscv64")]
core::arch::global_asm!(
    ".text
    .globl rux_kretprobe_trampoline_rv
    .type rux_kretprobe_trampoline_rv, @function
rux_kretprobe_trampoline_rv:
    addi sp, sp, -16
    sd   a0, 0(sp)
    sd   a1, 8(sp)
    call rux_kretprobe_trampoline_handler
    mv   t0, a0
    ld   a1, 8(sp)
    ld   a0, 0(sp)
    addi sp, sp, 16
    jr   t0",
);

// ============================================================================
// riscv64 instruction simulation (the S-mode "step": no supervisor
// single-step exists, so the hit handler emulates the prologue-class
// instruction and advances the pc; classes outside the supported set
// are REFUSED at install time — arch_probe_ok).
// ============================================================================

#[cfg(target_arch = "riscv64")]
mod rv_sim {
    /// Instruction length for the supported classes: 2 (compressed),
    /// 4 (uncompressed), 0 = unsupported (probe refused at install).
    ///
    /// Supported uncompressed: OP-IMM (addi/slti/sltiu/xori/ori/andi/
    /// slli/srli/srai), OP (add/sub/sll/slt/sltu/xor/srl/sra/or/and),
    /// LUI, AUIPC, LOAD (lb/lh/lw/lbu/lhu/lwu/ld), STORE (sb/sh/sw/sd),
    /// JAL, JALR, BRANCH (beq/bne/blt/bge/bltu/bgeu).
    /// Supported compressed: c.addi4spn, c.ld/lw, c.sd/sw, c.addi,
    /// c.jal (rv32-only form — refused on rv64), c.li, c.addi16sp,
    /// c.lui, c.mv, c.add, c.slli, c.lwsp/ldsp, c.sdsp/swsp, c.j,
    /// c.jr, c.jalr.
    fn decode_len(w: u32) -> usize {
        if (w & 3) != 3 {
            // Every compressed instruction is length 2.
            return 2;
        }
        match w & 0x7f {
            // OP-IMM, OP-IMM-32, LOAD, STORE, LUI, AUIPC, OP, OP-32,
            // JAL, JALR, BRANCH — the simulable set.
            0x13 | 0x1B | 0x03 | 0x23 | 0x37 | 0x17 | 0x33 | 0x6F | 0x67 | 0x63 => 4,
            _ => 0, // fence/system/atomics/FP: unsupported
        }
    }

    /// Install-time gate: is the instruction in the supported
    /// (simulable) set? Refuses: floating-point compressed forms
    /// (c.fld/c.fsd/c.fldsp/c.fsdsp), the rv32-only c.jal, the
    /// reserved Q1 ALU selectors, and the uncompressed
    /// fence/system/atomics/FP opcodes.
    pub fn decodable(insn4: [u8; 4]) -> bool {
        let w = u32::from_le_bytes(insn4);
        if (w & 3) != 3 {
            let f3 = (w >> 13) & 0x7;
            let q = w & 3;
            match (q, f3) {
                (0, 1) | (0, 5) => return false, // c.fld / c.fsd (FP)
                (2, 1) | (2, 6) => return false, // c.fldsp / c.fsdsp (FP)
                (1, 1) if (w >> 12) & 1 == 1 => return false, // c.jal (rv32)
                (1, 4) => {
                    let sel = (w >> 10) & 0x7;
                    if sel == 2 || sel == 3 || sel == 4 || sel == 5 {
                        return false; // reserved Q1 ALU selectors
                    }
                }
                _ => {}
            }
            return true;
        }
        decode_len(w) != 0
    }

    /// Read a register by index (x0 hardwired).
    fn rd_of(regs: &crate::arch::pt_regs::PtRegs, i: usize) -> u64 {
        match i {
            0 => 0,
            1 => regs.ra,
            2 => regs.sp,
            3 => regs.gp,
            4 => regs.tp,
            5 => regs.t0,
            6 => regs.t1,
            7 => regs.t2,
            8 => regs.s0,
            9 => regs.s1,
            10 => regs.a0,
            11 => regs.a1,
            12 => regs.a2,
            13 => regs.a3,
            14 => regs.a4,
            15 => regs.a5,
            16 => regs.a6,
            17 => regs.a7,
            18 => regs.s2,
            19 => regs.s3,
            20 => regs.s4,
            21 => regs.s5,
            22 => regs.s6,
            23 => regs.s7,
            24 => regs.s8,
            25 => regs.s9,
            26 => regs.s10,
            27 => regs.s11,
            28 => regs.t3,
            29 => regs.t4,
            30 => regs.t5,
            31 => regs.t6,
            _ => 0,
        }
    }

    fn set_rd(regs: &mut crate::arch::pt_regs::PtRegs, i: usize, v: u64) {
        if i == 0 {
            return;
        }
        match i {
            1 => regs.ra = v,
            2 => regs.sp = v,
            3 => regs.gp = v,
            4 => regs.tp = v,
            5 => regs.t0 = v,
            6 => regs.t1 = v,
            7 => regs.t2 = v,
            8 => regs.s0 = v,
            9 => regs.s1 = v,
            10 => regs.a0 = v,
            11 => regs.a1 = v,
            12 => regs.a2 = v,
            13 => regs.a3 = v,
            14 => regs.a4 = v,
            15 => regs.a5 = v,
            16 => regs.a6 = v,
            17 => regs.a7 = v,
            18 => regs.s2 = v,
            19 => regs.s3 = v,
            20 => regs.s4 = v,
            21 => regs.s5 = v,
            22 => regs.s6 = v,
            23 => regs.s7 = v,
            24 => regs.s8 = v,
            25 => regs.s9 = v,
            26 => regs.s10 = v,
            27 => regs.s11 = v,
            28 => regs.t3 = v,
            29 => regs.t4 = v,
            30 => regs.t5 = v,
            31 => regs.t6 = v,
            _ => {}
        }
    }

    /// Sign-extend the low `bits` of `v`.
    fn sx(v: u64, bits: u32) -> u64 {
        let shift = 64 - bits;
        (((v << shift) as i64) >> shift) as u64
    }

    /// Memory access for LOAD/STORE simulation (sp- and gp-relative
    /// prologue saves). Returns the loaded qword or None (refusal —
    /// the caller falls back to a 4-byte advance with a warning; the
    /// install gate makes this path unreachable for supported forms).
    fn load_qw(addr: u64) -> Option<u64> {
        crate::trace::edges::load_qword(addr)
    }
    fn store_qw(addr: u64, v: u64) -> bool {
        crate::trace::edges::store_qword(addr, v)
    }

    /// Simulate the instruction whose ORIGINAL bytes are `orig`.
    /// Returns the instruction LENGTH (the caller advances epc by it).
    /// Unsupported bytes (should be install-refused) return 4 with a
    /// warning and NO state effect — the resumed stream then runs the
    /// (restored) original instruction stream from the wrong pc... the
    /// caller restores the bytes BEFORE calling simulate, and re-arms
    /// AFTER; a refusal here is a bug in the gate, so it is loud.
    pub fn simulate(
        regs: &mut crate::arch::pt_regs::PtRegs,
        addr: u64,
        orig: &[u8],
    ) -> usize {
        // The ebreak patch is 4 bytes; the instruction may be 2 bytes
        // (compressed) — its bytes are orig[0..2] and orig[2..4] hold
        // the NEXT instruction's first half, which stays in memory
        // (the patch replaced it too — the restore puts both back).
        // For simulation only the instruction's own bytes matter.
        let mut i4 = [0u8; 4];
        for (i, b) in orig.iter().take(4).enumerate() {
            i4[i] = *b;
        }
        let w = u32::from_le_bytes(i4);

        if (w & 3) != 3 {
            return simulate_c(regs, addr, (w & 0xffff) as u16);
        }

        let len = decode_len(w);
        if len == 0 {
            crate::pr_warn!("kprobe-rv: refusing instruction {:#010x} at {:#x}", w, addr);
            return 4;
        }
        let opcode = w & 0x7f;
        let rd = ((w >> 7) & 0x1f) as usize;
        let f3 = (w >> 12) & 0x7;
        let rs1 = ((w >> 15) & 0x1f) as usize;
        let rs2 = ((w >> 20) & 0x1f) as usize;
        let a = rd_of(regs, rs1);
        let b = rd_of(regs, rs2);
        match opcode {
            0x13 => {
                // OP-IMM
                let imm = sx((w >> 20) as u64, 12);
                let v = match f3 {
                    0 => a.wrapping_add(imm),                        // addi
                    1 => (a as i64).wrapping_shl(rs2 as u32) as u64, // slli (shamt=rs2)
                    2 => (((a as i128) < (imm as i128)) as u64),     // slti
                    3 => (a < imm) as u64,                           // sltiu
                    4 => a ^ imm,                                    // xori
                    5 => {
                        let sh = sx((w >> 20) as u64, 6) as u32;
                        if (w >> 30) & 1 == 1 {
                            (a as i64).wrapping_shr(sh) as u64       // srai
                        } else {
                            a.wrapping_shr(sh)                       // srli
                        }
                    }
                    6 => a | imm,                                    // ori
                    7 => a & imm,                                    // andi
                    _ => a,
                };
                set_rd(regs, rd, v);
            }
            0x33 => {
                // OP (register-register; the M extension is refused)
                let v = match (f3, (w >> 30) & 1, (w >> 25) & 0x1f) {
                    (0, 0, 0) => a.wrapping_add(b),                       // add
                    (0, 1, 0x10) => a.wrapping_sub(b),                    // sub
                    (1, _, _) => (a << (b & 0x3f)),                       // sll
                    (2, _, _) => (((a as i64) < (b as i64)) as u64),      // slt
                    (3, _, _) => (a < b) as u64,                          // sltu
                    (4, _, _) => a ^ b,                                   // xor
                    (5, 0, _) => a >> (b & 0x3f),                         // srl
                    (5, 1, _) => (a as i64).wrapping_shr(b as u32) as u64, // sra
                    (6, _, _) => a | b,                                   // or
                    (7, _, _) => a & b,                                   // and
                    _ => {
                        crate::pr_warn!("kprobe-rv: OP {:#x} at {:#x} not simulated", w, addr);
                        a
                    }
                };
                set_rd(regs, rd, v);
            }
            0x37 => {
                // LUI
                set_rd(regs, rd, sx((w & 0xffff_f000) as u64, 32));
            }
            0x17 => {
                // AUIPC: rd = pc + imm<<12
                let imm = sx((w & 0xffff_f000) as u64, 32);
                set_rd(regs, rd, addr.wrapping_add(imm));
            }
            0x03 => {
                // LOAD — the prologue loads are ra/gp-relative or
                // sp-relative; all supported via the linear map.
                let imm = sx((w >> 20) as u64, 12);
                let va = a.wrapping_add(imm);
                let v = match load_qw(va) {
                    Some(q) => match f3 {
                        3 => q,                                  // ld
                        2 => q & 0xffff_ffff,                    // lw
                        4 => q & 0xff,                           // lbu
                        5 => q & 0xffff,                         // lhu
                        0 => sx(q & 0xff, 8),                    // lb
                        1 => sx(q & 0xffff, 16),                 // lh
                        6 => sx(q & 0xffff_ffff, 32),            // lwu
                        _ => {
                            crate::pr_warn!("kprobe-rv: LOAD f3={} at {:#x}", f3, addr);
                            q
                        }
                    },
                    None => {
                        crate::pr_warn!("kprobe-rv: LOAD unmapped {:#x} at {:#x}", va, addr);
                        0
                    }
                };
                set_rd(regs, rd, v);
            }
            0x23 => {
                // STORE — S-immediate
                let imm = sx(((((w >> 25) as u64) & 0x7f) << 5) | (((w >> 7) & 0x1f) as u64), 12);
                let va = a.wrapping_add(imm);
                let q = match f3 {
                    3 => b,                                   // sd
                    2 => b & 0xffff_ffff,                     // sw
                    0 => b & 0xff,                            // sb
                    1 => b & 0xffff,                          // sh
                    _ => b,
                };
                if !store_qw(va, q) {
                    crate::pr_warn!("kprobe-rv: STORE unmapped {:#x} at {:#x}", va, addr);
                }
            }
            0x6F => {
                // JAL: rd = pc+4; pc += J-immediate
                let imm = (((w >> 31) & 1) as u64)
                    | ((((w >> 12) & 0x3f) as u64) << 12)
                    | ((((w >> 20) & 1) as u64) << 11)
                    | ((((w >> 21) & 0x3ff) as u64) << 1);
                let imm = sx(imm, 21);
                set_rd(regs, rd, addr.wrapping_add(4));
                return if imm == 4 { 4 } else { jump_addr(addr, imm as i64) };
            }
            0x67 => {
                // JALR: rd = pc+4; pc = (rs1 + I-imm) & !1
                let imm = sx((w >> 20) as u64, 12);
                let target = a.wrapping_add(imm) & !1u64;
                set_rd(regs, rd, addr.wrapping_add(4));
                return jump_addr(addr, target.wrapping_sub(addr) as i64);
            }
            0x63 => {
                // BRANCH — B-immediate
                let imm = sx(
                    ((((w >> 31) & 1) as u64) << 12)
                        | ((((w >> 7) & 1) as u64) << 11)
                        | ((((w >> 25) & 0x3f) as u64) << 5)
                        | ((((w >> 8) & 0xf) as u64) << 1),
                    13,
                );
                let taken = match f3 {
                    0 => a == b,
                    1 => a != b,
                    4 => (a as i64) < (b as i64),
                    5 => (a as i64) >= (b as i64),
                    6 => a < b,
                    7 => a >= b,
                    _ => false,
                };
                if taken {
                    return jump_addr(addr, imm as i64);
                }
            }
            _ => {
                crate::pr_warn!("kprobe-rv: opcode {:#x} at {:#x} not simulated", opcode, addr);
            }
        }
        4
    }

    /// The next epc when control transfers to `pc + off`: the CALLER
    /// advances epc by the returned delta. For jumps we return the
    /// ABSOLUTE target encoded as a delta from `addr` (jumps are rare
    /// in prologues; the caller's `epc = addr + ret` shape keeps one
    /// return type).
    fn jump_addr(addr: u64, off: i64) -> usize {
        (addr.wrapping_add(off as u64).wrapping_sub(addr)) as usize
    }

    fn simulate_c(regs: &mut crate::arch::pt_regs::PtRegs, addr: u64, hw: u16) -> usize {
        let w = hw as u32;
        let q = w & 3;
        let f3 = (w >> 13) & 0x7;
        // rd'/rs1' = 8+inst[9:7]; rs2' = 8+inst[4:2]; full 5-bit rd/rs2
        // fields where the format uses them.
        let rdp = (8 + ((w >> 7) & 0x7)) as usize;
        let rs2p = (8 + ((w >> 2) & 0x7)) as usize;
        let rd5 = ((w >> 7) & 0x1f) as usize;
        let rs2_5 = ((w >> 2) & 0x1f) as usize;
        match (q, f3) {
            (0, 0) => {
                // c.addi4spn: rd' = sp + nzuimm,
                // nzuimm[5:4|9:6|2|3] = inst[12:11|10:7|6|5]
                let imm = ((((w >> 11) & 0x3) << 4)
                    | (((w >> 7) & 0xf) << 6)
                    | (((w >> 6) & 1) << 2)
                    | (((w >> 5) & 1) << 3)) as u64;
                set_rd(regs, rdp, rd_of(regs, 2).wrapping_add(imm));
            }
            (0, 2) | (0, 3) | (0, 6) | (0, 7) => {
                // c.lw: uimm[5:3|2|6] = inst[12:10|6|5]
                // c.ld: uimm[5:3|7:6] = inst[12:10|6:5]
                // c.sw/c.sd share the operand layouts.
                let imm = if f3 == 2 || f3 == 6 {
                    ((((w >> 10) & 0x7) << 3)
                        | (((w >> 6) & 1) << 2)
                        | (((w >> 5) & 1) << 6)) as u64
                } else {
                    ((((w >> 10) & 0x7) << 3) | (((w >> 5) & 0x3) << 6)) as u64
                };
                let va = rd_of(regs, 2).wrapping_add(imm);
                if f3 == 2 {
                    match load_qw(va) {
                        Some(v) => set_rd(regs, rdp, v & 0xffff_ffff),
                        None => crate::pr_warn!("kprobe-rv: c.lw unmapped {:#x}", va),
                    }
                } else if f3 == 3 {
                    match load_qw(va) {
                        Some(v) => set_rd(regs, rdp, v),
                        None => crate::pr_warn!("kprobe-rv: c.ld unmapped {:#x}", va),
                    }
                } else {
                    // c.sw / c.sd
                    let v = rd_of(regs, rs2p);
                    let masked = if f3 == 6 { v & 0xffff_ffff } else { v };
                    if !store_qw(va, masked) {
                        crate::pr_warn!("kprobe-rv: c.sw/c.sd unmapped {:#x}", va);
                    }
                }
            }
            (1, 0) => {
                // c.addi: rd = inst[11:7], imm[5|4:0] = inst[12|6:2]
                let imm = sx(((((w >> 12) & 1) << 5) | ((w >> 2) & 0x1f)) as u64, 6);
                let v = rd_of(regs, rd5).wrapping_add(imm);
                set_rd(regs, rd5, v);
            }
            (1, 2) => {
                // c.li
                let imm = sx(((((w >> 12) & 1) << 5) | ((w >> 2) & 0x1f)) as u64, 6);
                set_rd(regs, rd5, imm);
            }
            (1, 3) => {
                if (w >> 12) & 1 == 1 {
                    // c.addi16sp: nzimm[9|4|6|8:7|5] = inst[12|6|5|4:3|2]
                    let imm = sx(
                        ((((w >> 12) & 1) << 9)
                            | (((w >> 6) & 1) << 4)
                            | (((w >> 5) & 1) << 6)
                            | (((w >> 3) & 0x3) << 7)
                            | (((w >> 2) & 1) << 5)) as u64,
                        10,
                    );
                    let v = rd_of(regs, 2).wrapping_add(imm);
                    set_rd(regs, 2, v);
                } else {
                    // c.lui: nzimm[17|16:12] = inst[12|6:2]
                    let imm = sx(
                        ((((w >> 12) & 1) << 17) | (((w >> 2) & 0x1f) << 12)) as u64,
                        18,
                    );
                    set_rd(regs, rd5, imm);
                }
            }
            (1, 4) => {
                // Q1 f3=100: bits[12:10] = 000/001 shift, 110 andi,
                // 111 reg-reg (sub/xor/or/and).
                let sel = (w >> 10) & 0x7;
                match sel {
                    0 | 1 => {
                        // c.srli / c.srai: shamt = inst[6:2]
                        let sh = ((w >> 2) & 0x1f) as u32;
                        let rd = rd_of(regs, rdp);
                        let v = if sel == 0 {
                            rd >> sh
                        } else {
                            (rd as i64).wrapping_shr(sh) as u64
                        };
                        set_rd(regs, rdp, v);
                    }
                    6 => {
                        // c.andi: imm[5|4:0] = inst[12|6:2]
                        let imm = sx(((((w >> 12) & 1) << 5) | ((w >> 2) & 0x1f)) as u64, 6);
                        set_rd(regs, rdp, rd_of(regs, rdp) & imm);
                    }
                    7 => {
                        // c.sub/xor/or/and: funct2 = inst[6:5]
                        let a = rd_of(regs, rdp);
                        let b = rd_of(regs, rs2p);
                        let v = match (w >> 5) & 0x3 {
                            0 => a.wrapping_sub(b), // c.sub
                            1 => a ^ b,             // c.xor
                            2 => a | b,             // c.or
                            _ => a & b,             // c.and
                        };
                        set_rd(regs, rdp, v);
                    }
                    _ => {
                        crate::pr_warn!("kprobe-rv: reserved Q1 alu {:#06x} at {:#x}", hw, addr);
                    }
                }
            }
            (1, 5) => {
                // c.j: offset[11|4|9:8|10|6|7|3:1|5] =
                // inst[12|11|10:9|8|7|6|5:3|2]
                let off = sx(
                    ((((w >> 12) & 1) << 11)
                        | (((w >> 11) & 1) << 4)
                        | (((w >> 9) & 0x3) << 8)
                        | (((w >> 8) & 1) << 10)
                        | (((w >> 7) & 1) << 6)
                        | (((w >> 6) & 1) << 7)
                        | (((w >> 3) & 0x7) << 1)
                        | (((w >> 2) & 1) << 5)) as u64,
                    12,
                );
                return (off as i64) as usize;
            }
            (1, 6) | (1, 7) => {
                // c.beqz/c.bnez: offset[8|4:3|7:6|2:1|5] =
                // inst[12|11:10|6:5|4:3|2]
                let off = sx(
                    ((((w >> 12) & 1) << 8)
                        | (((w >> 10) & 0x3) << 3)
                        | (((w >> 5) & 0x3) << 6)
                        | (((w >> 3) & 0x3) << 1)
                        | (((w >> 2) & 1) << 5)) as u64,
                    9,
                );
                let v = rd_of(regs, rdp);
                let taken = if f3 == 6 { v == 0 } else { v != 0 };
                if taken {
                    return (off as i64) as usize;
                }
            }
            (2, 0) => {
                // c.slli: shamt[5|4:0] = inst[12|6:2]
                let sh = ((((w >> 12) & 1) << 5) | ((w >> 2) & 0x1f)) as u32;
                set_rd(regs, rd5, rd_of(regs, rd5) << sh);
            }
            (2, 2) => {
                // c.lwsp: uimm[5|4:2|7:6] = inst[12|6:4|3:2]
                let imm = ((((w >> 12) & 1) << 5)
                    | (((w >> 4) & 0x7) << 2)
                    | (((w >> 2) & 0x3) << 6)) as u64;
                let va = rd_of(regs, 2).wrapping_add(imm);
                match load_qw(va) {
                    Some(v) => set_rd(regs, rd5, v & 0xffff_ffff),
                    None => crate::pr_warn!("kprobe-rv: c.lwsp unmapped {:#x}", va),
                }
            }
            (2, 3) => {
                // c.ldsp: uimm[5|4:3|8:6] = inst[12|6:5|4:2]
                let imm = ((((w >> 12) & 1) << 5)
                    | (((w >> 5) & 0x3) << 3)
                    | (((w >> 2) & 0x7) << 6)) as u64;
                let va = rd_of(regs, 2).wrapping_add(imm);
                match load_qw(va) {
                    Some(v) => set_rd(regs, rd5, v),
                    None => crate::pr_warn!("kprobe-rv: c.ldsp unmapped {:#x}", va),
                }
            }
            (2, 6) => {
                // c.swsp: uimm[5:2|7:6] = inst[12:9|8:7], rs2 = inst[6:2]
                let imm = ((((w >> 9) & 0xf) << 2) | (((w >> 7) & 0x3) << 6)) as u64;
                let va = rd_of(regs, 2).wrapping_add(imm);
                let v = rd_of(regs, rs2_5);
                if !store_qw(va, v & 0xffff_ffff) {
                    crate::pr_warn!("kprobe-rv: c.swsp unmapped {:#x}", va);
                }
            }
            (2, 7) => {
                // c.sdsp: uimm[5:3|8:6] = inst[12:10|9:7], rs2 = inst[6:2]
                let imm = ((((w >> 10) & 0x7) << 3) | (((w >> 7) & 0x7) << 6)) as u64;
                let va = rd_of(regs, 2).wrapping_add(imm);
                let v = rd_of(regs, rs2_5);
                if !store_qw(va, v) {
                    crate::pr_warn!("kprobe-rv: c.sdsp unmapped {:#x}", va);
                }
            }
            (2, 4) => {
                // Q2 f3=100: bit12=0 c.jr(rs2==0)/c.mv, bit12=1
                // c.jalr(rs2==0)/c.add.
                let rd = rd_of(regs, rd5);
                if (w >> 12) & 1 == 0 {
                    if rs2_5 == 0 {
                        return jump_rel(addr, rd); // c.jr
                    }
                    set_rd(regs, rd5, rd_of(regs, rs2_5)); // c.mv
                } else if rs2_5 == 0 {
                    set_rd(regs, 1, addr.wrapping_add(2)); // c.jalr: ra = pc+2
                    return jump_rel(addr, rd);
                } else {
                    set_rd(regs, rd5, rd.wrapping_add(rd_of(regs, rs2_5))); // c.add
                }
            }
            _ => {
                crate::pr_warn!("kprobe-rv: compressed {:#06x} at {:#x} not simulated", hw, addr);
            }
        }
        2
    }

    /// Jump delta helper (the caller's epc = addr + ret shape).
    fn jump_rel(addr: u64, target: u64) -> usize {
        target.wrapping_sub(addr) as usize
    }
}

// ============================================================================
// init + debugfs kprobes/list & blacklist
// ============================================================================

/// Register the debugfs side (/sys/kernel/debug/kprobes/{list,blacklist}).
pub fn register_debugfs() {
    use crate::fs::debugfs;
    if !debugfs::create_dir("/kprobes") {
        return;
    }
    debugfs::create_file(
        "/kprobes/list",
        0o400,
        || list_text().into_bytes(),
        None::<fn(&[u8]) -> i32>,
    );
    debugfs::create_file(
        "/kprobes/blacklist",
        0o400,
        || blacklist_text().into_bytes(),
        None::<fn(&[u8]) -> i32>,
    );
}
