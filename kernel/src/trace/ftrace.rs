//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The ftrace function tracer + function_graph — the reference's
//! tracers (Documentation/trace/ftrace.rst), driven through the same
//! breakpoint-step-rearm engine as kprobes:
//!
//! - `current_tracer` = `function`: every filtered function entry is
//!   patched with the breakpoint; the hit handler records
//!   `func <- caller` (the caller read straight off the return address
//!   — what the reference's mcount handler sees) into the standard
//!   trace ring as a pseudo-event.
//! - `current_tracer` = `function_graph`: the entry hook pushes a
//!   per-task instance (timestamp, depth) and rewrites the return
//!   address (the shared kretprobe trampoline; the GRAPH_MARK instance
//!   id routes the return to graph_exit); the return hook computes the
//!   duration and emits the closing line — the reference's entry/exit
//!   graph capture.
//!
//! ARCH PORT STATUS: the engine runs on x86_64 and riscv64. aarch64 is
//! a compile-only shell in this lane (patches carry plen 0 → the
//! refresh/install paths no-op; probes refused at install) — port
//! pending, see trace/kprobe.rs's header note.
//!
//! Divergences (each in docs/architecture/design-divergences.md):
//! - no mcount/-pg: patching happens at tracer-ENABLE time over the
//!   filtered symbol set (the reference patches all mcount sites at
//!   boot and filters at run time);
//! - graph leaves render as `func() {` + `} dur` pairs (no leaf
//!   collapse — the ring cannot rewrite the already-emitted entry
//!   line);
//! - per-hit cost is 2 traps + 2 text pokes (vs the reference's
//!   ~static-call cost) — measured numbers in the lane report.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use super::edges;
use super::kprobe;
use super::{TraceEvent, TraceRecord, TRACE_ARGS};

/// Tracer ids (the `current_tracer` selections).
pub const TRACER_NOP: u8 = 0;
pub const TRACER_FUNCTION: u8 = 1;
pub const TRACER_GRAPH: u8 = 2;

static TRACER: AtomicU8 = AtomicU8::new(TRACER_NOP);

/// The pseudo-event ids (outside every other range).
pub const FUNC_ID: u16 = 0x5001;
pub const GRAPH_ENTRY_ID: u16 = 0x5002;
pub const GRAPH_EXIT_ID: u16 = 0x5003;

/// The graph-instance marker event id (rides RetInstance.event_id).
pub const GRAPH_MARK: u16 = 0x6001;

/// The pseudo-events (static, NOT in the static EVENTS table — the
/// same convention as EVENT_TRACE_MARKER).
pub static EVENT_FTRACE_FUNC: TraceEvent = TraceEvent {
    group: "ftrace",
    name: "function",
    id: FUNC_ID,
    print_fmt: "\"%ps <- %ps\"",
    fields: "\tfield:unsigned long ip;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long parent_ip;\toffset:16;\tsize:8;\tsigned:0;\n",
    enabled: core::sync::atomic::AtomicBool::new(true),
    fmt_args: func_fmt,
    filter: super::filter::EventFilter::new(),
};
pub static EVENT_FTRACE_GRAPH_ENTRY: TraceEvent = TraceEvent {
    group: "ftrace",
    name: "graph_entry",
    id: GRAPH_ENTRY_ID,
    print_fmt: "\"%ps() {\"",
    fields: "\tfield:unsigned long ip;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:int depth;\toffset:16;\tsize:8;\tsigned:0;\n",
    enabled: core::sync::atomic::AtomicBool::new(true),
    fmt_args: graph_entry_fmt,
    filter: super::filter::EventFilter::new(),
};
pub static EVENT_FTRACE_GRAPH_EXIT: TraceEvent = TraceEvent {
    group: "ftrace",
    name: "graph_exit",
    id: GRAPH_EXIT_ID,
    print_fmt: "\"} %lluns\"",
    fields: "\tfield:unsigned long ip;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:int depth;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long duration_ns;\toffset:24;\tsize:8;\tsigned:0;\n",
    enabled: core::sync::atomic::AtomicBool::new(true),
    fmt_args: graph_exit_fmt,
    filter: super::filter::EventFilter::new(),
};

fn func_fmt(args: &[u64; TRACE_ARGS]) -> String {
    format!("{:#x} <- {:#x}", args[0], args[1])
}
fn graph_entry_fmt(args: &[u64; TRACE_ARGS]) -> String {
    format!("{:#x} depth {}", args[0], args[1])
}
fn graph_exit_fmt(args: &[u64; TRACE_ARGS]) -> String {
    format!("{:#x} depth {} dur {}ns", args[0], args[1], args[2])
}

