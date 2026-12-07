#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! /proc/vmstat and /proc/buddyinfo — Linux's memory statistics.
//!
//! /proc/vmstat is a flat "key value" list, one statistic per line
//! (Linux's fs/proc/vmstat.c). The keys below are Linux's names; the
//! ones Rux has no machinery for (NUMA, workingset, writeback, swap)
//! report zero, which is what a Linux box without those features
//! reports too.
//!
//! /proc/buddyinfo lists the free pages per order, per zone:
//!
//! ```text
//! Node 0, zone   Normal 129316  64015  23064  12589 ...
//! ```
//!
//! /proc/zoneinfo renders the per-zone rows (mm/vmstat.c
//! zoneinfo_show_print): the pages free/boost/min/low/high/spanned/
//! present/managed block, the per-zone stat item rows and the
//! node_unreclaimable/start_pfn trailer. Honest subset: the reference's
//! promo/cma watermark rows, the protection line (lowmem_reserve — no
//! such machinery here) and the pagesets section (the PCP counts live
//! behind the pcp module's audited raw-pointer peeks) are omitted, not
//! faked; boost reports 0 (the watermark_boost machinery is absent and
//! the reference reports 0 whenever no boost is pending).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

/// The zones Linux reports, in Linux's order.
const ZONE_ORDER: [crate::mm::zone::ZoneType; 4] = [
    crate::mm::zone::ZoneType::ZoneDma,
    crate::mm::zone::ZoneType::ZoneDma32,
    crate::mm::zone::ZoneType::ZoneNormal,
    crate::mm::zone::ZoneType::ZoneMovable,
];

/// Linux's zone names for /proc/buddyinfo.
fn zone_name(zone: crate::mm::zone::ZoneType) -> &'static str {
    match zone {
        crate::mm::zone::ZoneType::ZoneDma => "DMA",
        crate::mm::zone::ZoneType::ZoneDma32 => "DMA32",
        crate::mm::zone::ZoneType::ZoneNormal => "Normal",
        crate::mm::zone::ZoneType::ZoneMovable => "Movable",
        // ZoneCount is a sentinel, not a real zone.
        _ => "Unknown",
    }
}

/// Total free pages across all zones (Linux's `nr_free_pages`).
fn nr_free_pages() -> u64 {
    let mut total = 0u64;
    // SAFETY: diagnostic read-only node access.
    if let Some(node) =  crate::mm::pglist::first_online_node()  {
        for zt in ZONE_ORDER {
            if let Some(zone) = node.zone(zt) {
                if zone.is_initialized() {
                    total += zone.stats().free_pages as u64;
                }
            }
        }
    }
    total
}

/// Generate /proc/vmstat content (Linux key/value format).
///
/// leg-34: derived by `procfile!` (rust-design-headroom §4) — the
/// field list below is the single artifact that produces both the
/// rendered bytes and `VMSTAT_FIELDS`; the shape test and the exact-
/// bytes snapshot in `mod vmstat_file_tests` pin the format.
crate::procfile! {
    /// /proc/vmstat — flat key-value stats, Linux mm/vmstat.c order
    /// (zone/page state, page allocator, block I/O / swap).
    vmstat() fields VMSTAT_FIELDS test vmstat_shape -> Vec<u8> kv {
        // --- zone / page state ---
        "nr_free_pages" => nr_free_pages(),
    "nr_zone_inactive_anon" => 0,
    "nr_zone_active_anon" => 0,
    "nr_zone_inactive_file" => 0,
    "nr_zone_active_file" => 0,
    "nr_zone_unevictable" => 0,
    "nr_zone_write_pending" => 0,
    "nr_mlock" => 0,
    "nr_zspages" => 0,
    "nr_free_cma" => 0,
    "nr_unaccepted" => 0,
    "numa_hit" => 0,
    "numa_miss" => 0,
    "numa_foreign" => 0,
    "numa_interleave" => 0,
    "numa_local" => 0,
    "numa_other" => 0,
    "nr_inactive_anon" => 0,
    "nr_active_anon" => 0,
    "nr_inactive_file" => 0,
    "nr_active_file" => 0,
    "nr_unevictable" => 0,
    "nr_slab_reclaimable" => 0,
    "nr_slab_unreclaimable" => 0,
    "nr_isolated_anon" => 0,
    "nr_isolated_file" => 0,
    "workingset_nodes" => 0,
    "workingset_refault_anon" => 0,
    "workingset_refault_file" => 0,
    "workingset_activate_anon" => 0,
    "workingset_activate_file" => 0,
    "workingset_restore_anon" => 0,
    "workingset_restore_file" => 0,
    "workingset_nodereclaim" => 0,
    "nr_anon_pages" => 0,
    "nr_mapped" => 0,
    "nr_file_pages" => 0,
    "nr_dirty" => 0,
    "nr_writeback" => 0,
    // --- page allocator ---
    "pgfault" => crate::mm::vmstat::PGFAULT.load(Ordering::Relaxed),
    "pgmajfault" => crate::mm::vmstat::PGMAJFAULT.load(Ordering::Relaxed),
    "pgfree" => crate::mm::vmstat::PGFREE.load(Ordering::Relaxed),
    // Linux's pgalloc_* order follows the zone-type enum
    // (mm/vmstat.c VMSTAT_ITEMS): DMA, DMA32, Normal, Movable.
    "pgalloc_dma" => crate::mm::vmstat::PGALLOC_DMA.load(Ordering::Relaxed),
    "pgalloc_dma32" => crate::mm::vmstat::PGALLOC_DMA32.load(Ordering::Relaxed),
    "pgalloc_normal" => crate::mm::vmstat::PGALLOC_NORMAL.load(Ordering::Relaxed),
    "pgalloc_movable" => crate::mm::vmstat::PGALLOC_MOVABLE.load(Ordering::Relaxed),
    "pgactivate" => 0,
    "pgdeactivate" => 0,
    "pglazyfree" => 0,
    "pgrefill" => 0,
    "pgsteal_kswapd" => 0,
    "pgsteal_direct" => 0,
    "pgscan_kswapd" => 0,
    "pgscan_direct" => 0,
    "pgpromote_success" => 0,
    "pgpromote_failed" => 0,
    // --- block I/O / swap ---
    "pgpgin" => 0,
    "pgpgout" => 0,
    "pswpin" => 0,
    "pswpout" => 0,
    }
}

