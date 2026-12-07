//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Runtime kernel symbol table — the backing store for Linux's
//! `/proc/kallsyms` and for symbolized stack traces.
//!
//! The table is produced at BUILD time: `build/gen-ksyms.py` runs `nm`
//! over the linked kernel ELF, keeps the text symbols and resolves their
//! demangled names from the DWARF info (`addr2line`), then writes
//! `ksyms_generated.rs`.
//!
//! Two properties make that work:
//!
//! - Only TEXT symbols go into the table, so the table itself lives in
//!   `.rodata` and the `.text` addresses it records stay identical
//!   across the two-pass build (the table's own size does not move
//!   `.text`).
//! - The generated file records the target it was built for, so a tree
//!   rebuilt for the other architecture cannot symbolize against the
//!   wrong addresses — the table is then simply ignored.
//!
//! The demangled names matter: the kernel is built with Rust's v0
//! mangling, so the raw ELF names (`_RNvMs3_NtNtCslPv9FFGBN4x_3rux...`)
//! are unreadable. The generator resolves them from the debug info.


// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]
use alloc::format;
use alloc::string::{String, ToString};

#[path = "ksyms_generated.rs"]
mod generated;

/// The target triple the table was generated for.
pub const TARGET: &str = generated::TARGET;



/// The symbol names, NUL-separated, in index order.
///
/// The names live in the sibling binary file that the build's symbol pass
/// writes; `include_bytes!` embeds them exactly once (a byte-string
/// literal would be emitted twice into .rodata).
pub static NAMES: &[u8] = include_bytes!("ksyms.bin");

/// The symbol index: (name offset into NAMES, address, size, ELF type).
pub static INDEX: &[(u32, u64, u64, u8)] = generated::INDEX;

/// Is the table usable for the running kernel?
///
/// A table generated for the other architecture has addresses that match
/// nothing — worse than no table, because a lookup would land on a
/// neighbouring symbol. The target check rejects it outright. (A
/// generation-time .text byte-stamp was tried in the dbg-active lane
/// and REMOVED: incremental codegen is not byte-stable across the two
/// passes — measured — so any generation-time byte compare rejects
/// legitimate builds. Probe safety rests on the two-pass discipline:
/// the table is regenerated for the exact binary that runs it —
/// `make build` / the lane's build-active.sh; a hand-driven single-pass
/// cargo build must not install probes.)
// ============================================================================
// kernel.kptr_restrict (the reference's address-masking knob)
// ============================================================================

/// The kptr_restrict level (0/1/2, reference default 0):
/// - 0: no restriction (addresses render to everyone);
/// - 1: masked unless the reader holds CAP_SYSLOG;
/// - 2: masked unconditionally.
/// The /proc/kallsyms renderer consumes this today; %pK formatting joins
/// the same policy when a printf-class formatter exists.
pub static KPTR_RESTRICT: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Current level (sysctl read-back).
pub fn kptr_restrict() -> u32 {
    KPTR_RESTRICT.load(core::sync::atomic::Ordering::Relaxed)
}

/// Sysctl write side (clamped by the caller to 0..=2).
pub fn set_kptr_restrict(v: u32) {
    KPTR_RESTRICT.store(v, core::sync::atomic::Ordering::Relaxed);
}

/// May the CURRENT reader see kernel addresses (kallsyms rows, future
/// %pK)? The reference's kallsyms_show_value semantics: level 0 = yes;
/// level 1 = yes only with CAP_SYSLOG; level 2 = never.
pub fn addresses_visible() -> bool {
    match kptr_restrict() {
        0 => true,
        1 => crate::security::capable(crate::security::CAP_SYSLOG),
        _ => false,
    }
}

pub fn table_valid() -> bool {
    if INDEX.is_empty() {
        return false;
    }
    #[cfg(target_arch = "riscv64")]
    const WANT: &str = "riscv64";
    #[cfg(feature = "aarch64")]
    const WANT: &str = "aarch64";
    #[cfg(target_arch = "x86_64")]
    const WANT: &str = "x86_64";
    if !TARGET.starts_with(WANT) {
        return false;
    }
    // A generation-time .text byte-stamp was tried (dbg-active lane)
    // and removed: the incremental codegen is not byte-stable across
    // the two passes (measured), so any generation-time byte compare
    // rejects legitimate builds. Probe safety rests on the two-pass
    // discipline — the table is regenerated for the exact binary that
    // runs it (see build/gen-ksyms.py, the note at the writer).
    true
}

/// The name of the symbol at `index` (the name blob entry, NUL ended).
fn name_at(index: usize) -> &'static str {
    let (off, _addr, _size, _typ) = INDEX[index];
    let start = off as usize;
    let rest = &NAMES[start..];
    let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
    core::str::from_utf8(&rest[..end]).unwrap_or("?")
}

/// The name of the symbol at `index`, verbatim.
///
/// The build's symbol pass stores the full demangled name (e.g.
/// "rux::arch::trap::do_trap" for kernel symbols, "memset" for C/asm
/// ones); nothing is added at print time so /proc/kallsyms and
/// backtraces show the symbol's real name, like Linux.
pub fn symbol_name(index: usize) -> &'static str {
    name_at(index)
}

