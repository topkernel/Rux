//! zone watermarks, selection and diagnostics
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


/// Print zone information
pub fn print_zone_info(zone: &Zone) {
    crate::println!("Zone {} (Node {}):", zone.zone_type().name(), zone.node_id());
    crate::println!("  Start PFN:    {:#x}", zone.start_pfn());
    crate::println!("  End PFN:      {:#x}", zone.end_pfn());
    crate::println!("  Spanned:      {} pages ({} MB)",
        zone.spanned_pages(),
        zone.spanned_pages() * PAGE_SIZE / (1024 * 1024));
    crate::println!("  Present:      {} pages", zone.present_pages());
    crate::println!("  Managed:      {} pages", zone.managed_pages());
    crate::println!("  Free:         {} pages ({} MB)",
        zone.nr_free(),
        zone.nr_free() * PAGE_SIZE / (1024 * 1024));
    crate::println!("  Watermarks:   min={} low={} high={}",
        zone.watermark(WMARK_MIN),
        zone.watermark(WMARK_LOW),
        zone.watermark(WMARK_HIGH));
    crate::println!("  Free blocks per order:");
    for order in 0..=MAX_ORDER {
        let nr = zone.free_pages_order(order);
        if nr > 0 {
            crate::println!("    Order {}: {} blocks ({} pages each)",
                order, nr, 1usize << order);
        }
    }
}

/// Select zone for allocation based on GFP flags
///
/// # Arguments
/// - `gfp_flags`: GFP flags for the allocation
/// - `node`: Node to allocate from
///
/// # Returns
/// - The appropriate zone for this allocation
pub fn select_zone(gfp_flags: rux::mm::types::GfpFlags, node: &PglistData) -> Option<&Zone> {
    let zone_type = gfp_flags.zone_type();
    node.zone(zone_type)
}

/// Select mutable zone for allocation
pub fn select_zone_mut(gfp_flags: rux::mm::types::GfpFlags, node: &mut PglistData) -> Option<&mut Zone> {
    let zone_type = gfp_flags.zone_type();
    node.zone_mut(zone_type)
}
