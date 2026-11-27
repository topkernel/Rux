//! page-frame conversion helpers and vmemmap arithmetic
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


// page_frame_to_page / page_frame_to_page_mut were page.rs's forwarders to
// page_desc's frame_to_page / frame_to_page_mut. The two files declared each
// name; the implementation keeps it, the forwarder carries the page_ prefix.
/// Get Page descriptor for a frame
pub fn page_frame_to_page(frame: PhysFrame) -> *const rux::mm::types::Page {
    frame_to_page(frame)
}

/// Get mutable Page descriptor for a frame
pub fn page_frame_to_page_mut(frame: PhysFrame) -> *mut rux::mm::types::Page {
    frame_to_page_mut(frame)
}

/// Physical address to Page pointer
#[inline]
pub fn phys_to_page(phys: PhysAddr) -> *const Page {
    pfn_to_page(phys.frame_number())
}

/// Physical address to mutable Page pointer
#[inline]
pub fn phys_to_page_mut(phys: PhysAddr) -> *mut Page {
    pfn_to_page_mut(phys.frame_number())
}

/// Physical frame to Page pointer
#[inline]
pub fn frame_to_page(frame: PhysFrame) -> *const Page {
    pfn_to_page(frame.number)
}

/// Physical frame to mutable Page pointer
#[inline]
pub fn frame_to_page_mut(frame: PhysFrame) -> *mut Page {
    pfn_to_page_mut(frame.number)
}

/// Get Page structure size (bytes)
#[inline]
pub fn page_size() -> usize {
    core::mem::size_of::<Page>()
}

/// Get the page descriptor for a kernel VIRTUAL address (linear mapping).
///
/// Review 4.x: the old implementation treated the argument as a PHYSICAL
/// address (`addr / PAGE_SIZE`) while every caller-visible name says
/// "virt" — for any kernel-linear VA the PFN came out ~PAGE_OFFSET/PAGE_SIZE
/// too large, yielding a wild descriptor. Now the address is properly
/// translated through virt_to_phys() (identity-mapped legacy region
/// included); addresses outside both fall through to virt_to_phys's
/// warned identity behavior.
pub fn virt_to_page(addr: usize) -> *mut Page {
    pfn_to_page_mut(virt_to_pfn(addr))
}

/// Get page frame number from a kernel virtual address.
pub fn virt_to_pfn(addr: usize) -> usize {
    let phys = rux::arch::mm::virt_to_phys(
        rux::arch::mm::VirtAddr::new(addr as u64),
    );
    (phys.bits() as usize) / PAGE_SIZE
}

/// Get physical address from page descriptor
pub fn page_to_phys(page: &Page) -> usize {
    rux::mm::hotpath::page_to_pfn(page) * PAGE_SIZE
}

/// Get the kernel-linear virtual address of a page described by `page`.
pub fn page_to_virt(page: &Page) -> usize {
    let phys = page_to_phys(page);
    rux::arch::mm::phys_to_virt(
        rux::arch::mm::PhysAddr::new(phys as u64),
    )
    .bits() as usize
}

/// Convert PFN to vmemmap virtual address
///
/// vmemmap_addr = VMEMMAP_START + (pfn - vmemmap_start_pfn) * sizeof(Page)
///
/// vmemmap = VMEMMAP_START - vmemmap_start_pfn
/// So pfn_to_page(pfn) = vmemmap + pfn = VMEMMAP_START + (pfn - vmemmap_start_pfn) * sizeof(Page)
///
/// Review 4.20: `pfn - start_pfn` used to UNDERFLOW (wrap) for PFNs below
/// the managed base, yielding a wild descriptor address — clamp instead.
#[inline]
pub fn pfn_to_vmemmap(pfn: usize) -> usize {
    // VMEMMAP_STATS is initialized by init_vmemmap() before any
    // pfn_to_vmemmap() call; start_pfn is a plain usize field (no
    // mutation concurrent with vmemmap reads) — INV-MM-9.
    let start_pfn = rux::mm::r#unsafe::vmemmap_stats_read().start_pfn;
    VMEMMAP_START + pfn.saturating_sub(start_pfn) * STRUCT_PAGE_SIZE
}

/// Convert vmemmap virtual address to PFN
///
/// pfn = (vmemmap_addr - VMEMMAP_START) / sizeof(Page) + vmemmap_start_pfn
///
/// Clamped on the low side, mirroring pfn_to_vmemmap (review 4.20).
#[inline]
pub fn vmemmap_to_pfn(vaddr: usize) -> usize {
    // Same as pfn_to_vmemmap — VMEMMAP_STATS is initialized before use
    // (INV-MM-9).
    let start_pfn = rux::mm::r#unsafe::vmemmap_stats_read().start_pfn;
    let vaddr = vaddr.clamp(VMEMMAP_START, usize::MAX - STRUCT_PAGE_SIZE + 1);
    start_pfn + vaddr.saturating_sub(VMEMMAP_START) / STRUCT_PAGE_SIZE
}
