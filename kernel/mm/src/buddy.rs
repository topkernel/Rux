//! buddy allocator bookkeeping, refusal rings and heap init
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


const MIN_ORDER: usize = 0;

/// The actual #[global_allocator]: small (<=4KB, <=8-aligned) allocations
/// pack into slab pages (16-byte header + 8-multiple object grids); larger
/// or stricter layouts go to the page-granular buddy. Previously the raw
/// buddy served everything and a 9-byte Box pinned a whole 4KB page —
/// small-object-heavy workloads (LTP inode02/ftest family) exhausted the
/// 128MB kernel heap in tens of seconds.
#[global_allocator]
pub static GLOBAL_COMBINED: CombinedAllocator = CombinedAllocator;

pub fn init_heap() {
    GLOBAL_ALLOCATOR.init();
}
