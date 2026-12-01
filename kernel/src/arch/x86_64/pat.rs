//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! PAT memtype view — the reference's `/sys/kernel/debug/x86/
//! pat_memtype_list` (arch/x86/mm/pat/memtype.c, debugfs file in the
//! arch debugfs dir, mode S_IRUSR, late_initcall).
//!
//! Honest scope (the do-not-invent rule): Rux does NOT program the
//! IA32_PAT MSR — every boot runs the power-on default PAT, caching is
//! write-back by default, and the ONLY memtype the kernel programs is
//! uncached (PWT|PCD PTE bits, `PageTableEntry::IO`) on device
//! mappings. The memtype tracking is therefore exactly the set of
//! physical ranges the kernel programs uncached, and it is composed
//! from the live mapping registries rather than a separate tree that
//! could drift from what is actually programmed:
//!
//! - the fixed device-alias identity windows (`memory_layout.rs`:
//!   DEVICE_ALIAS 0xb0000000+0x50000000 — ECAM / PCI hole / IOAPIC /
//!   LAPIC all sit inside — and DEVICE_ALIAS64 4GiB+64GiB for the
//!   firmware-placed high BARs);
//! - the boot-time extra identity windows (`mmu_init::EXTRA_WINDOWS`,
//!   `ioremap_device_window`);
//! - the dynamic per-BAR ioremap chunks (`mmu_init::DYN_BARS`,
//!   `ioremap_bar_kernel` — boot-permanent by contract, no teardown).
//!
//! Overlapping entries merge at render time (the reference's interval
//! tree stores merged reservations; the union here is what the CPU
//! actually sees uncached). Every line uses the reference grammar
//! (`memtype_seq_show`): `PAT: [mem 0x%016Lx-0x%016Lx] %s\n` with the
//! END INCLUSIVE, memtype name `uncached` (PWT|PCD = _PAGE_UC in the
//! reference's cattr naming).
#![forbid(unsafe_code)]

use alloc::vec::Vec;

/// One uncached range: [start, end) physical.
struct Range {
    start: u64,
    end: u64, // exclusive
}

/// Compose the memtype list: every range the kernel programs uncached,
/// sorted by start, overlaps merged (the reference interval-tree
/// behavior). Callers own the fixed constants; EXTRA_WINDOWS / DYN_BARS
/// are read live (Relaxed/Acquire loads — the same read pattern the PTE
/// walkers use; boot-permanent entries so no ABA concern).
pub fn ranges() -> Vec<(u64, u64)> {
    use crate::arch::mm::memory_layout as ml;
    let mut v: Vec<Range> = Vec::new();

    // Fixed device-alias identity windows (programmed by
    // mmu_init::setup_device_mappings, uncached 2MB/1GB leaves).
    v.push(Range {
        start: ml::DEVICE_ALIAS_PHYS_BASE as u64,
        end: ml::DEVICE_ALIAS_PHYS_BASE as u64 + ml::DEVICE_ALIAS_SIZE as u64,
    });
    v.push(Range {
        start: ml::DEVICE_ALIAS64_PHYS_BASE as u64,
        end: ml::DEVICE_ALIAS64_PHYS_BASE as u64 + ml::DEVICE_ALIAS64_SIZE as u64,
    });

    // Boot-time extra identity windows (ioremap_device_window callers).
    for i in 0..super::mm::mmu_init::EXTRA_WINDOW_SLOTS {
        let base = super::mm::mmu_init::EXTRA_WINDOWS.base[i]
            .load(core::sync::atomic::Ordering::Acquire);
        let size = super::mm::mmu_init::EXTRA_WINDOWS.size[i]
            .load(core::sync::atomic::Ordering::Acquire);
        if base != 0 && size != 0 {
            v.push(Range {
                start: base,
                end: base + size,
            });
        }
    }

    // Dynamic per-BAR ioremap chunks (ioremap_bar_kernel).
    for i in 0..super::mm::mmu_init::DYN_BAR_SLOTS {
        let pa = super::mm::mmu_init::DYN_BARS.pa_base[i]
            .load(core::sync::atomic::Ordering::Acquire);
        let pa_end = super::mm::mmu_init::DYN_BARS.pa_end[i]
            .load(core::sync::atomic::Ordering::Acquire);
        if pa != 0 && pa_end > pa {
            v.push(Range {
                start: pa,
                end: pa_end,
            });
        }
    }

    // Sort + merge (the reference interval tree stores a merged,
    // non-overlapping set).
    v.sort_by(|a, b| a.start.cmp(&b.start).then(a.end.cmp(&b.end)));
    let mut merged: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for r in v {
        match merged.last_mut() {
            // Overlapping or touching: extend (a touch merges — the
            // reference merges adjacent reservations of one type).
            Some(last) if r.start <= last.1 => {
                if r.end > last.1 {
                    last.1 = r.end;
                }
            }
            _ => merged.push((r.start, r.end)),
        }
    }
    merged
}

/// The debugfs file body: one `PAT: [mem 0x..-0x..] uncached` line per
/// merged range, reference grammar, end INCLUSIVE.
pub fn render() -> Vec<u8> {
    let mut out = Vec::with_capacity(64 * ranges().len() + 16);
    for (start, end) in ranges() {
        // "PAT: [mem 0x%016Lx-0x%016Lx] %s\n"
        out.extend_from_slice(b"PAT: [mem 0x");
        hex16(&mut out, start);
        out.extend_from_slice(b"-0x");
        hex16(&mut out, end.saturating_sub(1));
        out.extend_from_slice(b"] uncached\n");
    }
    out
}

/// 16-hex-digit zero-padded printer (the %016Lx shape, lowercase).
fn hex16(out: &mut Vec<u8>, v: u64) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut buf = [0u8; 16];
    let mut val = v;
    for i in (0..16).rev() {
        buf[i] = DIGITS[(val & 0xf) as usize];
        val >>= 4;
    }
    out.extend_from_slice(&buf);
}

/// Publish `/x86/pat_memtype_list` (0400 — the reference's S_IRUSR) in
/// debugfs. Called from debug::init() after the debugfs root exists.
/// The reference gates the file on pat_enabled(); Rux's PWT|PCD uncached
/// programming is unconditional, so the file always exists (the list is
/// honest even when it names only the fixed windows).
pub fn register_debugfs() {
    use crate::fs::debugfs;
    if !debugfs::create_dir("/x86") {
        return;
    }
    debugfs::create_file(
        "/x86/pat_memtype_list",
        0o400,
        || render(),
        None::<fn(&[u8]) -> i32>,
    );
}
