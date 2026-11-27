//! vmstat counters and buddyinfo/zoneinfo printers
//!
//! Shrink stage (p23-shrink-mm, whole-subsystem move 2026-11-27): moved
//! out of the core's mm/hotpath.rs per the blueprint allocation table —
//! no staying-core caller by name, zero samples in the campaign hotmap
//! union (docs/development/core-hotmap.md). Compiled under the mm
//! service crate's crate-level forbid(unsafe_code).

#![forbid(unsafe_code)]

use core::sync::atomic::{Ordering, AtomicBool, AtomicI16, AtomicI32, AtomicI64, AtomicI8, AtomicIsize, AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicU8, AtomicUsize};

#[allow(unused_imports)]
use rux::mm::hotpath::*;

#[allow(unused_imports)]
use rux::mm::types::*;

#[allow(unused_imports)]
use rux::mm::r#unsafe::*;
use rux::mm::hotpath::num_online_nodes;

/// Page faults that had to go to the backing store (Linux's
/// `pgmajfault`).
///
/// Rux populates file-backed pages from the page cache rather than by
/// reading from the block device inside the fault handler, so there is
/// no fault-time disk read to classify yet — the counter stays 0 until
/// that path exists. It is wired (`note_major_fault`) so the plumbing
/// is in place when it does.
pub static PGMAJFAULT: AtomicU64 = AtomicU64::new(0);

/// Count one major page fault.
pub fn note_major_fault() {
    PGMAJFAULT.fetch_add(1, Ordering::Relaxed);
}

/// Print buddyinfo
pub fn print_buddyinfo() {
    for node_id in 0..num_online_nodes() {
        if let Some(node) = node_data(node_id) {
            crate::println!("Node {}, zone{}", node_id, "");

            // Print header
            crate::print!("  Order: ");
            for order in 0..=MAX_ORDER {
                crate::print!("{:4} ", order);
            }
            crate::println!("");

            // Print free count per zone
            for zone_type in [ZoneType::ZoneNormal, ZoneType::ZoneDma32, ZoneType::ZoneDma] {
                if let Some(zone) = node.zone(zone_type) {
                    if zone.is_initialized() {
                        crate::print!("  {:6} ", zone_type.name());
                        for order in 0..=MAX_ORDER {
                            crate::print!("{:4} ", zone.free_pages_order(order));
                        }
                        crate::println!("");
                    }
                }
            }
        }
    }
}

/// Print memory layout
pub fn print_zoneinfo() {
    for node_id in 0..num_online_nodes() {
        if let Some(node) = node_data(node_id) {
            crate::println!("Node {}", node_id);
            crate::println!("  spanned pages: {}", node.spanned_pages());
            crate::println!("  present pages: {}", node.present_pages());

            for zone_type in [ZoneType::ZoneDma, ZoneType::ZoneDma32, ZoneType::ZoneNormal, ZoneType::ZoneMovable] {
                if let Some(zone) = node.zone(zone_type) {
                    if zone.is_initialized() {
                        crate::println!("");
                        crate::println!("  zone {}", zone_type.name());
                        crate::println!("    start_pfn:     {:#x}", zone.start_pfn());
                        crate::println!("    spanned:       {}", zone.spanned_pages());
                        crate::println!("    present:       {}", zone.present_pages());
                        crate::println!("    managed:       {}", zone.managed_pages());
                        crate::println!("    free:          {}", zone.nr_free());
                        crate::println!("    buddy pages:");
                        for order in 0..=MAX_ORDER {
                            crate::println!("      order {}: {} blocks",
                                order, zone.free_pages_order(order));
                        }
                    }
                }
            }
        }
    }
}
