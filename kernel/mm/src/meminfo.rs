//! memory information reporting (meminfo/procfs presentation)
//!
//! Shrink stage (p23-shrink-mm, whole-subsystem move 2026-11-27): moved
//! out of the core's mm/hotpath.rs per the blueprint allocation table —
//! no staying-core caller by name, zero samples in the campaign hotmap
//! union (docs/development/core-hotmap.md). Compiled under the mm
//! service crate's crate-level forbid(unsafe_code).

#![forbid(unsafe_code)]

#[allow(unused_imports)]
use rux::mm::hotpath::*;

#[allow(unused_imports)]
use rux::mm::types::*;

#[allow(unused_imports)]
use rux::mm::r#unsafe::*;
use crate::pcp::cached_pages_per_cpu;

/// Get basic memory statistics (O(1), for hot paths like /proc/meminfo)
///
/// Only computes mem_total/mem_free/mem_available/mem_used from the zone
/// allocator's nr_free counter. Skips expensive buddy_stats, slab_stats,
/// and page_desc_stats scans.
pub fn get_basic_memory_info() -> MemoryInfo {
    let mut info = MemoryInfo::default();

    // Runtime total: the discovered USABLE RAM (present pages), not the
    // Kernel.toml nominal size and not the PFN-span descriptor count —
    // MemTotal must not lie on machines whose RAM differs from the config
    // value (fake-OOM family: the 4G box reported 2G while claiming to
    // manage all of it) nor on split maps where the span includes MMIO
    // holes (span-counted totals overstated RAM by the hole size).
    let total = rux::mm::hotpath::present_pages() * PAGE_SIZE;
    if let Some(node) = first_online_node() {
        let free_pages = node.free_pages();
        info.mem_free = free_pages * PAGE_SIZE;
        info.mem_available = free_pages * PAGE_SIZE;
        info.mem_total = total;
        info.mem_used = info.mem_total.saturating_sub(info.mem_free);
    } else {
        info.mem_total = total;
        info.mem_free = 0;
        info.mem_used = info.mem_total;
        info.mem_available = 0;
    }

    info
}

/// Get complete memory statistics (includes expensive full scans)
pub fn get_memory_info() -> MemoryInfo {
    let mut info = get_basic_memory_info();

    // Heap memory statistics
    let buddy_stats = buddy_stats();
    info.heap_total = buddy_stats.heap_size;
    info.heap_used = buddy_stats.used_bytes;
    info.heap_free = buddy_stats.free_bytes;

    // Slab statistics
    let slab_stats = slab_stats();
    info.slab_pages = slab_stats.total_pages;
    info.slab_allocs = slab_stats.cache_stats.iter().map(|c| c.alloc_count).sum();
    info.slab_frees = slab_stats.cache_stats.iter().map(|c| c.free_count).sum();

    // Per-CPU Pages: real counts from the pcp rows (INV-PCP-2: these
    // frames are already included in the zone free_pages counters).
    info.pcp_pages = crate::pcp::cached_pages_per_cpu();

    // Page descriptor statistics
    let page_stats = page_desc_stats();
    info.pages_free = page_stats.free_pages;
    info.pages_used = page_stats.used_pages;
    info.pages_reserved = page_stats.reserved_pages;
    info.pages_mapped = page_stats.mapped_pages;
    info.pages_dirty = page_stats.dirty_pages;
    info.pages_cow = page_stats.cow_pages;
    info.pages_anon = page_stats.anonymous_pages;

    info
}

/// Print memory statistics
pub fn print_memory_info() {
    let info = get_memory_info();
    crate::println!("{}", info.format());
}

/// Get memory usage summary
pub fn get_memory_summary() -> MemorySummary {
    let info = get_basic_memory_info();

    let total_mb = info.mem_total / 1024 / 1024;
    let used_mb = info.mem_used / 1024 / 1024;
    let free_mb = info.mem_free / 1024 / 1024;

    let heap_usage_percent = if info.heap_total > 0 {
        info.heap_used * 100 / info.heap_total
    } else {
        0
    };

    MemorySummary {
        total_mb,
        used_mb,
        free_mb,
        heap_usage_percent,
    }
}

/// Check if memory is low (for OOM warning)
pub fn is_memory_low() -> bool {
    let info = get_basic_memory_info();

    // If free memory is less than 5% of total, consider memory low
    if info.mem_total > 0 {
        info.mem_free * 100 / info.mem_total < 5
    } else {
        false
    }
}

/// Check if OOM should be triggered
pub fn should_trigger_oom() -> bool {
    let info = get_basic_memory_info();

    // If free memory is less than 1% of total, trigger OOM
    if info.mem_total > 0 {
        info.mem_free * 100 / info.mem_total < 1
    } else {
        false
    }
}
