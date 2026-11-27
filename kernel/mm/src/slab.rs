//! slab allocator cold leaves (stats, audit, kzalloc)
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


/// Minimum object size (8 bytes)
const MIN_OBJECT_SIZE: usize = 8;

/// Allocate and zero memory
///
/// # Arguments
/// - `size`: Requested memory size
///
/// # Returns
/// Zeroed memory pointer on success, null on failure
pub fn kzalloc(size: usize) -> *mut u8 {
    let ptr = kmalloc(size);
    if !ptr.is_null() {
        // ptr was returned by kmalloc, size matches the allocation
        // (INV-MM-4 owned arm).
        rux::mm::r#unsafe::slab_zero(ptr, size);
    }
    ptr
}
