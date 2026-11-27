//! per-cpu pageset counters and diagnostics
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
use rux::config::MAX_CPUS;


/// Per-CPU cached counts for /proc meminfo's pcp_pages row.
pub fn cached_pages_per_cpu() -> [usize; MAX_CPUS] {
    let mut out = [0usize; MAX_CPUS];
    for c in 0..MAX_CPUS {
        // Read-only single-usize peek, see cached_pages_total
        // (INV-MM-5 peek arm).
        out[c] = rux::mm::r#unsafe::pcp_row_count_peek(c);
    }
    out
}