/// Does `id` belong to the ftrace pseudo-events (the render path's
/// branch)?
pub fn owns(id: u16) -> bool {
    matches!(id, FUNC_ID | GRAPH_ENTRY_ID | GRAPH_EXIT_ID)
}

/// The pseudo-event with `id`.
pub fn event_by_id(id: u16) -> Option<&'static TraceEvent> {
    match id {
        FUNC_ID => Some(&EVENT_FTRACE_FUNC),
        GRAPH_ENTRY_ID => Some(&EVENT_FTRACE_GRAPH_ENTRY),
        GRAPH_EXIT_ID => Some(&EVENT_FTRACE_GRAPH_EXIT),
        _ => None,
    }
}

// ============================================================================
// The filter (set_ftrace_filter / set_ftrace_notrace)
// ============================================================================

/// Include filter: one bool per ksyms table entry (leaked at first
/// use; an EMPTY include filter means "trace everything not notraced"
/// — the reference's semantics).
static INCLUDE_ANY: AtomicBool = AtomicBool::new(false);

/// Set storage (INV-FTRACE-SETS: the leaked Box slices are written
/// once by ensure_sets under FTRACE_LOCK and their pointers published;
/// the element count always equals the live ksyms table length).
static FTRACE_LOCK: crate::sync::spinlock::Spinlock<()> = crate::sync::spinlock::Spinlock::new(());
static INCLUDE_PTR: AtomicUsize = AtomicUsize::new(0);
static NOTRACE_PTR: AtomicUsize = AtomicUsize::new(0);
static SETS_LEN: AtomicUsize = AtomicUsize::new(0);

/// The parsed glob lists (leaked, re-applied by refresh).
static GLOBS_PTR: AtomicUsize = AtomicUsize::new(0);
static NT_GLOBS_PTR: AtomicUsize = AtomicUsize::new(0);
static GLOBS_LEN: AtomicUsize = AtomicUsize::new(0);

fn ensure_sets() -> (&'static [AtomicBool], &'static [AtomicBool], usize) {
    let _g = FTRACE_LOCK.lock();
    let len = crate::debug::ksyms::INDEX.len();
    if SETS_LEN.load(Ordering::Relaxed) == len && INCLUDE_PTR.load(Ordering::Relaxed) != 0 {
        let ip = INCLUDE_PTR.load(Ordering::Relaxed);
        let np = NOTRACE_PTR.load(Ordering::Relaxed);
        return (
            edges::atomic_bool_slice(ip, len),
            edges::atomic_bool_slice(np, len),
            len,
        );
    }
    let inc: &'static [AtomicBool] = alloc::boxed::Box::leak(
        (0..len)
            .map(|_| AtomicBool::new(false))
            .collect::<alloc::vec::Vec<_>>()
            .into_boxed_slice(),
    );
    let notrace: &'static [AtomicBool] = alloc::boxed::Box::leak(
        (0..len)
            .map(|_| AtomicBool::new(false))
            .collect::<alloc::vec::Vec<_>>()
            .into_boxed_slice(),
    );
    INCLUDE_PTR.store(inc.as_ptr() as usize, Ordering::Release);
    NOTRACE_PTR.store(notrace.as_ptr() as usize, Ordering::Release);
    SETS_LEN.store(len, Ordering::Release);
    (inc, notrace, len)
}

fn set_globs(slot: &AtomicUsize, globs: &[String]) {
    let leaked: &'static [String] =
        alloc::boxed::Box::leak(globs.to_vec().into_boxed_slice());
    GLOBS_LEN.store(leaked.len(), Ordering::Relaxed);
    slot.store(leaked.as_ptr() as usize, Ordering::Relaxed);
}

fn load_globs(slot: &AtomicUsize) -> Vec<String> {
    let p = slot.load(Ordering::Relaxed);
    if p == 0 {
        return alloc::vec::Vec::new();
    }
    // SAFETY-EDGE pushed to edges::string_slice — the len for the
    // leaked slice is recovered from the fat pointer's OTHER half...
    // usize-only publication cannot carry it; store (ptr,len) packed:
    // ptr in GLOBS_PTR, len in GLOBS_LEN.
    let l = GLOBS_LEN.load(Ordering::Relaxed);
    edges::string_slice(p, l).to_vec()
}

/// Set the include filter from a list of globs (empty = all).
pub fn set_filter(globs: &[String]) {
    set_globs(&GLOBS_PTR, globs);
    apply_filters();
}

pub fn set_notrace(globs: &[String]) {
    set_globs(&NT_GLOBS_PTR, globs);
    apply_filters();
}