/// Find the symbol that contains `pc`.
///
/// Returns (name, symbol address, symbol size). `None` when the
/// address is outside every known symbol.
pub fn lookup(pc: u64) -> Option<(&'static str, u64, u64)> {
    if !table_valid() {
        return None;
    }
    // Binary search for the last symbol whose address is <= pc.
    let mut lo = 0usize;
    let mut hi = INDEX.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if INDEX[mid].1 <= pc {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        return None;
    }
    let idx = lo - 1;
    let (_off, addr, size, _typ) = INDEX[idx];
    let name = name_at(idx);
    // A known size that ends before the pc means the address is in the
    // gap between two functions (padding or a symbol we do not have).
    if size > 0 && pc >= addr.saturating_add(size) {
        return None;
    }
    // A ZERO-SIZE symbol claims nothing by itself: it spans only up to
    // the next table entry (kallsyms contiguity). Without this bound a
    // size-0 entry that happens to sort below the pc — an assembly
    // label like __boot_page_tables_end, or the table's LAST entry —
    // "resolved" any higher address, so junk frame values (heap
    // pointers, small integers) symbolized as a real symbol. Observed
    // live on x86_64 (dbg-gaps GAP-4): a direct-map frame value
    // 0xffff88807ca20000 printed as __boot_page_tables_end, and any
    // value above the table's end matched the last entry.
    if size == 0 {
        match INDEX.get(idx + 1) {
            Some(next) if pc < next.1 => {}
            Some(_) => return None,
            // The table's last entry with size 0 claims nothing.
            None => return None,
        }
    }
    Some((name, addr, size))
}

/// Binary search: the index of the last symbol whose address is
/// `<= pc`, or None when pc falls before every symbol.
fn floor_index(pc: u64) -> Option<usize> {
    if !table_valid() {
        return None;
    }
    let mut lo = 0usize;
    let mut hi = INDEX.len();
    while lo < hi {
        let mid = (lo + hi) / 2;
        if INDEX[mid].1 <= pc {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo == 0 {
        None
    } else {
        Some(lo - 1)
    }
}

/// Find the symbol a RETURN ADDRESS belongs to.
///
/// Return addresses differ from execution pcs in exactly two shapes,
/// both the classic tail-region call (the `call` instruction is the
/// last thing in a function, so the ra sits at/past its very end) —
/// the shape panic/warn glue produces constantly:
///
/// 1. ra == the START of a symbol G whose predecessor F ends exactly
///    there (contiguous, both sized): the ra belongs to F, not to the
///    neighbor that merely owns the next address. Plain [`lookup`]
///    would print "G+0x0" (observed live on the riscv drill boot: glue
///    frames as core::fmt::num::exp_u128+0x0 instead of
///    core::panicking::panic_fmt+0x22).
/// 2. ra past a sized function's end, in the nm-table gap: [`lookup`]
///    returns None (the pc >= addr+size gap rule) and the frame prints
///    "?" and the walk stops (observed live on the x86_64 drill boot:
///    frame 1 "?" at panic_fmt+0x2c, trace truncated after one frame).
///    The ra belongs to the floor function.
///
/// Plain [`lookup`] stays the execution-pc semantic (a pc == symbol
/// start IS that function; a pc in a gap is in no known function).
pub fn lookup_ra(pc: u64) -> Option<(&'static str, u64, u64)> {
    let idx = floor_index(pc)?;
    let (_off, addr, size, _typ) = INDEX[idx];
    if size > 0 {
        if pc == addr && idx > 0 {
            let (_, paddr, psize, _ptyp) = INDEX[idx - 1];
            if psize > 0 && paddr.checked_add(psize) == Some(pc) {
                // shape 1: the predecessor's tail-region call
                return Some((name_at(idx - 1), paddr, psize));
            }
        }
        // inside the range, one past its end, or in the padding gap —
        // shape 2: return-address semantics, the floor function owns it
        return Some((name_at(idx), addr, size));
    }
    // size-0 floor (an assembly marker label): the owning function is
    // the nearest SIZED symbol below; bounded walk, then fall back.
    let mut k = idx;
    while k > 0 {
        k -= 1;
        let (_, a2, s2, _t2) = INDEX[k];
        if s2 > 0 {
            return Some((name_at(k), a2, s2));
        }
    }
    lookup(pc)
}

/// Linux-style symbol rendering: `func+0x1a/0x40`.
///
/// Linux prints the function name, the offset into it and the function
/// size, followed by `?` when the address could not be resolved. The
/// name is the stored symbol name verbatim — no prefix.
pub fn format_symbol(pc: u64) -> String {
    match lookup(pc) {
        Some((name, addr, size)) => {
            let off = pc - addr;
            if size > 0 {
                format!("{}+0x{:x}/0x{:x}", name, off, size)
            } else {
                format!("{}+0x{:x}", name, off)
            }
        }
        None => "?".to_string(),
    }
}