pub fn generate() -> Vec<u8> {
    vmstat()
}

/// Exact-bytes snapshot (the author's conscious act — see procfile.rs):
/// the pre-conversion renderer's output for all-zero counters plus a
/// known free count, pinned so any future field/width/order edit that
/// changes bytes fails here and forces a deliberate snapshot update.
/// Generate /proc/buddyinfo content: the free pages per order, per
/// zone (Linux's fs/proc/vmstat.c buddyinfo_show).
pub fn generate_buddyinfo() -> Vec<u8> {
    let mut out = String::new();
    // SAFETY: diagnostic read-only node access.
    if let Some(node) =  crate::mm::pglist::first_online_node()  {
        for zt in ZONE_ORDER {
            let zone = match node.zone(zt) {
                Some(z) if z.is_initialized() => z,
                _ => continue,
            };
            let stats = zone.stats();
            out.push_str(&format!(
                "Node {}, zone {:>8} ",
                stats.node_id,
                zone_name(zt)
            ));
            // Linux prints each order count as "%6lu " — right-aligned
            // in six columns plus one trailing space (mm/vmstat.c
            // frag_show_print), so the line ends with a space too.
            for order in 0..stats.free_blocks.len() {
                out.push_str(&format!("{:>6} ", stats.free_blocks[order]));
            }
            out.push('\n');
        }
    }
    out.into_bytes()
}

/// The per-zone stat item rows of /proc/zoneinfo: the reference's
/// NR_VM_ZONE_STAT_ITEMS block (mm/vmstat.c zoneinfo_show_print's
/// `"      %-12s %lu"` rows). Only nr_free_pages carries a real per-zone
/// value here; the rest report 0 — the same zero-report the global
/// /proc/vmstat rows above carry for the absent accounting, and what a
/// reference box without those features reports.
const ZONE_STAT_ITEMS: [(&str, fn(&ZoneStatsSnapshot) -> u64); 12] = [
    ("nr_free_pages", |s| s.free_pages as u64),
    ("nr_zone_inactive_anon", |_| 0),
    ("nr_zone_active_anon", |_| 0),
    ("nr_zone_inactive_file", |_| 0),
    ("nr_zone_active_file", |_| 0),
    ("nr_zone_unevictable", |_| 0),
    ("nr_zone_write_pending", |_| 0),
    ("nr_mlock", |_| 0),
    ("nr_zspages", |_| 0),
    ("nr_free_cma", |_| 0),
    ("nr_isolated_anon", |_| 0),
    ("nr_isolated_file", |_| 0),
];

/// Alias so the stat table can name its input (the zone.stats()
/// snapshot type spelled out — ZoneStats itself).
type ZoneStatsSnapshot = crate::mm::zone::ZoneStats;

/// Generate /proc/zoneinfo content: one block per initialized zone
/// (mm/vmstat.c zoneinfo_show_print — the pages/watermark block, the
/// per-zone stat rows and the node_unreclaimable/start_pfn trailer).
pub fn generate_zoneinfo() -> Vec<u8> {
    let mut out = String::new();
    if let Some(node) = crate::mm::pglist::first_online_node() {
        for zt in ZONE_ORDER {
            let zone = match node.zone(zt) {
                Some(z) if z.is_initialized() => z,
                _ => continue,
            };
            let stats = zone.stats();
            // Header: "Node %d, zone %8s" (no trailing newline — the
            // pages block opens with its own).
            out.push_str(&format!("Node {}, zone {:>8}", stats.node_id, zone_name(zt)));
            // The pages/watermark block: free/boost/min/low/high/
            // spanned/present/managed (the reference's promo/cma rows
            // omitted — no promotion or CMA machinery; see module doc).
            out.push_str(&format!(
                "\n  pages free     {}\n        boost    {}\n        min      {}\n        low      {}\n        high     {}\n        spanned  {}\n        present  {}\n        managed  {}",
                stats.free_pages,
                0u64, // watermark_boost — never set by any Rux path
                zone.watermark(crate::mm::zone::WMARK_MIN),
                zone.watermark(crate::mm::zone::WMARK_LOW),
                zone.watermark(crate::mm::zone::WMARK_HIGH),
                stats.spanned_pages,
                stats.present_pages,
                stats.managed_pages,
            ));
            // The per-zone stat rows ("      %-12s %lu").
            for (name, get) in ZONE_STAT_ITEMS.iter() {
                out.push_str(&format!("      {:<12} {}\n", name, get(&stats)));
            }
            // The trailer (the reference's node_unreclaimable +
            // start_pfn; its highatomic rows omitted — no such pool).
            out.push_str(&format!(
                "  node_unreclaimable:  {}\n  start_pfn:           {}\n",
                0u32, stats.start_pfn
            ));
        }
    }
    out.into_bytes()
}