fn apply_filters() {
    let (inc, nt, len) = ensure_sets();
    let globs = load_globs(&GLOBS_PTR);
    let nt_globs = load_globs(&NT_GLOBS_PTR);
    let mut any = false;
    for b in inc.iter() {
        b.store(false, Ordering::Relaxed);
    }
    for b in nt.iter() {
        b.store(false, Ordering::Relaxed);
    }
    for g in &globs {
        for i in 0..len {
            if glob_match(g, crate::debug::ksyms::symbol_name(i)) {
                inc[i].store(true, Ordering::Relaxed);
                any = true;
            }
        }
    }
    for g in &nt_globs {
        for i in 0..len {
            if glob_match(g, crate::debug::ksyms::symbol_name(i)) {
                nt[i].store(true, Ordering::Relaxed);
            }
        }
    }
    INCLUDE_ANY.store(any, Ordering::Relaxed);
    refresh();
}

/// The current include-glob list (the set_ftrace_filter file body).
pub fn filter_globs() -> Vec<String> {
    load_globs(&GLOBS_PTR)
}

/// The current notrace-glob list (the set_ftrace_notrace file body).
pub fn notrace_globs() -> Vec<String> {
    load_globs(&NT_GLOBS_PTR)
}

/// The reference's fnmatch-style glob: `*` and `?` (character classes
/// and braces are not part of the ftrace filter language's common use).
pub fn glob_match(pattern: &str, name: &str) -> bool {
    glob_inner(pattern.as_bytes(), name.as_bytes())
}

fn glob_inner(p: &[u8], s: &[u8]) -> bool {
    if p.is_empty() {
        return s.is_empty();
    }
    match p[0] {
        b'*' => {
            for i in 0..=s.len() {
                if glob_inner(&p[1..], &s[i..]) {
                    return true;
                }
            }
            false
        }
        b'?' => !s.is_empty() && glob_inner(&p[1..], &s[1..]),
        c => !s.is_empty() && s[0] == c && glob_inner(&p[1..], &s[1..]),
    }
}

/// Should symbol index i be traced?
fn wants(i: usize, inc: &[AtomicBool], nt: &[AtomicBool], any_include: bool) -> bool {
    if nt[i].load(Ordering::Relaxed) {
        return false;
    }
    if any_include {
        inc[i].load(Ordering::Relaxed)
    } else {
        true
    }
}

/// available_filter_functions body: every TEXT symbol the engines can
/// patch (in-place stepping has no relocation restriction — the
/// blacklist paths are excluded, they are refuse-at-install anyway).
pub fn available_filter_functions() -> String {
    let (_inc, nt, len) = ensure_sets();
    let mut out = String::new();
    for i in 0..len {
        let (name, _addr, _size, typ) = ksym_entry(i);
        if !matches!(typ, b'T' | b't' | b'W' | b'w') {
            continue;
        }
        if kprobe::blacklisted(name) {
            continue;
        }
        if nt[i].load(Ordering::Relaxed) {
            continue; // notraced functions are not listed (reference)
        }
        out.push_str(name);
        out.push('\n');
    }
    out
}

// ============================================================================
// The patched-address registry (dispatch membership, O(1))
// ============================================================================

/// Open-addressed map: addr -> packed original bytes (u32, big-endian
/// in the low 4 bytes; count in the high 8 bits is the per-PAGE count,
/// stored in the parallel PAGE_SET).
/// Registry capacity. Sized ABOVE the whole text-symbol table (the
/// unfiltered function tracer patches every candidate symbol): the
/// x86_64 DEBUG build carries 34,158 text symbols, which overflowed
/// the old 32,768-slot table — marks then failed while the poke still
/// planted the int3, and the next hit on such a site panicked on the
/// legacy kernel-int3 path (found live, dbg-matrix2 audit boot
/// 2026-12-02; the same capacity ceiling is why the filtered drills
/// never saw it). Debug-active builds only (this whole module).
const ADDR_SET_SIZE: usize = 65536;
static ADDR_SET: [AtomicU64; ADDR_SET_SIZE] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; ADDR_SET_SIZE]
};

/// Per-page patched-function counts (the dispatch fast path checks
/// page membership first — one hash probe instead of two).
const PAGE_SET_SIZE: usize = 16384;
static PAGE_SET: [AtomicU64; PAGE_SET_SIZE] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; PAGE_SET_SIZE]
};

