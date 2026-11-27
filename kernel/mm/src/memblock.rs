//! memblock cold walkers and dump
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


/// Reserve memory region with NOMAP
pub fn memblock_reserve_nomap(base: usize, size: usize) -> Result<(), ()> {
    // Early boot before concurrent access (INV-MM-3 exclusive arm).
    rux::mm::r#unsafe::memblock_mut().reserve_nomap(base, size)
}

/// Get available region for frame allocator
pub fn memblock_get_available_region() -> Option<MemBlockRegion> {
    // Read-only access; MEMBLOCK is initialized before this is called
    // (INV-MM-3 shared arm).
    rux::mm::r#unsafe::memblock_ref().get_available_region()
}

/// Check if address is reserved
pub fn memblock_is_reserved(addr: usize) -> bool {
    // Read-only access (INV-MM-3 shared arm).
    rux::mm::r#unsafe::memblock_ref().is_reserved(addr)
}

/// Dump memblock state
pub fn memblock_dump() {
    // Read-only access for diagnostics (INV-MM-3 shared arm).
    rux::mm::r#unsafe::memblock_ref().dump()
}
