//! address-space constants and the early page-table map module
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


#[cfg(feature = "x86_64")]
pub mod map {
    /// Shared mapping
    pub const MAP_SHARED: u32 = 0x01;
    /// Private copy-on-write mapping
    pub const MAP_PRIVATE: u32 = 0x02;
    /// Mapping type mask
    pub const MAP_TYPE_MASK: u32 = 0x0f;
    /// Fixed address mapping
    pub const MAP_FIXED: u32 = 0x10;
    /// Anonymous mapping (not file-based)
    pub const MAP_ANONYMOUS: u32 = 0x20;
    /// Stack mapping (grows down)
    pub const MAP_STACK: u32 = 0x20000;
    /// Fixed but allows relocation
    pub const MAP_FIXED_NOREPLACE: u32 = 0x100000;
    /// Fill with huge pages
    pub const MAP_HUGETLB: u32 = 0x40000;
    /// Lock pages
    pub const MAP_LOCKED: u32 = 0x2000;
    /// No swap space reservation
    pub const MAP_NORESERVE: u32 = 0x4000;
    /// Fill (align)
    pub const MAP_POPULATE: u32 = 0x8000;
    /// No core dump
    pub const MAP_NODUMP: u32 = 0x10000;
    /// x86_64-only: place the mapping inside the first 2GB (placement
    /// hint honored by the bottom-up 32-bit area search; riscv64 has no
    /// such flag in the Linux UAPI and keeps rejecting bit 0x40).
    pub const MAP_32BIT: u32 = 0x40;
}

/// riscv64/aarch64: the constants are the arch module's own (the ABI);
/// the pinned x86_64 arch tree carries no such module, so the literal
/// mod above serves there — same platform shape the core file had.
#[cfg(any(feature = "riscv64", feature = "aarch64"))]
pub use crate::arch::mm::map;

/// Invalidate one user page mapping in the local TLB (no cross-CPU
/// shootdown — callers issue that separately via arch::ipi when needed).
///
/// Bridges the per-arch `flush_tlb_page` signatures: riscv64 takes
/// `(vaddr, asid)` (asid 0 = all address spaces), x86_64 takes the
/// address alone (PCID-less invlpg), aarch64 takes `(vaddr, 0)` — the
/// asid-0 convention maps to `tlbi vaae1is` (VA across ALL ASIDs).
#[inline]
pub fn flush_tlb_page_local(addr: u64) {
    #[cfg(feature = "riscv64")]
    rux::arch::mm::flush_tlb_page(addr as usize, 0);
    #[cfg(feature = "x86_64")]
    rux::arch::mm::flush_tlb_page(addr);
    #[cfg(feature = "aarch64")]
    rux::arch::mm::flush_tlb_page(addr as usize, 0);
}

pub const KERNEL_VIRT_BASE: usize = 0xffff_0000_0000_0000;

pub const USER_VIRT_BASE: usize = 0x0000_0000_1000_0000;

pub const USER_VIRT_TOP: usize = 0x0000_0000_7fff_ffff;