fn addr_hash(a: u64) -> usize {
    ((a.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 29) as usize % ADDR_SET_SIZE
}

fn page_hash(p: u64) -> usize {
    ((p.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> 29) as usize % PAGE_SET_SIZE
}

// Parallel key array: slot i holds addr (0 = empty) aligned with
// ADDR_SET slot i (same probe order; INV-FTRACE-MAP: the (key,val)
// pair is written under the POKE_LOCK and one address has at most one
// mark).
static ADDR_KEYS: [AtomicU64; ADDR_SET_SIZE] = {
    const Z: AtomicU64 = AtomicU64::new(0);
    [Z; ADDR_SET_SIZE]
};

/// Publish the dispatch entry for `addr`. FALSE = no slot (registry
/// saturated): the caller MUST NOT plant the int3 — an unmarked int3
/// would panic on the legacy dispatch path (see ADDR_SET_SIZE).
fn addr_mark_full(addr: u64, orig: &[u8], plen: usize) -> bool {
    let mut packed = 0u32;
    for (i, b) in orig.iter().take(plen).enumerate() {
        packed |= (*b as u32) << (24 - 8 * i);
    }
    let val = ((plen as u64) << 32) | packed as u64;
    let mut h = addr_hash(addr);
    for _ in 0..64 {
        match ADDR_KEYS[h].compare_exchange(0, addr, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                // The key is published BEFORE the value: a claimer that
                // wins the race in between reads plen 0 (a real mark
                // never carries plen 0 — patches are 1..4 bytes) and
                // treats the site as mid-publication: the bytes are
                // still ORIGINAL there (the poke follows the mark), so
                // the transparent passthrough is the correct action.
                ADDR_SET[h].store(val, Ordering::Release);
                page_bump(addr >> 12, 1);
                return true;
            }
            Err(cur) if cur == addr => return true,
            Err(_) => {}
        }
        h = (h + 1) % ADDR_SET_SIZE;
    }
    false
}

/// Peek a mark's original bytes WITHOUT retiring it (the disable path
/// restores the text before retiring — see refresh's disable order).
fn addr_peek(addr: u64) -> Option<([u8; 4], usize)> {
    let mut h = addr_hash(addr);
    for _ in 0..64 {
        let cur = ADDR_KEYS[h].load(Ordering::Acquire);
        if cur == 0 {
            return None;
        }
        if cur == addr {
            let val = ADDR_SET[h].load(Ordering::Acquire);
            let plen = (val >> 32) as usize;
            let packed = (val & 0xffff_ffff) as u32;
            let mut orig = [0u8; 4];
            for i in 0..plen.min(4) {
                orig[i] = (packed >> (24 - 8 * i)) as u8;
            }
            return Some((orig, plen));
        }
        h = (h + 1) % ADDR_SET_SIZE;
    }
    None
}

fn addr_unmark_full(addr: u64) -> Option<([u8; 4], usize)> {
    let mut h = addr_hash(addr);
    for _ in 0..64 {
        let cur = ADDR_KEYS[h].load(Ordering::Acquire);
        if cur == 0 {
            return None;
        }
        if cur == addr {
            let val = ADDR_SET[h].swap(0, Ordering::AcqRel);
            ADDR_KEYS[h].store(0, Ordering::Release);
            page_bump(addr >> 12, -1);
            let plen = (val >> 32) as usize;
            let packed = (val & 0xffff_ffff) as u32;
            let mut orig = [0u8; 4];
            for i in 0..plen.min(4) {
                orig[i] = (packed >> (24 - 8 * i)) as u8;
            }
            return Some((orig, plen));
        }
        h = (h + 1) % ADDR_SET_SIZE;
    }
    None
}

fn addr_is_marked(addr: u64) -> bool {
    let mut h = addr_hash(addr);
    for _ in 0..64 {
        let cur = ADDR_KEYS[h].load(Ordering::Acquire);
        if cur == 0 {
            return false;
        }
        if cur == addr {
            return true;
        }
        h = (h + 1) % ADDR_SET_SIZE;
    }
    false
}

/// Diagnostics face for the unclaimed-int3 panic (trap.rs): the mark
/// state is exactly what the dispatch gate read — an unclaimed int3 at
/// a MARKED address is a different bug from one at an unmarked address.
/// `probe_marked` re-runs the bounded probe; `scan_marked` walks the
/// WHOLE key table (O(n), panic-only): if scan finds the key but the
/// probe does not, the probe chain is broken (hash/cluster bug); if
/// neither finds it, the entry truly is retired while the byte is live.
pub fn is_marked_dbg(addr: u64) -> (bool, bool, u64, u64, u64, u64) {
    let probe = addr_is_marked(addr);
    let mut scan = false;
    for k in ADDR_KEYS.iter() {
        if k.load(Ordering::Acquire) == addr {
            scan = true;
            break;
        }
    }
    let (i3, db, rok, rmiss) = crate::trace::kprobe::dbg_counters();
    (probe, scan, i3, db, rok, rmiss)
}

fn page_bump(page: u64, delta: i64) {
    let mut hp = page_hash(page);
    for _ in 0..PAGE_SET_SIZE {
        let cur = PAGE_SET[hp].load(Ordering::Acquire);
        if cur == 0 || cur == u64::MAX {
            match PAGE_SET[hp].compare_exchange(
                cur,
                delta.max(0) as u64,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(_) => {}
            }
        } else {
            let next = (cur as i64 + delta) as u64;
            match PAGE_SET[hp].compare_exchange(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(_) => {}
            }
        }
        hp = (hp + 1) % PAGE_SET_SIZE;
    }
}

#[allow(dead_code)]
fn page_has(page: u64) -> bool {
    let mut hp = page_hash(page);
    for _ in 0..PAGE_SET_SIZE {
        let cur = PAGE_SET[hp].load(Ordering::Acquire);
        if cur == 0 {
            return false;
        }
        if cur != u64::MAX && cur > 0 {
            return true;
        }
        hp = (hp + 1) % PAGE_SET_SIZE;
    }
    false
}

// ============================================================================
// Tracer selection + batch patching
// ============================================================================

/// The current tracer name (`nop` / `function` / `function_graph`).
pub fn tracer_name() -> &'static str {
    match TRACER.load(Ordering::Relaxed) {
        TRACER_FUNCTION => "function",
        TRACER_GRAPH => "function_graph",
        _ => "nop",
    }
}

pub fn tracer_id() -> u8 {
    TRACER.load(Ordering::Relaxed)
}

/// Select the tracer (`current_tracer` write). Returns a negative errno
/// for an unknown tracer.
pub fn set_tracer(name: &str) -> i32 {
    let next = match name {
        "nop" => TRACER_NOP,
        "function" => TRACER_FUNCTION,
        "function_graph" => TRACER_GRAPH,
        _ => return crate::errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let prev = TRACER.swap(next, Ordering::AcqRel);
    if prev != next {
        refresh();
    }
    0
}

/// The breakpoint patch for the ORIGINAL bytes at an address (the
/// riscv64 patch length follows the first instruction's length).
fn patch_for(orig: [u8; 4]) -> ([u8; 4], usize) {
    kprobe::patch_for_orig(orig)
}

/// Re-patch the text to match (tracer state + filters). Batch over the
/// ksyms text symbols; each byte patch rides the POKE_LOCK'd fixmap
/// alias. On riscv64, only instructions the simulator supports are
/// patchable (arch_probe_ok).
fn refresh() {
    let t = TRACER.load(Ordering::Relaxed);
    let (inc, nt, len) = ensure_sets();
    let any_include = INCLUDE_ANY.load(Ordering::Relaxed);
    for i in 0..len {
        let (name, addr, _size, typ) = ksym_entry(i);
        if !matches!(typ, b'T' | b't' | b'W' | b'w') {
            continue;
        }
        if kprobe::blacklisted(name) {
            continue;
        }
        let should = t != TRACER_NOP && wants(i, inc, nt, any_include);
        let is_marked = addr_is_marked(addr);
        if should && !is_marked {
            let mut orig = [0u8; 4];
            if !edges::text_read(addr, &mut orig) {
                continue;
            }
            #[cfg(target_arch = "riscv64")]
            if !super::kprobe::rv_probe_ok(orig) {
                continue;
            }
            let (patch, plen) = patch_for(orig);
            if plen == 0 {
                continue;
            }
            let _g = kprobe::POKE_LOCK.lock_irqsave();
            // INV-KPROBE-1 discipline (the kprobe engine's own order):
            // publish the dispatch entry FIRST, then plant the byte.
            // Poking first left a window where a racing CPU that trapped
            // on the fresh int3 found NO entry and fell through to the
            // legacy "kernel-mode int3" panic (found live on the
            // dbg-matrix2 audit boot, 2026-12-02: enable of the function
            // tracer with the shell running on the peer CPU). A marked
            // entry whose byte is not yet planted is harmless — a trap
            // at the address requires the planted byte. A FAILED mark
            // (registry saturated) skips the poke entirely — the site
            // just stays untraced, never half-armed.
            if addr_mark_full(addr, &orig, plen) && !edges::text_poke(addr, &patch[..plen]) {
                // Poke failed: retract the entry (the text is unchanged).
                addr_unmark_full(addr);
            }
        } else if !should && is_marked {
            let _g = kprobe::POKE_LOCK.lock_irqsave();
            // Disable order: RESTORE the bytes first, THEN retire the
            // entry. Retiring first re-opens a window with the int3
            // planted and no entry — a trap in that window falls to the
            // legacy kernel-int3 panic. Restoring first keeps the entry
            // claimable (hit_record claims by mark) for any in-flight
            // trap; a trap AFTER the restore cannot happen (the byte is
            // gone). A concurrent hit that wins the unmark first is
            // fine: it restores the same bytes (idempotent) and steps.
            if let Some((orig, olen)) = addr_peek(addr) {
                if edges::text_poke(addr, &orig[..olen]) {
                    addr_unmark_full(addr);
                }
                // Poke failed: leave the entry marked (the int3 is
                // still live and claimable; the sweep retries).
            }
        }
    }
}

/// The text symbol entry (name, addr, size, type).
fn ksym_entry(i: usize) -> (&'static str, u64, u64, u8) {
    let e = crate::debug::ksyms::INDEX[i];
    (crate::debug::ksyms::symbol_name(i), e.1, e.2, e.3)
}

// ============================================================================
// Dispatch hooks (called from kprobe::dispatch_hit on a trap that
// matched no kprobe entry)
// ============================================================================

/// What a function-tracer hit should do after recording.
pub struct FtraceHit {
    /// The original bytes (restored by the caller for the step).
    pub orig: [u8; 4],
    /// The patch length.
    pub plen: usize,
}

/// The ftrace hit check + record. Returns None when the address is not
/// ours (the caller falls through to the legacy handling).
///
/// INV-FTRACE-CLAIM (the invariant this function exists to hold): an
/// int3 byte at a site implies a live registry entry for it, at every
/// instant every CPU can observe. The diagnostic line in the unclaimed
/// int3 panic (trap.rs) settled the 2026-12-02 audit: the OLD claim
/// (retire the entry, THEN restore the byte) left a window where the
/// byte was 0xcc and the mark was gone — a peer CPU executing the same
/// hot function trapped inside that window and the dispatch refused
/// (`marked=false byte@addr=0xcc`), panicking on the legacy path. The
/// kprobe engine never has this race because its registry entry
/// OUTLIVES claims (only `active` toggles); this function now matches
/// that property: the claim RESTORES the bytes but KEEPS the mark —
/// only the disable path retires an entry, and only after the byte is
/// gone. Consequences:
/// - a second CPU that trapped on the same site microseconds behind
///   the first still finds the mark and claims the same way (the
///   record may duplicate — cosmetic; the reference's own concurrent
///   same-site hits degrade similarly);
/// - the #DB rearm replants the int3 on a site that stays marked (see
///   rearm: ensure-mark + poke, not skip-if-marked);
/// - `plen == 0` in the returned hit means the mark was retired
///   mid-claim (the disable won) or is mid-publication — the bytes at
///   the address are the ORIGINALS either way, and the caller must
///   transparently step (no record, no re-arm), never fall through to
///   the legacy kernel-int3 panic.
pub fn hit_record(addr: u64, regs: &mut crate::arch::pt_regs::PtRegs) -> Option<FtraceHit> {
    // Claim by MARK, not by tracer state: the disable path (refresh)
    // flips TRACER to nop BEFORE it walks the sites, so a trap on an
    // int3 planted by the enable side can arrive while the tracer
    // reads nop. What makes an int3 ours is the dispatch entry (the
    // mark), not the tracer selection.
    if !addr_is_marked(addr) {
        return None;
    }
    // Restore the bytes WITHOUT retiring the entry (INV-FTRACE-CLAIM).
    // A lost race against refresh's retire — or a mid-publication read
    // (key published, value not yet) — surfaces as plen 0: that is the
    // passthrough marker, NOT a miss (returning None here would fall
    // through to the legacy kernel-int3 panic).
    let (orig, plen) = match addr_peek(addr) {
        Some((o, p)) if p > 0 => (o, p),
        _ => return Some(FtraceHit { orig: [0u8; 4], plen: 0 }),
    };
    if !edges::text_poke(addr, &orig[..plen]) {
        // Restore failed: the int3 is still planted and the mark stays
        // (the site remains claimable). Do NOT pretend the claim
        // succeeded — a None here is the honest loud failure; entry
        // patches under POKE_LOCK via the fixmap alias do not fail in
        // practice (they are 1-4 in-page bytes).
        return None;
    }
    let t = TRACER.load(Ordering::Relaxed);
    if t == TRACER_FUNCTION {
        record_func(addr, regs);
    } else if t == TRACER_GRAPH {
        // function_graph: push the instance + rewrite the return.
        let depth = crate::sched::current()
            .map(|t| t.ret_stack_len())
            .unwrap_or(0);
        graph_entry(addr, regs, depth);
    }
    // t == TRACER_NOP: claimed but silent (the disable is in flight);
    // the caller still steps through and the nop-guarded rearm will
    // not replant.
    Some(FtraceHit { orig, plen })
}

/// Record the function-trace line (func <- caller).
fn record_func(addr: u64, regs: &crate::arch::pt_regs::PtRegs) {
    let mut slots = [0u64; TRACE_ARGS];
    slots[0] = addr;
    slots[1] = caller_addr(regs);
    if EVENT_FTRACE_FUNC.armed() {
        super::record(&EVENT_FTRACE_FUNC, slots);
    }
}

/// The caller's return address (what the reference's mcount handler
/// sees).
#[cfg(target_arch = "x86_64")]
fn caller_addr(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    edges::stack_qword(regs, 0).unwrap_or(0)
}

#[cfg(target_arch = "riscv64")]
fn caller_addr(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    regs.ra
}

#[cfg(target_arch = "aarch64")]
fn caller_addr(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    // The link register (x30) — compile-only in this lane (probes are
    // refused on aarch64; the graph/hit paths never fire).
    regs.regs.get(30).copied().unwrap_or(0)
}

/// Re-arm a stepped ftrace probe (the step-trap path calls this for
/// kind == STEP_FTRACE).
///
/// INV-FTRACE-CLAIM's replant face: the claim (hit_record) restores
/// the bytes but KEEPS the mark, so "marked" no longer implies "the
/// int3 is planted" — a marked site with original bytes is exactly
/// what a claimed-and-stepping site looks like. This replants
/// unconditionally (under POKE_LOCK): ensure the mark, then poke the
/// int3. The nop guard stays: a disabled tracer owns no planted sites,
/// and refresh's disable has already restored this one (or is about
/// to) — never resurrect a site the user turned off.
pub fn rearm(addr: u64) {
    if TRACER.load(Ordering::Relaxed) == TRACER_NOP {
        return;
    }
    let _g = kprobe::POKE_LOCK.lock_irqsave();
    // The original bytes come from memory (the text is ORIGINAL now —
    // the claim restored it); the patch length follows the instruction.
    let mut orig = [0u8; 4];
    if !edges::text_read(addr, &mut orig) {
        return;
    }
    let (patch, plen) = patch_for(orig);
    if plen == 0 {
        return;
    }
    // Ensure-mark (a concurrent claimant may have retired... no — the
    // claim KEEPS the mark; the mark can only be missing if this site
    // was NEVER marked, i.e. the enable's mark failed: publish it now
    // so the invariant cc-at-addr ⟹ marked holds), then plant.
    // INV-KPROBE-1 order (the rearm runs on the stepping CPU with
    // IF=0, but the PEER CPUs keep running and can trap on the fresh
    // int3 the instant it lands).
    if addr_mark_full(addr, &orig, plen) && !edges::text_poke(addr, &patch[..plen]) {
        addr_unmark_full(addr);
    }
}

// ============================================================================
// function_graph — entry + return capture
// ============================================================================

/// Arm a graph entry: push the instance and rewrite the return address,
/// then emit the opening record.
fn graph_entry(addr: u64, regs: &mut crate::arch::pt_regs::PtRegs, depth: usize) {
    let Some(task) = crate::sched::current() else {
        return;
    };
    let inst = kprobe::RetInstance {
        orig_ret: graph_orig_ret(regs),
        entry_ns: crate::drivers::timer::monotonic_ns_since_boot(),
        func: addr,
        args: [depth as u64, 0, 0],
        event_id: GRAPH_MARK,
    };
    if task.ret_stack_push(inst) {
        graph_rewrite_ret(regs, kprobe::kretprobe_trampoline_addr());
        let mut slots = [0u64; TRACE_ARGS];
        slots[0] = addr;
        slots[1] = depth as u64;
        if EVENT_FTRACE_GRAPH_ENTRY.armed() {
            super::record(&EVENT_FTRACE_GRAPH_ENTRY, slots);
        }
    }
    // Stack full: no rewrite — the function returns to its real
    // caller; only the caller's graph line closes (documented
    // degradation past RET_STACK_DEPTH).
}

#[cfg(target_arch = "x86_64")]
fn graph_orig_ret(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    edges::stack_qword(regs, 0).unwrap_or(0)
}

#[cfg(target_arch = "riscv64")]
fn graph_orig_ret(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    regs.ra
}

#[cfg(target_arch = "aarch64")]
fn graph_orig_ret(regs: &crate::arch::pt_regs::PtRegs) -> u64 {
    // Compile-only in this lane: probes are refused on aarch64, so the
    // graph path never fires (the PT_REGS lr field is the port target).
    let _ = regs;
    0
}

#[cfg(target_arch = "x86_64")]
fn graph_rewrite_ret(regs: &mut crate::arch::pt_regs::PtRegs, trampoline: u64) {
    edges::stack_write(regs, 0, trampoline);
}

#[cfg(target_arch = "riscv64")]
fn graph_rewrite_ret(regs: &mut crate::arch::pt_regs::PtRegs, trampoline: u64) {
    regs.ra = trampoline;
}

#[cfg(target_arch = "aarch64")]
fn graph_rewrite_ret(_regs: &mut crate::arch::pt_regs::PtRegs, _trampoline: u64) {
    // Compile-only in this lane (see graph_orig_ret).
}

/// The graph return path (the kretprobe trampoline handler calls this
/// for GRAPH_MARK instances). Emits the closing record with duration.
pub fn graph_exit(inst: &kprobe::RetInstance, _retval: u64) {
    let now = crate::drivers::timer::monotonic_ns_since_boot();
    let mut slots = [0u64; TRACE_ARGS];
    slots[0] = inst.func;
    slots[1] = inst.args[0]; // depth
    slots[2] = now.saturating_sub(inst.entry_ns);
    if EVENT_FTRACE_GRAPH_EXIT.armed() {
        super::record(&EVENT_FTRACE_GRAPH_EXIT, slots);
    }
}

// ============================================================================
// The trace-file renders
// ============================================================================

/// The graph header (the reference's function_graph legend).
pub fn graph_header() -> String {
    let mut out = String::new();
    out.push_str("# tracer: function_graph\n");
    out.push_str("#\n");
    out.push_str("# CPU  DURATION                  FUNCTION CALLS\n");
    out.push_str("# |     |   |                     |   |   |   |\n");
    out
}

/// One record line for the ftrace pseudo-events (replaces the standard
/// `name: args` shape):
/// - function tracer: the standard columns, FUNCTION column =
///   `func <- caller`;
/// - function_graph: the reference's ` CPU) DURATION | func()` tree.
pub fn render_record(record: &TraceRecord) -> String {
    match record.event_id {
        FUNC_ID => {
            let comm = comm_of(record);
            let ts_sec = record.ts_ns / 1_000_000_000;
            let ts_usec = (record.ts_ns % 1_000_000_000) / 1000;
            format!(
                "{comm:>16}-{pid:<7} [{cpu:03}] {flags} {sec:5}.{usec:06}: {func}\n",
                comm = comm,
                pid = record.pid,
                cpu = record.cpu,
                flags = core::str::from_utf8(&record.flags).unwrap_or("....."),
                sec = ts_sec,
                usec = ts_usec,
                func = func_line(&record.args),
            )
        }
        GRAPH_ENTRY_ID => {
            let depth = record.args[1] as usize;
            format!(
                " {cpu:>3})            | {indent}{func}() {{\n",
                cpu = record.cpu,
                indent = "|  ".repeat(depth),
                func = sym_of(record.args[0]),
            )
        }
        GRAPH_EXIT_ID => {
            let depth = record.args[1] as usize;
            let dur_ns = record.args[2];
            format!(
                " {cpu:>3}) {d:>5}.{frac:03} us | {indent}}} \n",
                cpu = record.cpu,
                d = dur_ns / 1_000,
                frac = dur_ns % 1_000,
                indent = "|  ".repeat(depth),
            )
        }
        _ => String::new(),
    }
}

fn comm_of(record: &TraceRecord) -> String {
    if record.pid == 0 {
        return "<idle>".to_string();
    }
    let end = record
        .comm
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(super::COMM_LEN);
    String::from_utf8_lossy(&record.comm[..end]).into_owned()
}

/// `func <- caller` with symbol names (the reference's function-trace
/// FUNCTION column).
fn func_line(args: &[u64; TRACE_ARGS]) -> String {
    format!("{} <- {}", sym_of(args[0]), sym_of(args[1]))
}

fn sym_of(addr: u64) -> String {
    crate::debug::ksyms::lookup(addr)
        .map(|(n, a, _)| format!("{}+0x{:x}", n, addr.wrapping_sub(a)))
        .unwrap_or_else(|| format!("{:#x}", addr))
}
