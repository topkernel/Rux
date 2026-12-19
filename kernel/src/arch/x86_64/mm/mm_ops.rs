//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! x86_64 user address-space operations (MmStruct extensions, COW).
//!
//! Ported 1:1 in shape from arch/riscv64/mm/mm_ops.rs: 4-level
//! PageTableWalker, create_user_address_space (kernel PML4 half shared:
//! PML4[256..511] links, plus a leaf-only clone of the PML4[0] identity
//! subtree so kernel trap-context device access works under a user CR3),
//! map_user_region, copy_page_table_cow (fork), handle_cow_fault,
//! check_pte_permissions. Only PTE encoding and walk depth differ.
//!
//! # Safety Invariants — COW Page Table Protocol (INV-COW-*)
//!
//! - **INV-COW-1**: When the COW bit is set in a PTE, the PTE `W` (RW) bit
//!   must be clear. The page is shared read-only.
//! - **INV-COW-2**: When the COW bit is set, the page's `_refcount >= 2`
//!   (shared by at least two mappings, e.g. parent + child after fork).
//! - **INV-COW-3**: On a COW fault, if `_refcount == 1` (all other sharers
//!   have released), restore the `W` bit directly without copying.
//! - **INV-COW-4**: On a COW fault, if `_refcount > 1`, allocate a new page,
//!   copy contents, decrement the old page's refcount, and map the new page
//!   with `W=1, COW=0`.
//! - **INV-COW-5**: After `fork`, every writable PTE in the child must be
//!   downgraded to read-only (`W=0`) with `COW=1` set, and the page's
//!   refcount incremented.


// The unsafe floor for this file lives in kernel/src/arch/unsafe.rs
// (named INV-contracted operations); this file is compiler-enforced safe.
#![forbid(unsafe_code)]

use core::sync::atomic::{fence, Ordering};

extern crate alloc;
use alloc::vec::Vec;

use super::memory_layout::*;
use super::mmu_init::*;
use super::pagetable::*;
use super::unsafe_edges::PtTable;
use crate::mm::page::{PAGE_SIZE as PAGE_SIZE_USIZE, VirtAddr as PageVirtAddr};
use crate::mm::pagemap::{MapError, Perm, PageTableType};
use crate::mm::vma::{vma_start_gap, Vma, VmaFlags, VmaOrigin, VmaType};
use crate::mm::{MmStruct, alloc_pages, GfpFlags};

// Re-export AddressSpace for backward compatibility
pub use crate::mm::AddressSpace;

// ==================== MmStruct Extension Methods ====================

impl MmStruct {
    /// Enable this address space (switch CR3 to this root)
    ///
    /// The load is PCID-tagged when armed (NOFLUSH keeps cached
    /// translations); without PCID it flushes non-global entries.
    pub fn enable(&self) {
        // A user mm must enter under its OWN PCID; asid 0 here means
        // kernel-root or PCID-off — both correct via build_satp.
        let asid = if self.space_type() == PageTableType::User {
            let a = self.asid();
            if a != 0 {
                a
            } else {
                self.alloc_asid().unwrap_or(0)
            }
        } else {
            0
        };
        crate::arch::mm::asid::switch_root(self.pgd, asid);
    }

    /// Disable address space (switch back to the kernel root)
    ///
    /// x86 has no bare mode: "disabled" means the static kernel PML4.
    pub fn disable() {
        crate::arch::mm::asid::switch_root(
            get_kernel_page_table_ppn(),
            crate::arch::mm::asid::ASID_KERNEL,
        );
    }

    /// Flush entire TLB (reload CR3)
    pub fn flush_tlb() {
        crate::arch::mm::asid::flush_tlb_all();
    }

    /// Flush TLB for specified page (invlpg)
    pub fn flush_tlb_addr_page(vaddr: PageVirtAddr) {
        crate::arch::cpu::invlpg(vaddr.as_usize() as u64);
    }

    // ==================== VMA Operations ====================

    /// Map VMA (requires write lock)
    ///
    /// For anonymous mappings, use lazy mapping (demand paging):
    /// Only create VMA, don't pre-map pages.
    pub fn map_vma(&self, vma: Vma, perm: Perm) -> Result<(), MapError> {
        let _ = perm; // demand paging: PTEs come from faults (perm kept in the VMA)
        let mut vma_mgr = self.vma_write();

        let start = vma.start();
        let end = vma.end();
        vma_mgr.add(vma).map_err(|_| MapError::Invalid)?;

        // Update virtual memory statistics
        let size = end.as_usize().saturating_sub(start.as_usize());
        let pages = (size / PAGE_SIZE_USIZE) as u64;
        self.add_total_vm(pages);
        self.update_highest_vm_end(end.as_usize());

        Ok(())
    }

    /// Map single page (for lazy mapping/page fault handling)
    pub fn map_single_page(&self, virt_addr: VirtAddr, perm: Perm) -> Result<(), MapError> {
        let phys_addr = alloc_user_phys_page().ok_or(MapError::OutOfMemory)? as usize;
        let flags = perm_to_flags(perm, self.space_type());

        // INV-XE-ZP: fresh exclusive frame from alloc_user_phys_page.
        {
            let ptr = phys_to_virt(PhysAddr::new(phys_addr as u64));
            super::mmu_init::zero_owned_pages(ptr.bits(), PAGE_SIZE_USIZE);
            core::sync::atomic::compiler_fence(Ordering::Release);
        }

        if !map_page(
            self.pgd,
            virt_addr,
            PhysAddr::new(phys_addr as u64),
            flags,
        ) {
            // Page-table allocation failure (fake-OOM family): free
            // the exclusively-owned data page and report OOM — the
            // caller propagates the error instead of the old kernel
            // panic.
            crate::mm::page_alloc::free_page(phys_addr);
            return Err(MapError::OutOfMemory);
        }

        {
            use crate::mm::page_desc::{page_desc, PageFlag};
            if let Some(page) = page_desc(phys_addr / (PAGE_SIZE as usize)) {
                page.set_flag(PageFlag::Anonymous);
                // SwapBacked + LRU membership: make the page reclaimable
                // via swap-out (vmscan scans LRU_INACTIVE_ANON only).
                page.set_flag(PageFlag::SwapBacked);
                page.set_index(virt_addr.bits() as usize / (PAGE_SIZE as usize));
                page.inc_mapcount();
                crate::mm::rmap::page_record_mapping(
                    page,
                    self as *const _ as usize,
                    virt_addr.bits() as usize,
                );
                crate::mm::lru::page_add_anon_lru(page);
            }
        }

        Ok(())
    }

    /// Unmap VMA (requires write lock)
    pub fn unmap_vma(&self, start: PageVirtAddr) -> Result<(), MapError> {
        let mut vma_mgr = self.vma_write();

        let _vma = vma_mgr.find(start).ok_or(MapError::NotMapped)?;
        let _ = vma_mgr.remove(start);
        Ok(())
    }

    /// Adjust heap pointer (brk system call)
    /// LEGACY/UNUSED: the live brk path is sys_brk (syscall/memory.rs,
    /// task.brk + VMA surgery + demand-fault pages); this eager-map
    /// variant has no callers (do_brk below is its only wrapper, also
    /// uncalled). Kept in sync with the mm.brk mirror for when an
    /// in-kernel caller reappears.
    pub fn set_brk(&self, new_brk: PageVirtAddr) -> Result<PageVirtAddr, MapError> {
        use user_addr::{HEAP_START, HEAP_MAX_SIZE, BRK_DEFAULT, MMAP_START};

        if new_brk.as_usize() == 0 {
            return Ok(self.brk());
        }

        if self.space_type() != PageTableType::User {
            return Err(MapError::Invalid);
        }

        let heap_end = BRK_DEFAULT + HEAP_MAX_SIZE;

        if new_brk.as_usize() < HEAP_START || new_brk.as_usize() > heap_end.min(MMAP_START) {
            return Ok(self.brk());
        }

        let old_brk = self.brk().as_usize();

        if new_brk.as_usize() < old_brk {
            self.set_brk_val(new_brk.as_usize());
            return Ok(new_brk);
        }

        if new_brk.as_usize() > old_brk {
            let old_brk_aligned = old_brk & !(PAGE_SIZE_USIZE - 1);
            let new_brk_aligned = new_brk.as_usize() & !(PAGE_SIZE_USIZE - 1);

            let mut addr = old_brk_aligned;
            while addr < new_brk_aligned {
                if PageTableWalker::walk(self.pgd, addr as u64).is_none() {
                    let phys_addr = alloc_pages(GfpFlags::GFP_KERNEL, 0);
                    if phys_addr == 0 {
                        return Err(MapError::OutOfMemory);
                    }
                    let flags = perm_to_flags(Perm::ReadWrite, self.space_type());
                    // Serialize the leaf-PTE write + rmap setup against a
                    // concurrent fork()/COW walk on this mm — brk was the
                    // one leaf-PTE writer left outside the PTE section
                    // (same protocol as the demand-fault paths in
                    // page_fault.rs). Per-mm section (INV-LOCK-7).
                    let _pte_guard = pte_lock_for(self).lock();
                    // Re-check under the lock: a racing thread of this mm
                    // (CLONE_VM) may have mapped this address between the
                    // walk above and here; mapping again would orphan the
                    // winner's page.
                    if PageTableWalker::walk(self.pgd, addr as u64).is_some() {
                        drop(_pte_guard);
                        crate::mm::page_alloc::free_page(phys_addr);
                    } else {
                        {
                            if !map_page(
                                self.pgd,
                                VirtAddr::new(addr as u64),
                                PhysAddr::new(phys_addr as u64),
                                flags,
                            ) {
                                // PT allocation failure (fake-OOM family):
                                // free the data page (anti-leak) and leave
                                // the address unmapped — the access faults
                                // later and the demand-fault path delivers
                                // the OOM kill (Linux pagefault-OOM
                                // semantics) instead of the old panic.
                                static HEAPMAP_N: core::sync::atomic::AtomicUsize =
                                    core::sync::atomic::AtomicUsize::new(0);
                                if HEAPMAP_N
                                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed)
                                    < 8
                                {
                                    crate::pr_err!(
                                        "brk eager map: PT alloc failed at {:#x} — page left for demand fault",
                                        addr
                                    );
                                }
                                drop(_pte_guard);
                                continue;
                            }
                        }
                        // Set up reverse mapping for heap page
                        {
                            use crate::mm::page_desc::{page_desc, PageFlag};
                            if let Some(page) = page_desc(phys_addr / (PAGE_SIZE as usize)) {
                                page.set_flag(PageFlag::Anonymous);
                                // SwapBacked + LRU membership: heap pages
                                // are swap-out candidates too (vmscan).
                                page.set_flag(PageFlag::SwapBacked);
                                page.set_index(addr / (PAGE_SIZE as usize));
                                page.inc_mapcount();
                                crate::mm::rmap::page_record_mapping(
                                    page,
                                    self as *const _ as usize,
                                    addr,
                                );
                                crate::mm::lru::page_add_anon_lru(page);
                            }
                        }
                        drop(_pte_guard);
                    }

                    let mut vma_mgr = self.vma_write();
                    let mut vma_flags = VmaFlags::new();
                    vma_flags.insert(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::GROWSUP);
                    let mut vma = Vma::new(
                        PageVirtAddr::new(addr),
                        PageVirtAddr::new(addr + PAGE_SIZE_USIZE),
                        vma_flags,
                    );
                    vma.set_origin(VmaOrigin::from_bits(VmaOrigin::BRK));
                    // Account the page like every other installed VMA.
                    let brk_page = vma.page_count() as u64;
                    let _ = vma_mgr.add(vma);
                    self.add_total_vm(brk_page);
                }
                addr += PAGE_SIZE_USIZE;
            }

            self.set_brk_val(new_brk.as_usize());
        }

        Ok(new_brk)
    }

    /// mmap system call implementation
    ///
    /// `file` is the mapped file (none for an anonymous or device
    /// mapping). Its attributes and its pin go on the record inside the
    /// write hold that inserts the record: the record is never visible
    /// without them.
    pub fn mmap(
        &self,
        addr: PageVirtAddr,
        size: usize,
        flags: VmaFlags,
        vma_type: VmaType,
        perm: Perm,
        map_flags: u32,
        file: &crate::mm::mm_struct::VmaFile,
    ) -> Result<PageVirtAddr, MapError> {
        use super::memory_layout::map;

        let aligned_size = (size + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);
        if aligned_size == 0 {
            return Err(MapError::Invalid);
        }

        // MAP_FIXED_NOREPLACE implies exact placement like MAP_FIXED (the
        // EEXIST overlap check happens in sys_mmap before we get here).
        let is_fixed = map_flags
            & (map::MAP_FIXED | map::MAP_FIXED_NOREPLACE)
            != 0;

        let end_addr = addr.as_usize() + aligned_size;
        // Linux places MAP_FIXED anywhere in the user range, unmapping
        // whatever is covered. The historical blanket refusal
        // (addr < MMAP_START && end > BRK_DEFAULT) rejected EVERY fixed
        // mapping between 512MB and MMAP_START — mid-low placements
        // Linux allows (0x50000000-class: JVM compressed oops, wine,
        // LTP shapes) all returned EINVAL (session-14/15 probe, MF1-3).
        // Refuse only the LIVE brk heap span
        // [align_down(start_brk), align(brk)): mapping over malloc's
        // own storage stays EINVAL (deliberate divergence — Linux would
        // unmap the heap; we never silently free brk-managed pages).
        // Everything above the live heap is safe: the fixed-path surgery
        // below splits/zaps/replaces whatever VMA+PTE state exists, brk
        // growth into foreign VMAs is refused by sys_brk's VmaManager
        // overlap check, and the mm.brk mirror is synced by sys_brk so
        // this span tracks the real break.
        let brk_cur = self.brk().as_usize();
        let heap_lo = self.start_brk() & !(PAGE_SIZE_USIZE - 1);
        let heap_hi = if brk_cur > self.start_brk() {
            (brk_cur + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1)
        } else {
            heap_lo
        };
        let has_brk_conflict = addr.as_usize() < heap_hi && end_addr > heap_lo;

        // ATOMIC find + insert: the non-fixed paths pick the address AND
        // install the VMA under ONE vma_write guard. The old shape
        // (find_free_area on a read lock, then map_vma's add on a write
        // lock) left a window where two threads of the same mm were both
        // handed the same free address; the second VmaManager::add at the
        // same start key silently REPLACED the first (BTreeMap insert),
        // both mappings then demand-faulted the same VAs, and the PTE
        // overwrite aliased the two mappings' frames — silent cross-task
        // heap corruption (gnome-shell malloc.c:4302 _int_malloc assert;
        // reproduced by test/gnome-x86/heapstress.c within a minute via
        // glibc's own arena/mremap churn once blocks cross the mmap
        // threshold).
        let mut vma_installed = false;
        let start = if is_fixed {
            let start = addr;
            if start.as_usize() % PAGE_SIZE_USIZE != 0 {
                return Err(MapError::Invalid);
            }
            if start.as_usize() < user_addr::USER_START {
                return Err(MapError::Invalid);
            }
            // Upper bound: a fixed mapping at or above USER_END would write
            // leaf PTEs into the kernel-shared upper tables (user page
            // tables copy the kernel PML4 entries) — reject outright.
            if start
                .as_usize()
                .checked_add(aligned_size)
                .map_or(true, |e| e > user_addr::USER_END)
            {
                return Err(MapError::Invalid);
            }
            if has_brk_conflict {
                return Err(MapError::Invalid);
            }
            start
        } else if map_flags & map::MAP_32BIT != 0 || addr.as_usize() == 0 {
            // ATOMIC pick + insert for the kernel-chosen placements too
            // (mm-audit, OH heap-corruption hunt): MAP_32BIT and the
            // no-hint anonymous path (musl pthread stacks, mallocng
            // groups — the hottest concurrent-mmap paths) previously ran
            // find_free_area under a READ lock and added the VMA later
            // under a separate WRITE lock. Two same-mm threads in that
            // window were both handed the same address; the loser's add
            // then failed and userspace saw a bogus EINVAL (Linux never
            // fails here short of ENOMEM), or worse, the interleaving
            // with MAP_FIXED's multi-phase surgery dropped a live VMA
            // piece. Pick AND insert under ONE guard, like the hint path
            // below and the riscv64 twin.
            let mp = crate::debug::mmprof::on();
            let mp_tl = if mp { crate::debug::mmprof::now() } else { 0 };
            let mut vma_mgr = self.vma_write();
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_LOCKWAIT, mp_tl);
            }
            let mp_tf = if mp { crate::debug::mmprof::now() } else { 0 };
            let chosen = if map_flags & map::MAP_32BIT != 0 {
                // Linux x86_64 arch_get_unmapped_area: MAP_32BIT forces
                // the mapping into the FIRST 2GB, bottom-up from 1GB
                // (observed Linux placement: a MAP_32BIT mmap on the
                // host lands just above 0x40000000). The caller's hint
                // is subordinate to the constraint. OH's musl ld.so
                // issues MAP_PRIVATE|MAP_32BIT for every library header
                // probe.
                self.find_free_area_32bit_locked(&vma_mgr, aligned_size)?
            } else {
                self.find_free_area_locked(&vma_mgr, aligned_size)?
            };
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_FINDFREE, mp_tf);
            }
            let mp_ta = if mp { crate::debug::mmprof::now() } else { 0 };
            let vend = PageVirtAddr::new(chosen.as_usize() + aligned_size);
            let mut vma = Vma::new(chosen, vend, flags);
            vma.set_type(vma_type);
            vma.set_origin(VmaOrigin::from_bits(VmaOrigin::MMAP));
            file.set_on(&mut vma);
            vma_mgr
                .add(vma)
                .map_err(|_| MapError::Invalid)?;
            self.pin_installed_file(&vma_mgr, chosen.as_usize(), file);
            drop(vma_mgr);
            self.add_total_vm((aligned_size / PAGE_SIZE_USIZE) as u64);
            self.update_highest_vm_end(chosen.as_usize() + aligned_size);
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_ADD, mp_ta);
            }
            vma_installed = true;
            chosen
        } else {
            // Non-fixed placement: reserve atomically (see the comment at
            // vma_installed above). Linux honors a free hint ANYWHERE in
            // the user range (arch_get_unmapped_area): the hint is
            // rounded DOWN and used when its gap is free, otherwise the
            // kernel-chosen search runs. The historical blanket discard
            // of hints below MMAP_START is gone (session-17 parity):
            // low hints (arena-class placement requests, LTP shapes)
            // now land where Linux would place them. Like Linux the
            // hint is IGNORED (never an error) when it is below
            // MIN_MAP_ADDR (mmap_min_addr analog), lands on the LIVE
            // brk heap span (Linux's heap is a VMA from exec time; ours
            // below MMAP_START can be mirror-only before the first
            // growth, so the same span check as the fixed path applies),
            // or ends past USER_END (the syscall layer pre-checked the
            // raw length; rounding the length UP can still push the
            // last page over). The round-down also closes a kernel panic
            // vector:
            // an unaligned hint used to reach Vma::new and trip its
            // page-alignment assert (Vma::new asserts; Linux masks the
            // hint instead).
            let mp = crate::debug::mmprof::on();
            let mp_tl = if mp { crate::debug::mmprof::now() } else { 0 };
            let mut vma_mgr = self.vma_write();
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_LOCKWAIT, mp_tl);
            }
            let mp_tf = if mp { crate::debug::mmprof::now() } else { 0 };
            let chosen = if addr.as_usize() != 0 {
                let hint = addr.as_usize() & !(PAGE_SIZE_USIZE - 1);
                let hint_end = hint.checked_add(aligned_size);
                let hint_heap_conflict =
                    hint < heap_hi && hint_end.map_or(true, |e| e > heap_lo);
                let hint_ok = hint >= user_addr::MIN_MAP_ADDR
                    && hint_end.map_or(false, |e| e <= user_addr::USER_END)
                    && !hint_heap_conflict;
                let mut use_hint = false;
                if hint_ok {
                    // The guard gap below a mapping that grows down counts
                    // as taken as well (vm_start_gap of the reference).
                    let hint_end = hint + aligned_size;
                    let has_vma_conflict = vma_mgr.iter().any(|v| {
                        hint < v.end().as_usize() && vma_start_gap(v) < hint_end
                    });
                    use_hint = !has_vma_conflict;
                }
                if use_hint {
                    PageVirtAddr::new(hint)
                } else {
                    self.find_free_area_locked(&vma_mgr, aligned_size)?
                }
            } else {
                self.find_free_area_locked(&vma_mgr, aligned_size)?
            };
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_FINDFREE, mp_tf);
            }
            let mp_ta = if mp { crate::debug::mmprof::now() } else { 0 };
            let vend = PageVirtAddr::new(chosen.as_usize() + aligned_size);
            let mut vma = Vma::new(chosen, vend, flags);
            vma.set_type(vma_type);
            vma.set_origin(VmaOrigin::from_bits(VmaOrigin::MMAP));
            file.set_on(&mut vma);
            vma_mgr
                .add(vma)
                .map_err(|_| MapError::Invalid)?;
            self.pin_installed_file(&vma_mgr, chosen.as_usize(), file);
            drop(vma_mgr);
            self.add_total_vm((aligned_size / PAGE_SIZE_USIZE) as u64);
            self.update_highest_vm_end(chosen.as_usize() + aligned_size);
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_ADD, mp_ta);
            }
            vma_installed = true;
            chosen
        };

        if is_fixed {
            // Linux semantics: MAP_FIXED replaces only the covered range.
            // Overlapping VMAs are SPLIT — their non-overlapping head/tail
            // must survive with type/flags/fd/offset preserved. Removing
            // whole overlapping VMAs destroyed the rest of the span when a
            // dynamic linker mapped a DSO's whole range and then overlaid
            // the individual segments with MAP_FIXED (glibc
            // _dl_map_object_from_fd): every page outside the final
            // segment lost its VMA and faulted with SIGSEGV (Ubuntu
            // dash/libc load).
            //
            // Split head/tail preservation and pin (vm_file) discipline
            // are munmap's own.
            //
            // ONE GUARD from the teardown to the install, as the
            // reference's mmap_region holds the writer lock across
            // do_munmap and the link. A page fault of another thread of
            // this process then finds the old mapping or the new one.
            // Tearing the range down under its own guards (the chunked
            // munmap) and installing after them left a hole in between,
            // and a fault there (the teardown's TLB flush is what sends
            // the thread into the fault handler) found no VMA and died
            // with SIGSEGV. The C library overlays a slice of its CFI
            // shadow this way on every DSO load while every other thread
            // of the process reads the shadow: test/movefix.c lost its
            // reader in the first round.
            let mp = crate::debug::mmprof::on();
            let mp_tf = if mp { crate::debug::mmprof::now() } else { 0 };
            let end = PageVirtAddr::new(start.as_usize() + aligned_size);
            {
                let mut vma_mgr = self.vma_write();
                self.unmap_pieces_locked(&mut vma_mgr, start.as_usize(), end.as_usize())?;
                let mut vma = Vma::new(start, end, flags);
                vma.set_type(vma_type);
                vma.set_origin(VmaOrigin::from_bits(VmaOrigin::MMAP));
                file.set_on(&mut vma);
                vma_mgr.add(vma).map_err(|_| MapError::Invalid)?;
                self.pin_installed_file(&vma_mgr, start.as_usize(), file);
            }
            self.flush_unmapped_ranges(&[(start.as_usize(), end.as_usize())]);
            self.add_total_vm((aligned_size / PAGE_SIZE_USIZE) as u64);
            self.update_highest_vm_end(end.as_usize());
            if mp {
                crate::debug::mmprof::add(crate::debug::mmprof::M_FIXEDMUN, mp_tf);
            }
            vma_installed = true;
        }

        if !vma_installed {
            // Unreachable today (every non-fixed path installs inline);
            // kept as a safety net for future placement paths.
            let end = PageVirtAddr::new(start.as_usize() + aligned_size);
            let mut vma = Vma::new(start, end, flags);
            vma.set_type(vma_type);
            vma.set_origin(VmaOrigin::from_bits(VmaOrigin::MMAP));
            file.set_on(&mut vma);
            self.map_vma(vma, perm)?;
            let vma_mgr = self.vma_read();
            self.pin_installed_file(&vma_mgr, start.as_usize(), file);
        }
        Ok(start)
    }

    /// Find free virtual address area
    /// MAP_32BIT placement (Linux x86_64): bottom-up gap search inside
    /// the first 2GB, low limit 1GB — static ELF segments (0x400000+),
    /// the brk region below BRK_DEFAULT, and vDSO-less early mappings all
    /// live below; the gap walk skips whatever exists. ENOMEM when the
    /// 2GB window has no room.
    pub fn find_free_area_32bit(&self, size: usize) -> Result<PageVirtAddr, MapError> {
        let vma_mgr = self.vma_read();
        self.find_free_area_32bit_locked(&vma_mgr, size)
    }

    /// Scan body of find_free_area_32bit under a lock the CALLER holds
    /// (read for the wrapper, write for mmap's atomic pick-and-insert —
    /// same TOCTOU contract as find_free_area_locked).
    pub(crate) fn find_free_area_32bit_locked(
        &self,
        vma_mgr: &crate::mm::vma::VmaManager,
        size: usize,
    ) -> Result<PageVirtAddr, MapError> {
        const MAP32_LOW: usize = 0x4000_0000; // 1GB
        const MAP32_HIGH: usize = 0x8000_0000; // 2GB

        let aligned_size = (size + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);
        if aligned_size == 0 || MAP32_HIGH - MAP32_LOW < aligned_size {
            return Err(MapError::Invalid);
        }

        let mut search_start = MAP32_LOW;
        for vma in vma_mgr.iter() {
            let vma_start = vma.start().as_usize();
            if vma_start > search_start
                && vma_start - search_start >= aligned_size
            {
                return Ok(PageVirtAddr::new(search_start));
            }
            let vma_end = vma.end().as_usize();
            if vma_end > search_start {
                search_start = (vma_end + PAGE_SIZE_USIZE - 1)
                    & !(PAGE_SIZE_USIZE - 1);
            }
            if search_start.saturating_add(aligned_size) > MAP32_HIGH {
                break;
            }
        }

        if search_start.saturating_add(aligned_size) <= MAP32_HIGH {
            return Ok(PageVirtAddr::new(search_start));
        }
        Err(MapError::OutOfMemory)
    }

    pub fn find_free_area(&self, size: usize) -> Result<PageVirtAddr, MapError> {
        let vma_mgr = self.vma_read();
        self.find_free_area_locked(&vma_mgr, size)
    }

    /// Scan body of find_free_area, run under a lock the CALLER holds
    /// (read for the standalone wrapper, write for mmap's atomic
    /// pick-and-insert — see the TOCTOU comment in mmap). Both guard
    /// types deref to VmaManager.
    pub(crate) fn find_free_area_locked(
        &self,
        vma_mgr: &crate::mm::vma::VmaManager,
        size: usize,
    ) -> Result<PageVirtAddr, MapError> {
        use user_addr::{MMAP_START, MMAP_END, USER_END};
        let aligned_size = (size + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);
        if aligned_size == 0 {
            return Err(MapError::Invalid);
        }

        let mut search_start = MMAP_START;
        let search_end = MMAP_END.min(USER_END.saturating_sub(aligned_size));

        // The guard gap below a mapping that grows down is not free
        // (vm_start_gap of the reference): a kernel-chosen placement never
        // lands within it.
        for vma in vma_mgr.iter() {
            let vma_start = vma_start_gap(vma);

            if vma_start > search_start {
                let gap_size = vma_start - search_start;
                if gap_size >= aligned_size {
                    return Ok(PageVirtAddr::new(search_start));
                }
            }

            if vma.end().as_usize() > search_start {
                search_start = (vma.end().as_usize() + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);
            }

            if search_start > search_end {
                break;
            }
        }

        if search_start <= search_end && (search_end - search_start) >= aligned_size {
            return Ok(PageVirtAddr::new(search_start));
        }

        Err(MapError::OutOfMemory)
    }

    /// munmap system call implementation — supports partial VMA removal:
    /// split VMAs at the unmapped boundaries, remove the overlapping parts.
    pub fn munmap(&self, addr: PageVirtAddr, size: usize) -> Result<(), MapError> {
        // s15 catch (see the riscv64 twin): the page-round add overflows
        // for user lengths within one page of usize::MAX — Linux returns
        // EINVAL for such ranges; reject as Invalid instead of panicking
        // (debug) or wrapping (release).
        let aligned_size = match size.checked_add(PAGE_SIZE_USIZE - 1) {
            Some(rounded) => rounded & !(PAGE_SIZE_USIZE - 1),
            None => return Err(MapError::Invalid),
        };

        if addr.as_usize() % PAGE_SIZE_USIZE != 0 {
            return Err(MapError::Invalid);
        }

        // R7-1: user-range bound — a kernel-range munmap would walk the
        // SHARED kernel PML4 entries, put_page/rmap kernel page descriptors
        // and zero shared kernel PTEs (NEW-C1 class; covers sys_munmap and
        // madvise(MADV_REMOVE), which both funnel through here).
        {
            use super::memory_layout::user_addr;
            let end_checked = match addr.as_usize().checked_add(aligned_size) {
                Some(e) => e,
                None => return Err(MapError::Invalid),
            };
            if addr.as_usize() < user_addr::USER_START || end_checked > user_addr::USER_END {
                return Err(MapError::Invalid);
            }
        }

        let addr_us = addr.as_usize();
        let end_addr = addr_us + aligned_size;

        // (fork-frag lane) drain previously defer-freed leaf tables whose
        // target-CPU flush epochs have advanced — the free side of the
        // emptied-table protocol. Entry of every munmap: the natural
        // churn point, before any new work.
        super::mmu_init::pt_pending_drain();

        // Per-piece cursor loop (89th session, the mallocng-corruption
        // root fix): each iteration removes one piece of ONE VMA
        // (next_piece_end: 256 pages where page-table state is, more
        // where there is none) and zaps that piece's PTEs INSIDE the
        // SAME vma_write() guard as its surgery, then drops the guard,
        // cond_resched()s, and advances an explicit CURSOR — the search
        // for the next piece starts at the cursor, never back at addr_us.
        //
        // Both prior shapes had a data-destroying same-mm race:
        // - Face A (per-chunk re-derive from addr_us): between chunk
        //   guards a racing same-mm mmap legally landed in the freed hole
        //   BEHIND the processing position, and the NEXT chunk's
        //   re-derived search treated the FRESH VMA as an unprocessed
        //   piece of THIS munmap and deleted it (the arena-churn /
        //   fontconfig crash class). The cursor closes it: processed
        //   holes are never revisited.
        // - Face B (detach-all-then-zap with a >4MB deferred zap): the
        //   guard dropped with (VMA gone AND PTEs live) — the state the
        //   mm-audit invariant forbids. A racing same-mm mmap landed in
        //   the pending-zap hole (find_free_area prefers the LOWEST gap,
        //   i.e. the freshly freed FFRT arena), demand-faulted its pages
        //   in and STAMPED live mallocng group headers into them; the
        //   deferred zap then cleared those FRESH PTEs and freed the
        //   frames — the owner's next touch refaulted a ZERO page and
        //   get_meta walked zeroed metadata (the hp88 #GP family: victim
        //   PTEs perfectly healthy, rc=1/mapcount=0 non-ring frames with
        //   zeroed data). "Self-healing refill" only heals pages whose
        //   content lives elsewhere (page cache); anonymous pages with
        //   user stores are DESTROYED. The window was microseconds wide
        //   until the perf ring mmap began holding the GLOBAL PTE epoch
        //   exclusive across its 257-page install: the zap chunk and the
        //   fresh fault install queued together behind the same epoch
        //   writer and then raced ~50/50 on the mm spin — the ~40%
        //   build-flaky corruption rate of the hp88 noarm boots.
        //
        // Per-piece surgery+zap keeps BOTH faces closed at every guard
        // drop (a racing mmap may only ever land in a FULLY-CONSISTENT
        // hole: VMA gone ⇒ PTEs gone) while the vma_write hold stays
        // bounded at one piece's zap — the convoy bound that motivated
        // the chunking (the 100s-class brk convoy). A piece is 256 pages
        // of page-table state; a longer one carries none, and its zap
        // steps over it by whole page-table slots (unmap_pages). unmap_pages
        // takes no VMA lock (PTE lock only, nested one-way, INV-LOCK-7
        // order vma → pte), so the hold is safe.
        //
        // Pin-table discipline (vm_file semantics): a split FILE VMA's
        // tail starts at a new address, so the pin keyed at the original
        // start no longer resolves for it — re-pin the tail at its own
        // start and drop the original key. Without this, demand faults on
        // the tail fell back to fd-number resolution and produced ZERO
        // pages once the mapping fd was closed (the reference's vm_file
        // follows the VMA, not the address).
        // Whole-range fast path — see the block after the mp declarations
        // (mp/mp_t0 must exist before the fast path can record timings).

        let mp = crate::debug::mmprof::on();
        let mp_t0 = if mp { crate::debug::mmprof::now() } else { 0 };

        // Whole-range fast path (gb-opt lane, 2026-11-15): glibc allocator
        // churn (large malloc/free pairs, thread-stack teardown, arena
        // trim) munmaps ranges whose leaf PTEs are ALL zero — the mapping
        // was never faulted or was already zapped. The chunked loop below
        // pays its fixed per-chunk cost (vma_write cycle + VMA
        // remove/re-add + pin re-key + cond_resched) once per 1 MB chunk:
        // 64 lock/tree/pin cycles for a 64 MB arena teardown measured
        // 23.2 µs vs the reference kernel's 0.38 µs (mm-probe D, same-rig
        // A/B). When the range carries NO page-table state, run the whole
        // munmap as ONE guard cycle.
        //
        // Correctness: the scan is a COST DECISION, not a correctness gate.
        // The zap (unmap_pages) still runs inside the same vma_write guard
        // as the surgery, so the Face-B invariant (VMA gone ⇒ PTEs gone at
        // every guard drop) holds exactly as in the chunked path: a
        // CLONE_VM fault that sneaks in between the lock-free scan and the
        // zap is cleared by the zap like any other page; the scan cannot
        // miss it in a way the chunked path would have caught — the
        // chunked path zaps the same range with the same primitive. A
        // racing fork's COW downgrade only clears W on existing P=1
        // leaves; it cannot turn an empty range non-empty.
        {
            let mut vma_mgr = self.vma_write();
            // Authoritative emptiness scan under the PTE section: with
            // pte_lock held, a same-mm fault cannot install (the install
            // maps under the pte lock), so an empty scan here means the
            // range stays empty through the surgery — the per-range zap
            // (unmap_pages) is skipped entirely. A fault that ALREADY
            // installed shows up in this scan (the chunked path below
            // then frees it page by page). A fault whose install is still
            // queued behind this pte section installs after the drop — a
            // PTE in a VMA-gone hole, the same post-drop shape the
            // chunked path's zap cannot prevent either (its install
            // re-check is mapped-ness, not VMA coverage); exit teardown
            // reaps it. Lock order vma → pte, INV-LOCK-7.
            let _pte_guard = crate::arch::mm::mm_ops::pte_lock_for(self).lock();
            if self.range_is_pte_empty(addr_us, aligned_size, true) {
                let mut cur = addr_us;
                while cur < end_addr {
                    let hit = vma_mgr
                        .last_at_or_before(PageVirtAddr::new(cur))
                        .filter(|v| v.end().as_usize() > cur)
                        .or_else(|| {
                            vma_mgr.find_vma_after(PageVirtAddr::new(cur))
                        })
                        .filter(|v| v.start().as_usize() < end_addr);
                    let vma = match hit {
                        Some(v) => v,
                        None => break,
                    };
                    let vs = vma.start().as_usize();
                    let ve = vma.end().as_usize();
                    let seg_start = vs.max(cur);
                    let seg_end = ve.min(end_addr);
                    // Clone the snapshot: remove_vma_piece mutates the tree.
                    let v = *vma;
                    self.remove_vma_piece(&mut *vma_mgr, &v, seg_start, seg_end);
                    // Advance past the WHOLE VMA: the tree search skips holes.
                    cur = ve;
                }
                drop(_pte_guard);
                drop(vma_mgr);
                crate::sched::cond_resched();

                crate::arch::ipi::flush_tlb_others_mm(
                    self.tlb_cpu_mask(),
                    addr_us as u64,
                    end_addr as u64,
                );
                crate::arch::mm::asid::flush_tlb_all();
                if mp {
                    crate::debug::mmprof::add(crate::debug::mmprof::MU_BODY, mp_t0);
                }
                // (fork-frag) post-flush drain: single-CPU mms' pending
                // entries (targets empty) free right here.
                super::mmu_init::pt_pending_drain();
                return Ok(());
            }
            drop(_pte_guard);
            drop(vma_mgr);
            // Range carries page-table state: fall through to the chunked
            // path, which frees the pages piece by piece.
        }

        let mp = crate::debug::mmprof::on();
        let mp_t0 = if mp { crate::debug::mmprof::now() } else { 0 };

        let mut cur = addr_us;
        while cur < end_addr {
            let mut vma_mgr = self.vma_write();

            // First VMA overlapping [cur, end_addr): the one CONTAINING
            // cur, else the first one starting inside the remaining
            // range. Re-derived every iteration — but always FORWARD from
            // the cursor, never from addr_us (Face A).
            let hit = vma_mgr
                .last_at_or_before(PageVirtAddr::new(cur))
                .filter(|v| v.end().as_usize() > cur)
                .or_else(|| {
                    vma_mgr.find_vma_after(PageVirtAddr::new(cur))
                })
                .filter(|v| v.start().as_usize() < end_addr);
            let vma = match hit {
                Some(v) => v,
                None => break,
            };

            let vs = vma.start().as_usize();
            let ve = vma.end().as_usize();

            let seg_start = vs.max(cur);
            let seg_end = ve.min(end_addr);
            let chunk_end = self.next_piece_end(seg_start, seg_end);

            if mp {
                crate::debug::mmprof::bump(
                    crate::debug::mmprof::S_MUNLOOPS,
                    1,
                );
            }

            // Pages of this piece leave the mapping: charge release, pin
            // re-key, removal, survivor re-add — the shared piece surgery
            // (remove_vma_piece) does all of it.
            let v_snapshot = *vma;
            self.remove_vma_piece(&mut *vma_mgr, &v_snapshot, seg_start, chunk_end);

            // Face-B closure: this piece's PTE zap runs INSIDE the same
            // guard as its surgery (unmap_pages nests vma → pte one-way),
            // so a guard drop never leaves live PTEs under a VMA-free
            // hole.
            self.unmap_pages(
                PageVirtAddr::new(seg_start),
                chunk_end - seg_start,
                true,
                true,
            )?;

            // Drop the guard BEFORE yielding: the write lock must never
            // be held across schedule().
            drop(vma_mgr);
            crate::sched::cond_resched();
            cur = chunk_end;
        }

        // ONE TLB flush for the whole munmap (perf-gap-hunt; RESTORED
        // 2026-11-06 — 5b4a4bc7 dropped this block and the deferred
        // flushes were never shot down: stale present+writable entries
        // to FREED frames survived, and after the allocator reused those
        // frames same-mm accesses silently read/wrote the new owner's
        // pages — deterministic init #GP on the OH image, mallocng
        // get_meta consistency check, t=1.2). The chunked unmap_pages
        // above deferred its flushes — a multi-MB munmap runs ONE IPI
        // broadcast + CR3 reload instead of one per chunk (~1 µs/chunk
        // on the bench shape). Cleared-range visibility for user mode is
        // restored before the syscall returns (the reference batches its
        // unmapped-range flushes the same way).
        crate::arch::ipi::flush_tlb_others_mm(self.tlb_cpu_mask(), addr_us as u64, end_addr as u64);
        crate::arch::mm::asid::flush_tlb_all();

        // (fork-frag) post-flush drain — see the fast-path twin.
        super::mmu_init::pt_pending_drain();

        if mp {
            crate::debug::mmprof::add(crate::debug::mmprof::MU_BODY, mp_t0);
        }
        Ok(())
    }

    /// The end of the next piece of the piecewise teardown of
    /// [seg_start, seg_end) (munmap, the teardown of MAP_FIXED and of
    /// mremap's move): 256 pages while page-table state is where the
    /// piece starts, and from the first stretch that carries none of it
    /// up to where the state resumes or the segment ends.
    ///
    /// A piece's fixed cost (the writer-lock cycle, the VMA tree's
    /// remove and re-add, the pin re-key, the reschedule point) was
    /// paid per 256 pages of the range as soon as ANY page of the range
    /// had page-table state: the C library's allocator maps a block of
    /// the size it is asked for and unmaps it on free, so LTP
    /// mallocstress, which frees blocks of up to terabytes whose first
    /// word alone was written, paid it per megabyte of each. The
    /// munmap of 1.2 TB took 324 ms and of 62 TB 16 s (the reference
    /// reads its page tables: the cost is the state's, not the range's).
    ///
    /// The scan is a COST DECISION, as the whole-range fast path's is:
    /// the piece's zap (unmap_pages) runs inside the same vma_write
    /// guard as its surgery, so a page a same-mm thread faults into the
    /// stretch after the scan is cleared by that zap like any other.
    /// The scan reads each leaf entry of the range at most once over
    /// the whole teardown: it stops at the first state, which is where
    /// the next piece ends.
    pub(crate) fn next_piece_end(&self, seg_start: usize, seg_end: usize) -> usize {
        const MUNMAP_CHUNK_BYTES: usize = 256 * PAGE_SIZE_USIZE;
        let chunk_end = seg_start + MUNMAP_CHUNK_BYTES.min(seg_end - seg_start);
        if chunk_end >= seg_end {
            return seg_end;
        }
        match self.pte_state_at(chunk_end, seg_end - chunk_end, false) {
            Some(state_at) => state_at.max(chunk_end),
            None => seg_end,
        }
    }

    /// Remove every mapping that covers [start, end): munmap's piece
    /// loop with the writer lock the CALLER holds kept to the end (no
    /// guard drop and no reschedule between the pieces). A thread of
    /// this process faulting in the range waits on that lock and then
    /// sees what the caller installs next. With the pieces torn down
    /// under separate guards a fault in between found no VMA.
    ///
    /// The hold is the reference's too: its writer lock spans the zap of
    /// the whole range. A range no VMA covers returns at once; the
    /// pieces keep the page-table lock sections short.
    pub(crate) fn unmap_pieces_locked(
        &self,
        vma_mgr: &mut crate::mm::vma::VmaManager,
        start: usize,
        end: usize,
    ) -> Result<(), MapError> {
        let mut cur = start;
        while cur < end {
            let hit = vma_mgr
                .last_at_or_before(PageVirtAddr::new(cur))
                .filter(|v| v.end().as_usize() > cur)
                .or_else(|| vma_mgr.find_vma_after(PageVirtAddr::new(cur)))
                .filter(|v| v.start().as_usize() < end);
            let vma = match hit {
                Some(v) => v,
                None => break,
            };
            let vs = vma.start().as_usize();
            let ve = vma.end().as_usize();
            let seg_start = vs.max(cur);
            let seg_end = ve.min(end);
            let chunk_end = self.next_piece_end(seg_start, seg_end);
            let v_snapshot = *vma;
            self.remove_vma_piece(&mut *vma_mgr, &v_snapshot, seg_start, chunk_end);
            self.unmap_pages(
                PageVirtAddr::new(seg_start),
                chunk_end - seg_start,
                true,
                true,
            )?;
            cur = chunk_end;
        }
        Ok(())
    }

    /// The flush munmap ends with, for ranges whose pages left under a
    /// guard the caller held: their zaps deferred the flush to here.
    pub(crate) fn flush_unmapped_ranges(&self, ranges: &[(usize, usize)]) {
        for (start, end) in ranges {
            crate::arch::ipi::flush_tlb_others_mm(
                self.tlb_cpu_mask(),
                *start as u64,
                *end as u64,
            );
        }
        crate::arch::mm::asid::flush_tlb_all();
        // (fork-frag) post-flush drain: single-CPU mms' pending entries
        // (targets empty) free right here.
        super::mmu_init::pt_pending_drain();
    }

    /// mremap with MREMAP_FIXED and the size unchanged: the mapping at
    /// [old_addr, old_addr + size) reappears at new_addr with its file
    /// identity.
    ///
    /// The reference (mremap_to, move_vma) does the whole move under the
    /// writer lock: the destination range is unmapped, the VMA is copied
    /// there, the page table entries move and the old range is unmapped
    /// before the lock drops. A thread of the process reading either
    /// range sees the old state or the new one. `prepare` and `map`
    /// stand in for the move of the page table entries: `prepare` takes,
    /// before the teardown, a frame with a copy for every page of the
    /// source (a frame the teardown releases must not be handed out
    /// again in this move: a translation to it may still be cached on
    /// another CPU until the flush); `map` installs them between the
    /// install and the teardown of the old range. Before, the
    /// destination was installed by one syscall step and copied by
    /// another: between the two it served zero pages, and the readers of
    /// the CFI shadow (the library overlays a slice on every DSO load)
    /// read an "invalid" entry where a valid one stood.
    pub fn mremap_move<P>(
        &self,
        old_addr: usize,
        new_addr: usize,
        size: usize,
        flags: VmaFlags,
        vma_type: VmaType,
        offset: usize,
        file_fd: i32,
        file_size: u64,
        pinned: Option<&alloc::sync::Arc<crate::fs::file::File>>,
        prepare: impl FnOnce(&Self) -> Result<P, MapError>,
        map: impl FnOnce(&Self, P),
    ) -> Result<(), MapError> {
        let old_end = old_addr + size;
        let new_end = new_addr + size;
        let moved = {
            let mut vma_mgr = self.vma_write();
            // Before the destination's old frames are released: a frame
            // released under a stale translation elsewhere must not be
            // handed out again before the flush.
            let prepared = prepare(self)?;
            self.unmap_pieces_locked(&mut vma_mgr, new_addr, new_end)?;
            let mut vma = Vma::new(
                PageVirtAddr::new(new_addr),
                PageVirtAddr::new(new_end),
                flags,
            );
            vma.set_type(vma_type);
            vma.set_origin(VmaOrigin::from_bits(VmaOrigin::MMAP));
            // The file identity follows the mapping (the reference's
            // vm_file and vm_pgoff); the fd number stays as recorded.
            let file = crate::mm::mm_struct::VmaFile {
                fd: file_fd,
                size: file_size,
                offset,
                file: pinned.cloned(),
            };
            file.set_on(&mut vma);
            vma_mgr.add(vma).map_err(|_| MapError::Invalid)?;
            self.pin_installed_file(&vma_mgr, new_addr, &file);
            self.add_total_vm((size / PAGE_SIZE_USIZE) as u64);
            map(self, prepared);
            self.unmap_pieces_locked(&mut vma_mgr, old_addr, old_end)
        };
        self.flush_unmapped_ranges(&[(old_addr, old_end), (new_addr, new_end)]);
        self.update_highest_vm_end(new_end);
        moved
    }

    /// Zap the mapped pages in [start, start+size) WITHOUT touching the
    /// VMAs — madvise(MADV_DONTNEED) semantics. Reuses unmap_pages so the
    /// walk/rmap/refcount/clear_pte/TLB teardown happens under this mm's
    /// PTE section.
    pub fn zap_page_range(&self, start: PageVirtAddr, size: usize) -> Result<(), MapError> {
        let aligned_size = (size + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);
        if start.as_usize() % PAGE_SIZE_USIZE != 0 {
            return Err(MapError::Invalid);
        }
        if start.as_usize().checked_add(aligned_size).is_none() {
            return Err(MapError::Invalid);
        }
        self.unmap_pages(start, aligned_size, false, false)
    }

    /// Remove one VMA — or one [seg_start, piece_end) piece of it — from
    /// the tree: virtual-size charge release, pin un-key, removal, and
    /// survivor re-add (head before seg_start, tail after piece_end, each
    /// re-keyed in the pin table). Shared by the chunked munmap loop and
    /// the whole-range fast path. Caller holds vma_write.
    pub(crate) fn remove_vma_piece(
        &self,
        vma_mgr: &mut crate::mm::vma::VmaManager,
        v: &Vma,
        seg_start: usize,
        piece_end: usize,
    ) {
        let vs = v.start().as_usize();
        let ve = v.end().as_usize();
        let vkey = v.start();

        self.release_unmapped_pages(vs, ve, seg_start, piece_end);
        let pinned = self.get_vma_file(vs);
        // Derived records keep every attribute of `v`, `vm_ops` and its
        // private word included (Vma::slice) — the surviving pieces still
        // map what `v` mapped. One step for the vm_ops hooks: the pieces
        // open before the whole record closes (VmaManager::replace), so
        // the mapped object's reference count never dips to zero here.
        let mut pieces = [*v, *v];
        let mut n = 0;
        if vs < seg_start {
            pieces[n] = v.slice(v.start(), crate::mm::page::VirtAddr::new(seg_start));
            n += 1;
        }
        if piece_end < ve {
            pieces[n] = v.slice(crate::mm::page::VirtAddr::new(piece_end), v.end());
            n += 1;
        }
        let _ = vma_mgr.replace(vkey, &pieces[..n]);
        self.unpin_vma_file(vs);
        for p in &pieces[..n] {
            if let Some(f) = pinned.clone() {
                self.pin_vma_file(p.start().as_usize(), f);
            }
        }
    }

    /// True when the scan below finds no page-table state in
    /// [start, start+size) (never faulted, or already zapped).
    pub(crate) fn range_is_pte_empty(&self, start: usize, size: usize, unlink_emptied: bool) -> bool {
        self.pte_state_at(start, size, unlink_emptied).is_none()
    }

    /// Where the page-table state of [start, start+size) begins: `None`
    /// when every leaf PTE of it is raw-zero AND no upper-level leaf
    /// covers any block — the range carries no page-table state at all
    /// (never faulted, or already zapped) — else `Some(address)`, the
    /// first block (the leaf itself when it is a non-zero PTE) that
    /// carries some.
    ///
    /// Read-only, lock-free (the caller's munmap fast path re-zaps under
    /// the surgery guard, so a racing CLONE_VM fault that installs a PTE
    /// after this scan is cleared by the zap — see the fast-path comment
    /// in munmap). Same stale-intermediate guards as unmap_pages, minus
    /// the mutation. The upper chain (PML4 entry, PUD entry) is resolved
    /// once per 1 GB PUD region — sequential ranges pay ~1 leaf read per
    /// 2 MB instead of three upper reads per block (gb-opt lane: the
    /// per-block walk made the scan ~5 µs of a 10.8 µs 64 MB munmap).
    /// An absent first-level entry covers its whole 512 GB slot: the
    /// scan steps over the slot, as the reference's unmap_page_range
    /// does (pgd_addr_end), so a range that was never touched costs one
    /// read per 512 GB.
    ///
    /// (fork-frag lane) `unlink_emptied`: with it set (the munmap fast
    /// path — the arena-teardown shape), a linked leaf table whose FULL
    /// 512 entries are raw-zero is unlinked and defer-freed on the way
    /// past. This is where "already zapped" fragmentation lives: the
    /// range is PTE-empty but the tables stay linked otherwise, and
    /// every later fork pays one child-table alloc per empty table. The
    /// caller holds this mm's PTE section for the whole scan (see the
    /// fast-path comment), so the unlink cannot race a same-mm fault;
    /// cross-walker safety is pt_free_emptied_table's protocol.
    pub(crate) fn pte_state_at(&self, start: usize, size: usize, unlink_emptied: bool) -> Option<usize> {
        let mut addr = start;
        let end = addr.saturating_add(size);

        // Root guard (same shape as unmap_pages / PageTableWalker::walk).
        {
            let root_pa = self.pgd << PAGE_SHIFT;
            if crate::mm::page_desc::descs_published()
                && root_pa != 0
                && !crate::mm::phys_valid(root_pa as usize)
            {
                // Garbage root: treat as empty (unmap_pages bails Ok too).
                return None;
            }
        }
        let Some(root_table) = PtTable::from_phys(self.pgd << PAGE_SHIFT) else {
            return None;
        };

        // Upper-chain state, re-resolved on 1 GB crossings.
        let mut table2: Option<PtTable> = None;
        let mut pud_end: usize = 0;
        let mut pud_empty: bool = true; // current PUD region has no PMD table

        while addr < end {
            if addr >= pud_end {
                // (Re)resolve PML4 → PUD for this 1 GB region.
                let pud_base = addr & !(PUD_SIZE as usize - 1);
                pud_end = pud_base + PUD_SIZE as usize;
                let a = VirtAddr::new(addr as u64);
                let pte4 = root_table.get(a.pgd_index() as usize);
                if !pte4.is_valid() {
                    // Nothing hangs below an absent first-level entry:
                    // the rest of its 512 GB slot is one step.
                    pud_empty = true;
                    addr = end.min((addr & !(PGDIR_SIZE as usize - 1)) + PGDIR_SIZE as usize);
                    continue;
                }
                if pte4.is_leaf() {
                    return Some(addr); // 1GB leaf covers the region
                }
                {
                    let pa = pte4.phys_addr();
                    if crate::mm::page_desc::descs_published()
                        && pa != 0
                        && !crate::mm::phys_valid(pa as usize)
                    {
                        pud_empty = true;
                        addr = pud_end.min(end);
                        continue;
                    }
                }
                let Some(table3) = PtTable::from_phys(pte4.phys_addr()) else {
                    pud_empty = true;
                    addr = pud_end.min(end);
                    continue;
                };
                let pte3 = table3.get(a.pud_index() as usize);
                if !pte3.is_valid() {
                    pud_empty = true;
                    addr = pud_end.min(end);
                    continue;
                }
                if pte3.is_leaf() {
                    return Some(addr); // 2MB-or-1GB leaf covers the region
                }
                {
                    let pa = pte3.phys_addr();
                    if crate::mm::page_desc::descs_published()
                        && pa != 0
                        && !crate::mm::phys_valid(pa as usize)
                    {
                        pud_empty = true;
                        addr = pud_end.min(end);
                        continue;
                    }
                }
                table2 = PtTable::from_phys(pte3.phys_addr());
                pud_empty = false;
            }

            let pmd_end = (addr & !(PMD_SIZE as usize - 1)) + PMD_SIZE as usize;
            let block_end = end.min(pmd_end);
            if pud_empty {
                addr = block_end;
                continue;
            }
            let a = VirtAddr::new(addr as u64);
            let Some(t2) = table2 else {
                addr = block_end;
                continue;
            };
            let pte2 = t2.get(a.pmd_index() as usize);
            if !pte2.is_valid() {
                addr = block_end;
                continue;
            }
            if pte2.is_leaf() {
                return Some(addr); // 2MB leaf covers the block
            }
            {
                let pa = pte2.phys_addr();
                if crate::mm::page_desc::descs_published()
                    && pa != 0
                    && !crate::mm::phys_valid(pa as usize)
                {
                    addr = block_end;
                    continue;
                }
            }
            let Some(table1) = PtTable::from_phys(pte2.phys_addr()) else {
                addr = block_end;
                continue;
            };
            // Leaf-table scan: ANY non-zero raw means state (resident
            // frame, swap entry, PROT_NONE marker, kernel window leaf) —
            // the conservative answer sends the munmap to the chunked
            // path, which frees/zaps each of those by its own discipline.
            let mut va = addr;
            while va < block_end {
                let idx = (((va as u64) >> PAGE_SHIFT) & 0x1ff) as usize;
                if table1.get_raw(idx) != 0 {
                    return Some(va);
                }
                va += PAGE_SIZE_USIZE;
            }
            // In-range entries are zero. For the unlink decision the
            // WHOLE table must be zero (out-of-range PTEs of an
            // edge-straddling table may hold live mappings). When this
            // block covered the table ENTIRELY (the arena-teardown
            // shape) the scan above already proved it — no second pass.
            if unlink_emptied {
                let block_covers_table =
                    (addr & !(PMD_SIZE as usize - 1)) == addr && block_end == pmd_end;
                let all_zero = block_covers_table || table1.all_zero();
                if all_zero {
                    super::mmu_init::pt_free_emptied_table(
                        t2,
                        a.pmd_index() as usize,
                        pte2.phys_addr(),
                        self.tlb_cpu_mask(),
                    );
                }
            }
            addr = block_end;
        }
        None
    }


    /// Clear ONE leaf PTE with clear_pte's exact rule: restore the kernel
    /// device-window translation when the VA sits inside a kernel identity
    /// device window (E8-MM), else write 0. Caller holds the PTE section.
    #[inline]
    pub(crate) fn unmap_clear_leaf(table1: PtTable, idx: usize, va: usize) {
        let new_bits = super::mmu_init::kernel_device_window_pte(va as u64).unwrap_or(0);
        table1.set(idx, PageTableEntry::from_bits(new_bits));
    }

    /// The old per-page walk body, kept for the exotic shapes the fast
    /// path declines (an upper-level leaf in the user range). Semantics
    /// are the pre-fast-path behavior, unchanged.
    pub(crate) fn unmap_pages_slow(&self, start: usize, end: usize) {
        let mut addr = start;
        while addr < end {
            let ppn = PageTableWalker::walk(self.pgd, addr as u64);

            if ppn.is_none() {
                if let Some(raw) = super::page_fault::read_pte_raw(
                    self.pgd,
                    VirtAddr::new(addr as u64),
                ) {
                    if crate::mm::swap::is_swap_entry(raw) {
                        crate::mm::swap::swap_free_slot(
                            crate::mm::swap::swap_entry_type(raw),
                            crate::mm::swap::swap_entry_offset(raw),
                        );
                        self.clear_pte(addr as u64);
                    }
                }
                addr += PAGE_SIZE_USIZE;
                continue;
            }

            if let Some((ppn_val, pte_bits)) = ppn {
                if pte_bits & PageTableEntry::U == 0 {
                    addr += PAGE_SIZE_USIZE;
                    continue;
                }
                if crate::mm::page_alloc::is_foreign_user_frame(
                    (ppn_val as usize) << PAGE_SHIFT,
                ) {
                    self.clear_pte(addr as u64);
                    addr += PAGE_SIZE_USIZE;
                    continue;
                }
                use crate::mm::page_desc::page_desc;
                // RO alias: mapcount-only teardown (see unmap_pages fast
                // path / cow_flags::PCACHE_RO).
                let leaf_is_ro = pte_bits & cow_flags::PCACHE_RO != 0;
                if let Some(page) = page_desc(ppn_val as usize) {
                    if pte_bits & cow_flags::PCACHE == 0 {
                        page.rmap_alt_remove(
                            self as *const _ as usize,
                            addr / PAGE_SIZE_USIZE,
                        );
                    }
                    if page.is_mapped() {
                        crate::mm::rmap::page_remove_rmap(page);
                    }
                    if !leaf_is_ro {
                        let new_ref =
                            page.put_page_site(crate::debug::driftwatch::S_UNMAP_X86);
                        if new_ref == 0 {
                            // Cache-backed leaf: leak, never hand the live
                            // cache frame to the zone (pcachewedge lane).
                            if pte_bits & cow_flags::PCACHE != 0 {
                                crate::mm::page_alloc::pcache_leaf_phantom_zero_put(
                                    (ppn_val as usize) << PAGE_SHIFT,
                                    "unmap-slow",
                                );
                            } else {
                                crate::mm::page_alloc::free_pages(
                                    (ppn_val as usize) << PAGE_SHIFT, 0,
                                );
                            }
                        }
                        if pte_bits & cow_flags::PCACHE != 0 {
                            release_cache_mapping_pin(ppn_val as usize);
                        }
                    }
                }
                self.clear_pte(addr as u64);
                self.sub_rss(1);
            }

            addr += PAGE_SIZE_USIZE;
        }
    }

    /// Teardown of ONE present user leaf at `va`, for callers that already
    /// hold PTE_MODIFY_LOCK (mremap's page-move copy). Mirrors the per-page
    /// body of unmap_pages: kernel-only leaves (no U bit) and device
    /// frames are left untouched; a normal user leaf gets rmap removal,
    /// refcount drop (last ref frees) and its PTE cleared. Returns true if
    /// a leaf was torn down.
    ///
    /// Used by copy_old_to_new_pages when the mremap destination holds a
    /// page mapped by a racing same-mm fault between the destination VMA's
    /// MAP_FIXED install and the PTE copy — Linux's mremap moves PTEs
    /// atomically under mmap_lock and the move REPLACES whatever sits in
    /// the destination; skipping the page (the old MREMAP-DST-LIVE guard)
    /// permanently lost the source data.
    pub fn unmap_one_user_leaf_locked(&self, va: usize) -> bool {
        let Some((ppn_val, pte_bits)) = PageTableWalker::walk(self.pgd, va as u64) else {
            return false;
        };
        if pte_bits & PageTableEntry::U == 0 {
            return false; // kernel translation overlapped in the walk
        }
        // Device frames (virtio-gpu framebuffer) are not RAM pages, and
        // neither is any other boot-reserved (kernel-heap) frame — the
        // drm GEM dumb-buffer backing. Clear the PTE only.
        {
            let phys = (ppn_val as u64) << 12;
            let fb = crate::drivers::gpu::get_framebuffer_info()
                .map_or(false, |i| phys >= i.addr && phys < i.addr + i.size as u64);
            if fb || crate::mm::page_alloc::is_foreign_user_frame(phys as usize) {
                self.clear_pte(va as u64);
                return true;
            }
        }
        use crate::mm::page_desc::page_desc;
        // RO alias: mapcount-only teardown (cow_flags::PCACHE_RO).
        let leaf_is_ro = pte_bits & cow_flags::PCACHE_RO != 0;
        if let Some(page) = page_desc(ppn_val as usize) {
            if pte_bits & cow_flags::PCACHE == 0 {
                page.rmap_alt_remove(
                    self as *const _ as usize,
                    va / PAGE_SIZE_USIZE,
                );
            }
            if page.is_mapped() {
                crate::mm::rmap::page_remove_rmap(page);
            }
            if !leaf_is_ro {
                let new_ref =
                    page.put_page_site(crate::debug::driftwatch::S_UNMAP_X86);
                if new_ref == 0 {
                    // Cache-backed leaf: leak, never hand the live cache
                    // frame to the zone (pcachewedge lane).
                    if pte_bits & cow_flags::PCACHE != 0 {
                        crate::mm::page_alloc::pcache_leaf_phantom_zero_put(
                            (ppn_val as usize) << PAGE_SHIFT,
                            "mremap-dst",
                        );
                    } else {
                        crate::mm::page_alloc::free_pages(
                            (ppn_val as usize) << PAGE_SHIFT, 0,
                        );
                    }
                }
                // PCACHE mapping: drop the pin after the descriptor put (same
                // ordering as unmap_pages).
                if pte_bits & cow_flags::PCACHE != 0 {
                    release_cache_mapping_pin(ppn_val as usize);
                }
            }
        }
        self.clear_pte(va as u64);
        self.sub_rss(1);
        true
    }

    /// Clear page table entry at specified virtual address (4-level walk)
    pub(crate) fn clear_pte(&self, virt: u64) {
        let a = VirtAddr::new(virt);
        let vpn4 = a.pgd_index() as usize;
        let vpn3 = a.pud_index() as usize;
        let vpn2 = a.pmd_index() as usize;
        let vpn1 = a.pte_index() as usize;

        let Some(root_table) = PtTable::from_phys(self.pgd << PAGE_SHIFT) else {
            return;
        };
        let pte4 = root_table.get(vpn4);
        if !pte4.is_valid() {
            return;
        }

        let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
            return;
        };
        let pte3 = table3.get(vpn3);
        // A 1GB leaf means no user page was ever mapped at this VA (user
        // maps over a leaf demote it first) — nothing to clear, and
        // treating the leaf's frame as a table would write into device
        // memory.
        if !pte3.is_valid() || pte3.is_leaf() {
            return;
        }

        let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
            return;
        };
        let pte2 = table2.get(vpn2);
        // Same rule for a still-megapaged 2MB leaf.
        if !pte2.is_valid() || pte2.is_leaf() {
            return;
        }

        let Some(table1) = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT) else {
            return;
        };

        // E8-MM: if this VA sits inside a kernel identity device window
        // (ECAM/IOAPIC/LAPIC), the PTE being cleared may cover a device
        // page the user mapped over (leaf demotion made that possible —
        // Linux MAP_FIXED replace semantics). RESTORE the device
        // translation instead of writing 0: the kernel accesses these
        // registers from trap context on the CURRENT CR3 (LAPIC EOI in
        // IRQ entry), and a hole here is a ring-0 page fault — KERNPANIC.
        // Ordinary user VAs (the None case) clear to 0 as before.
        let new_bits = super::mmu_init::kernel_device_window_pte(virt).unwrap_or(0);
        table1.set(vpn1, PageTableEntry::from_bits(new_bits));
    }

    /// Rewrite the leaf-PTE permission flags for [start, start+size) in the
    /// USER portion of this address space, preserving each PTE's PPN.
    ///
    /// Used by the init/ELF loaders to tighten a one-shot RWX pre-map down
    /// to per-segment (W^X) permissions. `flags` holds the PTE flag bits
    /// (P/U/RW/NX/...); pages not currently mapped are left alone. Callers
    /// must ensure `end <= USER_END` (kernel range PTEs are shared and must
    /// never be rewritten from here).
    pub fn set_range_permissions(&self, start: u64, size: usize, flags: u64) {
        use super::memory_layout::user_addr;
        let aligned_start = start & !(PAGE_SIZE_USIZE as u64 - 1);
        let end = match aligned_start.checked_add(size as u64) {
            Some(e) => (e + PAGE_SIZE_USIZE as u64 - 1) & !(PAGE_SIZE_USIZE as u64 - 1),
            None => return,
        };
        if aligned_start < user_addr::USER_START as u64 || end > user_addr::USER_END as u64 {
            return; // refuse kernel-range rewrites
        }

        let _pte_guard = pte_lock_for(self).lock();
        let mut va = aligned_start;
        while va < end {
            let a = VirtAddr::new(va);
            let vpn4 = a.pgd_index() as usize;
            let vpn3 = a.pud_index() as usize;
            let vpn2 = a.pmd_index() as usize;
            let vpn1 = a.pte_index() as usize;

            let Some(root_table) = PtTable::from_phys(self.pgd << PAGE_SHIFT) else {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            };
            let pte4 = root_table.get(vpn4);
            if !pte4.is_valid() {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            }
            let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            };
            let pte3 = table3.get(vpn3);
            if !pte3.is_valid() || pte3.is_leaf() {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            }
            let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            };
            let pte2 = table2.get(vpn2);
            if !pte2.is_valid() || pte2.is_leaf() {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            }
            let Some(table1) = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT) else {
                va += PAGE_SIZE_USIZE as u64;
                continue;
            };
            let old = table1.get(vpn1);
            if old.is_valid() {
                // Preserve the physical address ([51:12]), replace the
                // flag bits (low 12 + NX + software bits).
                let ppn_bits = old.bits() & PageTableEntry::PHYS_MASK_PUBLIC;
                table1.set(vpn1, PageTableEntry::from_bits(ppn_bits | flags));
            }
            va += PAGE_SIZE_USIZE as u64;
        }
        // SAFETY: full TLB flush so the tightened permissions take effect
        // immediately. Remote shootdown too: a peer CPU running a task
        // of THIS mm may hold the old permissive entries — with PCID
        // those survive context switches, and even PCID-less they only
        // died at the peer's next CR3 reload (latent same-mm stale
        // window, closed with the broadcast; mask-filtered to the CPUs
        // that ever loaded this mm, 2026-11-12).
        crate::arch::ipi::flush_tlb_others_mm(self.tlb_cpu_mask(), 0, 0);
        crate::arch::mm::asid::flush_tlb_all();
    }

    /// brk system call implementation (legacy interface)
    pub fn do_brk(&self, new_brk: PageVirtAddr) -> Result<PageVirtAddr, MapError> {
        self.set_brk(new_brk)
    }

    /// Allocate stack space
    pub fn allocate_stack(&self, size: usize) -> Result<PageVirtAddr, MapError> {
        let stack_size = if size == 0 {
            user_addr::STACK_MAX_SIZE
        } else {
            size
        };
        let aligned_size = (stack_size + PAGE_SIZE_USIZE - 1) & !(PAGE_SIZE_USIZE - 1);

        let stack_top = PageVirtAddr::new(user_addr::STACK_TOP & !(PAGE_SIZE_USIZE - 1));
        let stack_start = PageVirtAddr::new(stack_top.as_usize() - aligned_size);

        let mut flags = VmaFlags::new();
        flags.insert(VmaFlags::READ | VmaFlags::WRITE | VmaFlags::GROWSDOWN);
        let mut vma = Vma::new(stack_start, stack_top, flags);
        vma.set_origin(VmaOrigin::from_bits(VmaOrigin::EXEC_STACK));
        self.map_vma(vma, Perm::ReadWrite)?;

        self.setup_stack(stack_top.as_usize(), stack_size);

        Ok(stack_top)
    }

}

/// Convert permission to page table flags.
///
/// x86 encoding: PRESENT implies read; RW gives write; exec is DEFAULT and
/// non-exec is expressed with NX (the mirror image of riscv, where R/X are
/// positive bits). The NX bit is therefore set unless the permission
/// includes exec.
pub(crate) fn perm_to_flags(perm: Perm, space_type: PageTableType) -> u64 {
    let mut flags = PageTableEntry::V | PageTableEntry::A | PageTableEntry::D
        | PageTableEntry::NX;
    match perm {
        Perm::None => {
            // Present-readable, no write, no exec (riscv twin maps
            // PROT_NONE to V|R — keep the same observable behavior).
        }
        Perm::Read => {}
        Perm::ReadWrite => {
            flags |= PageTableEntry::W;
        }
        Perm::ReadWriteExec => {
            flags |= PageTableEntry::W;
            flags &= !PageTableEntry::NX;
        }
        Perm::ReadExec => {
            flags &= !PageTableEntry::NX;
        }
        Perm::Exec => {
            flags &= !PageTableEntry::NX;
        }
    }
    if space_type == PageTableType::User {
        flags |= PageTableEntry::U;
    }
    flags
}

// ==================== Page table walker ====================

/// 4-level page-table walker (same debug shape as riscv64: returns
/// (ppn, full_pte_bits); handles 2MB/1GB leaves).
pub struct PageTableWalker;

impl PageTableWalker {
    /// Walk to find the physical page for `virt`. Total for any inputs:
    /// the root and every intermediate frame pass the stale-frame guard
    /// (the inline guards the raw walk carried), so a garbage root or
    /// recycled intermediate returns None like any unmapped address.
    pub fn walk(user_root_ppn: u64, virt: u64) -> Option<(u64, u64)> {
        let a = VirtAddr::new(virt);

        // Root guard: a caller whose mm was freed under it (unpinned
        // procfs borrow) feeds a garbage root ppn — the very first
        // get_page_table_virt then dies in phys_to_virt OVERFLOW
        // (exitwalk probe: generate_smaps -> walk with root phys
        // 0xf888000000000000). Bail with the same bounded forensic line.
        {
            let root_pa = user_root_ppn << PAGE_SHIFT;
            if crate::mm::page_desc::descs_published()
                && root_pa != 0
                && !crate::mm::phys_valid(root_pa as usize)
            {
                static ROOT_STALE: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if ROOT_STALE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                    crate::pr_err!(
                        "PT-WALK-STALE: root={:#x} va={:#x} ROOT phys {:#x} off-machine, pid={}",
                        user_root_ppn, virt, root_pa,
                        crate::sched::get_current_pid()
                    );
                }
                return None;
            }
        }
        let mut table = PtTable::from_phys(user_root_ppn << PAGE_SHIFT)?;

        // PML4 → PUD → PMD
        for level in (1..=3u8).rev() {
            let pte = table.get(a.vpn(level) as usize);
            if !pte.is_valid() {
                return None;
            }
            if level > 1 && pte.is_leaf() {
                // 1GB (PUD leaf) or 2MB (PMD leaf) huge page
                let shift = PAGE_SHIFT + 9 * (level as u64 - 1);
                let offset = virt & ((1 << shift) - 1);
                let phys = pte.phys_addr() + offset;
                return Some((phys >> PAGE_SHIFT, pte.bits()));
            }
            // Stale-intermediate guard (exitwalk probe, PT-teardown vs
            // walkers): a walker that reaches an intermediate entry whose
            // target is not machine memory is walking a freed/recycled
            // (or never-table) frame. Feeding it to get_page_table_virt
            // used to die in phys_to_virt OVERFLOW (bogus phys
            // 0xf888000000000000, PageTableWalker::walk ->
            // get_page_table_virt, full-machine panic). Bail out with a
            // bounded forensic line that names the walk inputs so the
            // racing walker/lifetime gap is attributable, and return None
            // like any unmapped address.
            {
                let pa = pte.phys_addr();
                if crate::mm::page_desc::descs_published() && pa != 0 && !crate::mm::phys_valid(pa as usize) {
                    static WALK_STALE: core::sync::atomic::AtomicUsize =
                        core::sync::atomic::AtomicUsize::new(0);
                    if WALK_STALE.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                        crate::pr_err!(
                            "PT-WALK-STALE: root={:#x} va={:#x} lvl={} pte={:#x} -> phys {:#x} off-machine, pid={}",
                            user_root_ppn, virt, level, pte.bits(), pa,
                            crate::sched::get_current_pid()
                        );
                    }
                    return None;
                }
            }
            table = PtTable::from_phys(pte.phys_addr())?;
        }

        let pte = table.get(a.vpn(0) as usize);
        if !pte.is_valid() {
            return None;
        }
        Some((pte.ppn(), pte.bits()))
    }
}

/// Allocate one user page from the zone allocator (physical address).
pub fn alloc_user_phys_page() -> Option<u64> {
    let addr = crate::mm::page_alloc::alloc_pages(crate::mm::zone::GfpFlags::GFP_KERNEL, 0);
    if addr == 0 { None } else { Some(addr as u64) }
}

// ==================== User Address Space Management ====================
/// Create user address space: fresh PML4 with the kernel half shared and
///
/// Collected into `arch::arch_floor` (INV-ARCH-MM-OPS-25): the unsafe floor moved there
/// verbatim; this safe wrapper keeps the original call path.
pub 
fn create_user_address_space() -> Option<u64> {


                                              let phys_addr = alloc_pages(GfpFlags::GFP_USER, 0);
                                              if phys_addr == 0 {
                                                  return None;
                                              }

                                              // Validate physical address is within actual physical memory range.
                                              if crate::mm::layout::is_kernel_layout_initialized() {
                                                  let layout = crate::mm::layout::kernel_layout();
                                                  let phys_end = layout.phys_base + layout.phys_size;

                                                  if phys_addr < layout.phys_base || phys_addr >= phys_end {
                                                      // Invalid physical address - outside memory range
                                                      return None;
                                                  }
                                              }

                                              let root_page = phys_addr as u64;

                                              // Stamp the root into the PT ledger (it comes from alloc_pages, NOT
                                              // alloc_page_table, so it is otherwise unstamped and its teardown free
                                              // is refused — one leaked frame per exec'd mm).
                                              crate::arch::x86_64::mm::mmu_init::PT_LEDGER.stamp_root(root_page >> PAGE_SHIFT);

                                              // K1-BAR: from this point on, new kernel-half PML4 entries installed
                                              // in the static root (per-BAR ioremap arena) are invisible to mm
                                              // trees forked earlier — they copied the kernel-half links at their
                                              // own creation. PCI probe must finish before the first user mm;
                                              // ioremap_bar_kernel reports a violation loudly.
                                              crate::arch::x86_64::mm::mmu_init::mark_user_mms_exist();

                                              let root_ppn = root_page / PAGE_SIZE;
                                              if let Some(root_table) = PtTable::from_phys(root_page) {
                                                  root_table.zero_entries();
                                              }

                                              // ALWAYS clone from the static kernel root — root_page_table_ppn()
                                              // reads CR3, which is a USER root while another task is current.
                                              let kernel_ppn = get_kernel_page_table_ppn();
                                              copy_kernel_mappings(root_ppn, kernel_ppn);

                                              // Fixmap lives in the kernel half (PML4[511]) on x86 — already
                                              // shared by the link copy above; nothing to do (riscv64 needs the
                                              // explicit copy because its fixmap sits below KERNEL_PGD_START).
                                              // (No-op on x86; the fixmap lane owns its conversion.)
                                               crate::arch::x86_64::mm::fixmap::copy_fixmap_to_user(root_ppn) ;

                                              Some(root_ppn)

}

/// Copy kernel mappings into a fresh user PML4.
///
/// 1. Kernel-space PML4 entries (256..512) are copied as LINKS — every
///    process shares the kernel's PUD/PMD/PT tables. Safe because the
///    teardown walk never descends into the kernel half and these tables
///    are never freed.
/// 2. The low identity subtree (PML4[0] — the device windows at
///    0xb0000000/0xfec00000/0xfee00000 the kernel touches from trap
///    context on a user CR3) is CLONED leaf-only: new PUD/PMD/PT tables
///    whose entries reproduce the kernel's leaf translations. Sharing the
///    underlying tables would let a user mmap write into the shared boot
///    tables; cloning means a MAP_FIXED over a window demotes THIS
///    process's private tables only (and clear_pte restores the device
///    translation on teardown).
pub(crate) fn copy_kernel_mappings(user_root_ppn: u64, kernel_root_ppn: u64) {
    let kernel_phys = kernel_root_ppn * PAGE_SIZE;
    let user_phys = user_root_ppn * PAGE_SIZE;

    let kernel_table = PtTable::from_phys(kernel_phys);
    let Some(user_table) = PtTable::from_phys(user_phys) else { return };

    user_table.zero_entries();

    // ---- Low half (PML4[0..256]): EMPTY — pure user mappings ----
    // The E8-MM low-identity clone used to live here (device windows
    // copied leaf-only into every mm so trap-context MMIO worked under
    // user CR3s). That put supervisor mappings inside the user half,
    // where fork copies, demand fills and teardown walked them as user
    // tables — the x86 text-scribbler family (a demoted identity window
    // freed one incarnation, reused as file data, then parsed as page
    // tables by the next walk). Trap-context MMIO now goes through the
    // KERNEL-HALF device alias (setup_device_mappings), which the shared
    // kernel-half links below already provide under every CR3.

    // ---- Kernel-space PML4 entries (256..512): shared links ----
    if let Some(kernel_table) = kernel_table {
        for i in KERNEL_PGD_START..PTRS_PER_PGD as usize {
            let pte = kernel_table.get(i);
            if pte.is_valid() {
                user_table.set(i, pte);
            }
        }
    }

    fence(Ordering::SeqCst);
}

/// Map user page
///
/// Returns false when the mapping could not be installed (page-table
/// allocation failure — failible map_page, fake-OOM family).
pub fn map_user_page(user_root_ppn: u64, user_virt: VirtAddr, phys: PhysAddr, flags: u64) -> bool {
    map_page(user_root_ppn, user_virt, phys, flags)
}

/// Global PTE-modification lock (interface parity with riscv64)
///
/// Leaf-PTE exclusion epoch (INV-LOCK-7; type `GlobalPteLock`, see
/// mm/mm_struct.rs and docs/architecture/lock-ordering.md).
///
/// x86_64 runs in SPLIT mode: leaf-PTE writers that can reach the owning
/// mm take that mm's `PteLock` (epoch SHARED + per-mm spin) via
/// `pte_lock_for(mm)` — writers of different mms run concurrently, which
/// is what breaks the fork-walk CPU monopoly. Holders of THIS static
/// (epoch EXCLUSIVE) keep the old whole-domain one-writer-at-a-time
/// semantics: the ipc install paths (binder / sysv_shm), `map_user_region`
/// (exec/fresh-table/device cold paths), and kernel-root maps.
///
/// Direct users must NOT be reachable while any per-mm PTE section is
/// held by the same CPU (write-inside-read self-deadlocks) — the old
/// global-Spinlock discipline forbade the same nestings, so no live path
/// regresses.
pub static PTE_MODIFY_LOCK: crate::mm::mm_struct::GlobalPteLock =
    crate::mm::mm_struct::GlobalPteLock::new();

/// Per-mm leaf-PTE section hook (INV-LOCK-7): every site that can reach
/// the owning mm locks through here instead of PTE_MODIFY_LOCK.
#[inline]
pub fn pte_lock_for(mm: &crate::mm::mm_struct::MmStruct) -> &crate::mm::mm_struct::PteLock {
    mm.pte_lock()
}

/// map_page caller-context marker (corruption hunt, advisory): set right
/// before the unchecked map helpers run so the PTE-OVERWRITE-LIVE
/// tripwire can name the site. Values:
/// 1 shmat attach, 2 mmap(/dev/fb0), 3 mmap MAP_SHARED|ANON eager,
/// 4 mremap copy, 5 ashrem/ashmem pin, 6 brk growth, 7 anon demand fault,
/// 8 file/shm demand fault, 9 swap-in. 0 = unset.
pub static MM_CTX: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// ==================== Leaf primitives for shared mm code (FD-1) ====================
//
// mm/rmap.rs (try_to_unmap_inner) and mm/compact.rs (remap_page) used to
// carry Sv39 manual descents of their own — root indexed with bits 38:30
// — which on this 4-level arch read the WRONG PML4 slot, failed
// is_valid(), and silently no-oped: swap-out unmap reclaimed nothing and
// compaction migration always aborted. The walk shape (PML4 → PUD → PMD
// → PTE, bits 47:39..20:12) and the PTE encoding are arch facts and live
// here; the shared mm code calls only these three primitives.

/// Permission/flag bits of a 4K leaf PTE — everything except the PFN
/// field: P|RW|US|PWT|PCD|A|D|PAT|G, the COW/PCACHE software bit 9, and
/// NX (bit 63 — dropping it would widen a migrated NX mapping back to
/// executable). This is the exact bit set [`leaf_pte_install`] puts
/// back.
#[inline]
pub fn pte_flag_bits(bits: u64) -> u64 {
    (bits & 0x3FF) | (bits & PageTableEntry::NX)
}

/// Default flag bits for an anonymous user page — compaction's fallback
/// when the pre-unmap walk could not recover the live PTE. Present, RW,
/// user, accessed, dirty, NX (the demand-fault path's anon default:
/// exec's per-segment W^X keeps anon data non-exec).
pub const PTE_FLAGS_ANON_DEFAULT: u64 = PageTableEntry::P | PageTableEntry::RW
    | PageTableEntry::US | PageTableEntry::A | PageTableEntry::D
    | PageTableEntry::NX;

/// Replace the 4K leaf PTE at `vaddr` with raw `new_bits` (0 = unmap; a
/// swap or migration entry — a non-present leaf may carry arbitrary
/// software bits, the extable/fault path decodes them), under this mm's
/// PTE lock. The leaf must still be present and map `expect_pfn` (the
/// R7-C3 re-validation: the caller's lock-free walk may have raced a
/// concurrent leaf writer). Returns true when the leaf was replaced; the
/// caller owns the TLB flush.
///
/// A large-page leaf at an upper level has no 4K slot to replace —
/// returns false (anonymous reclaim targets 4K mappings only).
///
/// # Safety
/// `root_ppn` must be a live page-table root of `mm` (pinned by the
/// caller), and `vaddr` a user address of that mm.
pub fn leaf_pte_replace(
    mm: &crate::mm::mm_struct::MmStruct,
    root_ppn: u64,
    vaddr: u64,
    expect_pfn: u64,
    new_bits: u64,
) -> bool {
    let _g = pte_lock_for(mm).lock_irqsave();
    let vpn4 = ((vaddr >> 39) & 0x1FF) as usize;
    let vpn3 = ((vaddr >> 30) & 0x1FF) as usize;
    let vpn2 = ((vaddr >> 21) & 0x1FF) as usize;
    let vpn1 = ((vaddr >> 12) & 0x1FF) as usize;
    let Some(root_table) = PtTable::from_phys(root_ppn << PAGE_SHIFT) else {
        return false;
    };
    let pte4 = root_table.get(vpn4);
    if !pte4.is_valid() {
        return false;
    }
    let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte3 = table3.get(vpn3);
    if !pte3.is_valid() || pte3.is_leaf() {
        return false;
    }
    let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte2 = table2.get(vpn2);
    if !pte2.is_valid() || pte2.is_leaf() {
        return false;
    }
    let Some(table1) = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte1 = table1.get(vpn1);
    if !pte1.is_valid() || pte1.ppn() != expect_pfn {
        return false;
    }
    table1.set(vpn1, PageTableEntry::from_bits(new_bits));
    // hp89 hunt: rmap-driven leaf replacement (reclaim/migration) —
    // record for post-hoc #GP attribution (mm/unwatch).
    crate::mm::unwatch::note(
        crate::mm::unwatch::KIND_LEAF_REPLACE,
        vaddr,
        new_bits,
        expect_pfn,
    );
    true
}

/// Rebuild a PRESENT 4K leaf mapping `pfn` at `vaddr` from saved flag
/// bits ([`pte_flag_bits`] shape), under this mm's PTE lock. The leaf
/// slot MUST currently hold the compaction migration marker
/// ([`crate::mm::swap::is_migration_entry`]) — the unmap step leaves it
/// in exactly the leaves that mapped the migrated frame, so a leaf
/// holding anything else (another task's page at the same numeric
/// address, an empty slot) is left untouched and false is returned. Only
/// the intermediate levels must exist. The present bit is OR-ed in
/// unconditionally (the saved bits of a live leaf carry it; the fallback
/// constant does too). Returns true when installed; the caller owns the
/// TLB flush.
///
/// # Safety
/// `root_ppn` must be a live page-table root of `mm` (pinned by the
/// caller), and `vaddr` a user address of that mm.
pub fn leaf_pte_install(
    mm: &crate::mm::mm_struct::MmStruct,
    root_ppn: u64,
    vaddr: u64,
    pfn: u64,
    flags: u64,
) -> bool {
    let _g = pte_lock_for(mm).lock_irqsave();
    let vpn4 = ((vaddr >> 39) & 0x1FF) as usize;
    let vpn3 = ((vaddr >> 30) & 0x1FF) as usize;
    let vpn2 = ((vaddr >> 21) & 0x1FF) as usize;
    let vpn1 = ((vaddr >> 12) & 0x1FF) as usize;
    let Some(root_table) = PtTable::from_phys(root_ppn << PAGE_SHIFT) else {
        return false;
    };
    let pte4 = root_table.get(vpn4);
    if !pte4.is_valid() {
        return false;
    }
    let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte3 = table3.get(vpn3);
    if !pte3.is_valid() || pte3.is_leaf() {
        return false;
    }
    let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte2 = table2.get(vpn2);
    if !pte2.is_valid() || pte2.is_leaf() {
        return false;
    }
    let Some(table1) = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT) else {
        return false;
    };
    // Only a migration marker leaf is ours to rebuild (see the doc
    // comment): never a live mapping of some other frame.
    if !crate::mm::swap::is_migration_entry(table1.get_raw(vpn1)) {
        return false;
    }
    let new_bits = (pfn << 12) | pte_flag_bits(flags) | PageTableEntry::P;
    table1.set(vpn1, PageTableEntry::from_bits(new_bits));
    true
}

/// Map a user region: `phys_start` pages mapped at `virt_start` in
/// lockstep over `size` bytes.
///
/// NOTE (interface deviation, deliberate): the bring-up stub had
/// `map_user_region(root, virt, size, phys: Option<PhysAddr>, flags) ->
/// bool`; every generic caller (exec.rs, syscall/memory.rs, io_uring)
/// compiles against the riscv64 shape used here instead. Signature
/// changed to match the compiled-against arch interface.
pub fn map_user_region(
    user_root_ppn: u64,
    virt_start: u64,
    phys_start: u64,
    size: u64,
    flags: u64,
) {
    // GLOBAL-mode section (INV-LOCK-7): this helper only receives the
    // root PPN, so it cannot reach the owning mm's PteLock. Its callers
    // are cold paths (exec building a fresh unpublished tree, kernel-root
    // windows, one-shot device maps), so whole-domain exclusion is the
    // right trade here.
    let _pte_guard = PTE_MODIFY_LOCK.lock();
    let virt_end_checked = virt_start.checked_add(size);
    let virt_end_val = match virt_end_checked {
        Some(v) => v,
        None => panic!("map_user_region: virt_start + size overflow"),
    };

    let virt_start_addr = VirtAddr::new(virt_start);
    let phys_start_addr = PhysAddr::new(phys_start);

    let mut virt = virt_start_addr.floor();
    let end = VirtAddr::new(virt_end_val).ceil();

    while virt.bits() < end.bits() {
        let offset = virt.bits() - virt_start_addr.bits();
        let phys = PhysAddr::new(phys_start_addr.bits() + offset);
        map_page(user_root_ppn, virt, phys, flags);
        virt = VirtAddr::new(virt.bits() + PAGE_SIZE);
    }
}

/// Allocate and map user memory.
///
/// Serves the request with power-of-two buddy blocks capped at order 10
/// (4 MiB). A single block smaller than the request while the mapping
/// still covered the FULL size walked past the allocated block into
/// arbitrary neighbouring physical frames (riscv64 history). Chunking the
/// allocation keeps the mapped range inside pages we own.
pub fn alloc_and_map_user_memory(
    user_root_ppn: u64,
    virt_addr: u64,
    size: u64,
    flags: u64,
) -> Option<u64> {
    if size == 0 { return None; }
    let page_count = ((size + PAGE_SIZE - 1) / PAGE_SIZE) as usize;

    let mut first_phys = 0u64;
    let mut mapped_pages = 0usize;

    while mapped_pages < page_count {
        let remain = page_count - mapped_pages;
        let order = if remain == 1 {
            0
        } else {
            (remain.next_power_of_two().trailing_zeros() as usize).min(10)
        };
        let block_pages = 1usize << order;
        // block_pages >= remain whenever remain <= 1024 (ceil-log2), so the
        // last chunk covers the rest exactly; bigger remain takes 1024-page
        // (4 MiB) blocks.
        let chunk_pages = remain.min(block_pages);
        let chunk_bytes = chunk_pages * PAGE_SIZE as usize;

        let phys_addr = alloc_pages(GfpFlags::GFP_USER, order);

        if phys_addr == 0 {
            // Keep the pre-failure all-or-nothing semantics: report
            // failure; sys_brk then leaves the break unchanged (chunks
            // mapped so far are zeroed anonymous pages that a retry
            // re-maps over).
            return None;
        }

        // Zero BEFORE mapping: the pages are reachable through the linear
        // map regardless. Mapping first exposed stale page contents (old
        // freed data) to user space for the duration of the memset — an
        // information leak window on every execve.
        let virt_addr_ptr = phys_to_virt(PhysAddr::new(phys_addr as u64));
        super::mmu_init::zero_owned_pages(virt_addr_ptr.bits(), block_pages * PAGE_SIZE as usize);

        // PRESERVE PRESENT LEAVES (Linux do_brk_flags only maps ABSENT
        // pages). A brk shrink that failed to unmap (its munmap error is
        // ignored), or any stale leaf left in the growth window, used to
        // be blindly re-mapped with the fresh zero block — destroying
        // whatever still lived there (PTE-OVERWRITE-LIVE burst
        // 0x502000-0x519000 in gnome-shell's heap; the [pango] FcInit
        // abort/SIGSEGV). Skip pages that already have a present
        // translation; free the block's skipped pages back.
        {
            let mut skipped = 0usize;
            let base_pfn = phys_addr >> PAGE_SHIFT;
            for i in 0..chunk_pages {
                let va = virt_addr + ((mapped_pages + i) * PAGE_SIZE as usize) as u64;
                let present = PageTableWalker::walk(user_root_ppn, va)
                    .map_or(false, |(_p, bits)| {
                        bits & PageTableEntry::P != 0
                    });
                if present {
                    crate::mm::page_alloc::free_pages(
                        ((base_pfn + i) as usize) << PAGE_SHIFT,
                        0,
                    );
                    skipped += 1;
                    continue;
                }
                map_user_region(
                    user_root_ppn,
                    va,
                    ((base_pfn + i) as u64) << PAGE_SHIFT,
                    PAGE_SIZE as u64,
                    flags,
                );
            }
            let _ = skipped;
        }

        // R7-C5: the rounded-up block allocated 2^order pages but the
        // mapping only covers chunk_pages — the unmapped excess has no
        // PTE, so no teardown path would ever free it. Free the excess as
        // order-0 pages right away; buddy coalescing rebuilds larger
        // blocks lazily.
        if block_pages > chunk_pages {
            let base_pfn = phys_addr >> PAGE_SHIFT;
            for pfn in (base_pfn + chunk_pages)..(base_pfn + block_pages) {
                crate::mm::page_alloc::free_pages(pfn << PAGE_SHIFT, 0);
            }
        }

        if mapped_pages == 0 {
            first_phys = phys_addr as u64;
        }
        mapped_pages += chunk_pages;
    }

    Some(first_phys)
}

/// Allocate and map to the kernel table (user-flagged)
pub fn alloc_and_map_to_kernel_table(
    virt_addr: u64,
    size: u64,
    flags: u64,
) -> Option<u64> {
    let page_count = ((size + PAGE_SIZE - 1) / PAGE_SIZE) as usize;

    if size == 0 { return None; }

    // Single contiguous block only (see alloc_and_map_user_memory): a
    // request no buddy block can cover must FAIL, not map past the block
    // into frames the buddy still owns.
    let order = (page_count.next_power_of_two().trailing_zeros() as usize).min(crate::mm::zone::MAX_ORDER);
    if (1usize << order) < page_count {
        return None;
    }
    let alloc_size = (1usize << order) * PAGE_SIZE as usize;

    let phys_addr = alloc_pages(GfpFlags::GFP_USER, order);

    if phys_addr == 0 {
        return None;
    }

    let kernel_ppn = get_kernel_page_table_ppn();

    let user_flags = flags | PageTableEntry::U;

    // Zero BEFORE mapping (same leak-window fix as alloc_and_map_user_memory).
    let virt_addr_ptr = phys_to_virt(PhysAddr::new(phys_addr as u64));
    super::mmu_init::zero_owned_pages(virt_addr_ptr.bits(), alloc_size);

    map_user_region(kernel_ppn, virt_addr, phys_addr as u64, size, user_flags);

    // R7-C5: free the rounded-up block's unmapped excess at once. The
    // mapped prefix stays physically contiguous (exec writes via
    // phys_base + vaddr offset).
    {
        let block_pages = 1usize << order;
        if block_pages > page_count {
            let base_pfn = phys_addr >> PAGE_SHIFT;
            for pfn in (base_pfn + page_count)..(base_pfn + block_pages) {
                crate::mm::page_alloc::free_pages(pfn << PAGE_SHIFT, 0);
            }
        }
    }

    Some(phys_addr as u64)
}

/// Allocate and map to a user table (chunked, see
/// alloc_and_map_user_memory — the returned phys base is the FIRST block
/// only; callers that need to write the whole range must walk the page
/// tables, not assume phys contiguity).
///
/// Chunk sizing is BINARY DECOMPOSITION (abi-review session 2, twin of
/// the riscv64 implementation): each iteration takes the largest
/// power-of-two block that FITS in the remaining request (floor), never
/// a rounded-up block whose excess must be freed back. The old ceil-pow2
/// path zeroed the whole rounded block (128 KB zeroed for a 76 KB image,
/// 256 KB for a 132 KB stack — measured as the #1 exec cost center,
/// perf-report 8.10.23 'map') and paid one zone-locked order-0 free per
/// excess page (12 for a 19-page image, 31 for a 33-page stack). A
/// 33-page request maps as 32+1 — two blocks, NOT contiguous; only the
/// page-table walk may address the range.
pub fn alloc_and_map_to_user_table(
    user_ppn: u64,
    virt_addr: u64,
    size: u64,
    flags: u64,
) -> Option<u64> {
    let page_count = ((size + PAGE_SIZE - 1) / PAGE_SIZE) as usize;

    if size == 0 { return None; }

    let user_flags = flags | PageTableEntry::U;

    let mut first_phys = 0u64;
    let mut mapped_pages = 0usize;
    while mapped_pages < page_count {
        let remain = page_count - mapped_pages;
        // floor(log2(remain)), capped at MAX_ORDER; block_pages <= remain
        // always, so chunk == block and no excess exists.
        let order = ((usize::BITS - 1 - remain.leading_zeros()) as usize)
            .min(crate::mm::zone::MAX_ORDER);
        let block_pages = 1usize << order;
        let chunk_pages = remain.min(block_pages);
        let chunk_bytes = chunk_pages * PAGE_SIZE as usize;

        let phys_addr = alloc_pages(GfpFlags::GFP_USER, order);
        if phys_addr == 0 {
            return None; // all-or-nothing; the RAII guard frees partial tables
        }

        // Zero BEFORE mapping (same leak-window fix): the frames come from
        // the buddy and may carry a previous owner's data. With floor-pow2
        // chunks every allocated page is mapped, so zeroing chunk_bytes
        // zeroes the whole block — the old block_pages zero covered the
        // rounded-up excess too, pure waste.
        let virt_addr_ptr = phys_to_virt(PhysAddr::new(phys_addr as u64));
        super::mmu_init::zero_owned_pages(virt_addr_ptr.bits(), chunk_bytes);

        map_user_region(
            user_ppn,
            virt_addr + (mapped_pages * PAGE_SIZE as usize) as u64,
            phys_addr as u64,
            chunk_bytes as u64,
            user_flags,
        );

        if mapped_pages == 0 {
            first_phys = phys_addr as u64;
        }
        mapped_pages += chunk_pages;
    }

    Some(first_phys)
}

// ==================== Copy-on-Write Support ====================

/// Copy-on-Write flags
///
/// COW marker uses x86 PTE software-available bit 9 (bit 8 is GLOBAL on
/// x86, unlike riscv where bit 8 was free).
pub mod cow_flags {
    pub const COW: u64 = 1 << 9;

    /// This PTE maps a PAGE-CACHE frame directly (mm filemap_fault, x86_64)
    /// and OWNS one page-cache pin (`CachedPage.ref_count`) plus one page
    /// descriptor reference for its mapping lifetime. Carried through
    /// mprotect rewrites and PROT_NONE markers like COW; dropped (with the
    /// matching `page_cache::put_by_key`) at unmap, mm teardown, and the
    /// COW break; duplicated (with `pin_by_key` + get_page) by the fork
    /// walk. Session 25: MAP_SHARED cache mappings carry it TOO (with the
    /// PCACHE_SHARED bit below) — the old riscv-style permanent pin is
    /// gone; every alias owns its pin, so unmap bounds alias memory by
    /// live mappings instead of forever.
    pub const PCACHE: u64 = 1 << 10;
    /// Session 25 (MAP_SHARED writeback): this PCACHE leaf belongs to a
    /// MAP_SHARED VMA and maps the cache frame WRITABLE — stores go
    /// straight into the frame (mapper coherence by construction). Unlike
    /// a private cache leaf, a W-upgrade (mprotect/marker re-present) must
    /// grant W IN PLACE instead of forcing the COW bit: a COW copy would
    /// fork a private frame, splitting the mapping from the cache and from
    /// every other mapper. Carried (preserved) through PTE rewrites like
    /// PCACHE itself; fork's cow_exempt (SHARED VMAs) copies it as-is.
    pub const PCACHE_SHARED: u64 = 1 << 11;
    /// Pin-free read-only alias of a page-cache frame (perf-gap-hunt
    /// 2026-11-04): a PCACHE leaf created by the SHARED read fault-around
    /// batch. It holds NEITHER a page-cache pin NOR a page-descriptor
    /// reference — only the descriptor mapcount (inc at install, dec at
    /// unmap). Eviction and write(2)-invalidation safety come from the
    /// mapcount: page-cache reclaim skips frames whose mapcount > 0 (the
    /// same shape as the reference kernel's page_mapped() check — one
    /// atomic per PTE instead of a pin + refcount round trip, which is
    /// what makes 512-page fault-around windows affordable). Always
    /// carried TOGETHER with PCACHE (identity consumers key on PCACHE;
    /// this bit selects the release discipline). mprotect rewrites
    /// preserve it like PCACHE; a W-grant treats it like PCACHE_SHARED
    /// (in-place W + dirty mark — the leaf is a SHARED-VMA form). Fork
    /// copies it with inc_mapcount only (no pin, no get_page). Bit 52 is
    /// above the 52-bit PHYS_MASK and below the swap-signature bits —
    /// software-available on x86-64 paging for any MAXPHYADDR ≤ 52.
    pub const PCACHE_RO: u64 = 1 << 52;
}

/// Drop the page-cache pin owned by ONE mapping of a cache-backed frame
/// (the PTE carried `cow_flags::PCACHE`). The descriptor's mapping/index
/// fields carry the page-cache eviction keys (set by cache insert); this
/// must run AFTER the descriptor's `put_page_site` so the frame's
/// refcount is already back at the cache's base reference before the pin
/// drop — which may release and free an invalidated entry — decides the
/// frame's fate. No-op when the cache entry is already gone (floored put
/// discipline, R14-16).
pub(crate) fn release_cache_mapping_pin(ppn: usize) {
    use crate::mm::page_desc::page_desc;
    let Some(page) = page_desc(ppn) else { return };
    // Descriptor of a live frame that was mapped until this unmap;
    // mapping/index are only cleared by the cache's own release path,
    // which cannot run while a pin (held until this call) exists.
    let key = page.mapping() as u64;
    let index = page.index() as u64;
    if key != 0 {
        crate::fs::page_cache::get_page_cache().put_by_key(key, index);
    }
}

/// Copy page table with COW marking (4-level).
///
/// Kernel mappings (PML4[256..512], links) are shared by copying PML4
/// entries. The low identity subtree (PML4[0], cloned per-mm at creation)
/// and all user mappings are walked: leaves with U=0 (kernel device
/// translations) are copied as-is; user-writable leaves are downgraded to
/// read-only + COW in BOTH parent and child (unless cow_exempt).
///
/// NOTE vs riscv64 twin: same discipline — the framebuffer physical-range
/// exemption keys on the invariant device-shared frame range, not the
/// (derived, fragile) VMA flags, so no fork can ever COW the scanout away
/// (see the twin's comment for the fb0 read-regression history).
///
/// A failure after the child's root was allocated leaves part of a child
/// tree behind (the references, page-cache pins and swap slot references
/// the copy had taken, and the page-table pages). The walk does not
/// release it: it hands the root back through `partial`, and the caller
/// releases it (`mm_struct::release_partial_fork_tree`), with the walk a
/// child's exit runs.
pub fn copy_page_table_cow(
    parent: &crate::mm::mm_struct::MmStruct,
    cow_exempt: &[(u64, u64)],
    vma_ranges: &[(u64, u64)],
    partial: &mut Option<u64>,
) -> Option<u64> {
    *partial = None;
    let parent_root_ppn = parent.root_ppn();
    // NOTE (launcher wall fix, session-3, updated for per-mm sections):
    // the walk runs CHUNKED — one PTE section per leaf table (vpn2
    // iteration), with cond_resched() at every chunk boundary. The parent
    // chunk takes the PARENT mm's PteLock (INV-LOCK-7): per-PTE atomicity
    // vs demand faults, COW faults, mprotect/munmap of THIS mm is
    // preserved (every same-mm leaf writer takes the same per-mm spin);
    // faults of OTHER mms no longer queue behind the walk — that
    // cross-mm serialization was the fork-walk CPU monopoly. Structural
    // safety is unchanged: the parent mm is Arc-pinned by the forking
    // task (teardown cannot run) and intermediate tables are never
    // unlinked mid-life. The caller (AddressSpace::fork) holds NO lock
    // across the walk.
    use crate::mm::page_desc::page_desc;

    // forkprof scalars (armed check hoisted out of the PTE loop).
    let fp_count = crate::debug::forkprof::on();

    // Framebuffer frames (virtio-gpu scanout backing store) are
    // device-shared memory and must NEVER be COW-marked — mirror of the
    // riscv64 twin (see its long comment for the failure history).
    let fb_frame_range: Option<(u64, u64)> = crate::drivers::gpu::get_framebuffer_info()
        .map(|i| (i.addr >> 12, (i.addr + i.size as u64 + 0xFFF) >> 12));

    if parent_root_ppn == 0 {
        return None;
    }

    let child_root_phys = alloc_page_table()?;
    let child_root_ppn = child_root_phys >> PAGE_SHIFT;
    // From here to the end a failure leaves a built part of the tree.
    *partial = Some(child_root_ppn);

    let parent_root_phys = parent_root_ppn << PAGE_SHIFT;
    // Structural liveness (the Arc-pinned parent + per-chunk PTE locks);
    // the stale-frame guard adds the recycled-frame containment.
    let parent_root = PtTable::from_phys_live(parent_root_phys)?;
    let child_root = PtTable::from_phys_live(child_root_phys)?;

    for vpn4 in 0..512usize {
        let pte4 = parent_root.get(vpn4);

        if !pte4.is_valid() {
            continue;
        }

        // Kernel half (PML4[256..512]): share the link directly. These
        // entries are never freed per-mm, so no refcount games are needed.
        if vpn4 >= KERNEL_PGD_START {
            child_root.set(vpn4, pte4);
            continue;
        }

        // User half (PML4[0..256], incl. the cloned identity subtree):
        // walk and copy with COW marking.
        let ppn3 = pte4.ppn();

        let child_pud_phys = alloc_page_table()?;
        let child_ppn3 = child_pud_phys >> PAGE_SHIFT;
        // Child links inherit the parent link's USER bit — x86 enforces
        // U/S at every walk level (see map_page_noflush's link_user).
        child_root.set(
            vpn4,
            PageTableEntry::from_bits(
                PageTableEntry::new_table_user(child_ppn3).bits() | (pte4.bits() & PageTableEntry::US),
            ),
        );

        let parent_pud = PtTable::from_phys_live(ppn3 << PAGE_SHIFT)?;
        let child_pud_ref = PtTable::from_phys_live(child_pud_phys)?;

        for vpn3 in 0..512usize {
            let pte3 = parent_pud.get(vpn3);

            if !pte3.is_valid() {
                continue;
            }

            // 1GB leaf: kernel device/identity leaves (U=0) are shared
            // as-is; user 1GB leaves (never created by this port) bump
            // the refcount like any shared user page. Foreign
            // (boot-reserved, kernel-heap GEM/fb) frames are copied
            // as-is with NO refcount — see is_foreign_user_frame.
            if pte3.is_leaf() {
                if pte3.is_user()
                    && !crate::mm::page_alloc::is_foreign_user_frame(
                        (pte3.ppn() as usize) << PAGE_SHIFT,
                    )
                {
                    if let Some(page) = page_desc(pte3.ppn() as usize) {
                        page.get_page();
                        page.inc_mapcount();
                    }
                }
                child_pud_ref.set(vpn3, pte3);
                continue;
            }

            let ppn2 = pte3.ppn();

            let child_pmd_phys = alloc_page_table()?;
            let child_ppn2 = child_pmd_phys >> PAGE_SHIFT;
            child_pud_ref.set(
                vpn3,
                PageTableEntry::from_bits(
                    PageTableEntry::new_table_user(child_ppn2).bits() | (pte3.bits() & PageTableEntry::US),
                ),
            );

            let parent_pmd = PtTable::from_phys_live(ppn2 << PAGE_SHIFT)?;
            let child_pmd_ref = PtTable::from_phys_live(child_pmd_phys)?;

            for vpn2 in 0..512usize {
                let pte2 = parent_pmd.get(vpn2);

                if !pte2.is_valid() {
                    continue;
                }

                // ONE-LEAF-TABLE CHUNK under the PARENT's per-mm PTE
                // section (launcher wall fix, session-3; per-mm split,
                // INV-LOCK-7): the walk no longer holds one global
                // section for the whole parent tree — that monopolized a
                // CPU (preempt disabled) for the multi-second walk of a
                // large mm and blocked every other mm's faults behind it.
                // Exclusion still holds where it must:
                // - leaf-PTE atomicity (this table's reads/writes vs
                //   demand faults, COW faults, mprotect/munmap on the
                //   parent): the per-chunk parent PteLock, which every
                //   same-mm leaf writer also takes;
                // - structure: intermediate tables are never unlinked
                //   mid-life (only free_user_page_tables frees them, and
                //   the parent mm is Arc-pinned by the forking task, so
                //   its Drop cannot run during the walk); faults only
                //   ADD tables, and an index-ordered traversal reads
                //   additions either before or after the chunk that
                //   covers them — both consistent.
                {
                    // ONE-LEAF-TABLE CHUNK under the PARENT mm's PTE
                    // section (INV-LOCK-7) — see the walk-head comment.
                    let _pte_guard = pte_lock_for(parent).lock();

                    // (fork-frag lane) RE-READ the PMD entry under the
                    // chunk's lock: munmap now UNLINKS emptied leaf
                    // tables (pt_free_emptied_table) and the pte2 above
                    // was read WITHOUT the lock — between that read and
                    // this acquire, a concurrent munmap on the parent
                    // (another thread of the mm) may have cleared the
                    // entry and queued the frame for a deferred free.
                    // The re-read turns that race into "entry invalid,
                    // skip": this walk never dereferences an unlinked
                    // table. Upper levels (PML4/PUD/PMD tables) are
                    // never unlinked mid-life — only the PMD ENTRY is
                    // cleared — so pte3/pte4 staleness stays the benign
                    // add-only shape the walk always relied on.
                    let pte2 = parent_pmd.get(vpn2);
                    if !pte2.is_valid() {
                        continue;
                    }

                    // 2MB leaf: share (device/identity leaves, or user huge
                    // pages with a refcount bump). Foreign (boot-reserved,
                    // kernel-heap GEM/fb) frames are copied as-is with NO
                    // refcount — see is_foreign_user_frame.
                    if pte2.is_leaf() {
                        if pte2.is_user()
                            && !crate::mm::page_alloc::is_foreign_user_frame(
                                (pte2.ppn() as usize) << PAGE_SHIFT,
                            )
                        {
                            if let Some(page) = page_desc(pte2.ppn() as usize) {
                                page.get_page();
                                page.inc_mapcount();
                            }
                        }
                        child_pmd_ref.set(vpn2, pte2);
                    } else {
                        let ppn1 = pte2.ppn();

                        let child_pt_phys = alloc_page_table()?;
                        let child_ppn1 = child_pt_phys >> PAGE_SHIFT;
                        if fp_count {
                            crate::debug::forkprof::bump(crate::debug::forkprof::S_COW_TABLES, 1);
                        }
                        child_pmd_ref.set(
                            vpn2,
                            PageTableEntry::from_bits(
                                PageTableEntry::new_table_user(child_ppn1).bits() | (pte2.bits() & PageTableEntry::US),
                            ),
                        );

                        let parent_pt = PtTable::from_phys_live(ppn1 << PAGE_SHIFT)?;
                        let child_pt_ref = PtTable::from_phys_live(child_pt_phys)?;

                        // (sysmm-2x lane) VMA-RANGE-BOUNDED leaf scan —
                        // same shape as free_user_page_tables: by the
                        // mapping invariant only VMA-covered indices can
                        // hold present PTEs. A fragmented parent (munmap
                        // leaves emptied leaf tables behind) paid 512
                        // streamed loads per table here — the mm_cow
                        // 20 µs phase of the SMP-8 fork decomposition.
                        // A table with no covering VMA still allocates
                        // its child frame (the child links it, keeping
                        // the tree shape) and keeps the full defensive
                        // scan; >8 intersecting ranges likewise.
                        let mut scan_windows: [(usize, usize); 8] = [(0, 0); 8];
                        let mut n_windows = 0usize;
                        {
                            let wleaf_base = (vpn4 as u64) << 39
                                | (vpn3 as u64) << 30
                                | (vpn2 as u64) << 21;
                            let wleaf_end = wleaf_base + (1u64 << 21);
                            for &(rs, re) in vma_ranges {
                                let s = rs.max(wleaf_base);
                                let e = re.min(wleaf_end);
                                if e <= s {
                                    continue;
                                }
                                if n_windows == scan_windows.len() {
                                    n_windows = 0; // too fragmented: full scan
                                    break;
                                }
                                scan_windows[n_windows] = (
                                    ((s - wleaf_base) >> 12) as usize,
                                    ((e - wleaf_base) >> 12) as usize,
                                );
                                n_windows += 1;
                            }
                            if n_windows == 0 {
                                scan_windows[0] = (0, 512);
                                n_windows = 1;
                            }
                        }
                        for &(win_lo, win_hi) in &scan_windows[..n_windows] {
                        for vpn1 in win_lo..win_hi {
                            // Per-PTE atomicity vs demand/COW faults and
                            // mprotect/munmap: every access to this leaf
                            // table happens under the chunk's
                            // PTE_MODIFY_LOCK above.
                            let pte1 = parent_pt.get(vpn1);

                    if !pte1.is_valid() {
                        // copy_nonpresent_pte(): a swapped-out page is
                        // inherited. The child gets the same swap entry and
                        // takes a reference on the slot; skipping it handed
                        // the child a blank page where the parent keeps its
                        // data (every fork of a process with pages in swap).
                        // Other non-present leaves (migration entry,
                        // PROT_NONE marker) are not inherited.
                        if crate::mm::swap::is_swap_entry(pte1.bits()) {
                            if !crate::mm::swap::swap_duplicate(
                                crate::mm::swap::swap_entry_type(pte1.bits()),
                                crate::mm::swap::swap_entry_offset(pte1.bits()),
                            ) {
                                return None;
                            }
                            child_pt_ref.set(vpn1, pte1);
                        }
                        continue;
                    }

                    let is_user = pte1.bits() & PageTableEntry::U != 0;
                    let is_writable = pte1.is_writable();

                    // COW exemption (see MmStruct::fork): MAP_SHARED and
                    // device VMA pages are inherited as-is —
                    // write-protecting them in the PARENT would COW-divert
                    // every later store (the fbterm framebuffer-freeze
                    // root cause on riscv64).
                    let leaf_va = ((vpn4 as u64) << 39)
                        | ((vpn3 as u64) << 30)
                        | ((vpn2 as u64) << 21)
                        | ((vpn1 as u64) << 12);
                    // Leaf-table fast path (perf review 2026-10-31): when
                    // this whole 2MB leaf table lies outside every exempt
                    // region and the framebuffer range, the per-PTE scans
                    // below cannot match — skip them. One range check per
                    // table replaces one scan per PTE; tables overlapping
                    // a region keep the exact per-PTE granularity.
                    let leaf_base = leaf_va & !0x1F_FFFF;
                    let leaf_end = leaf_base + 0x20_0000;
                    let leaf_all_clear = cow_exempt
                        .iter()
                        .all(|(s, e)| leaf_end <= *s || leaf_base >= *e)
                        && fb_frame_range.map_or(true, |(lo, hi)| {
                            leaf_end <= (lo << 12) || leaf_base >= (hi << 12)
                        });
                    let cow_exempt_leaf = !leaf_all_clear
                        && (cow_exempt
                            .iter()
                            .any(|(s, e)| leaf_va >= *s && leaf_va < *e)
                            || fb_frame_range.map_or(false, |(lo, hi)| {
                                pte1.ppn() >= lo && pte1.ppn() < hi
                            }));

                    let new_pte = if is_user
                        && !crate::mm::page_alloc::is_foreign_user_frame(
                            (pte1.ppn() as usize) << PAGE_SHIFT,
                        )
                    {
                        // Foreign (boot-reserved, kernel-heap GEM/fb) frames
                        // take no refcount and never COW-mark — the else
                        // branch copies the PTE as-is (the mapping is
                        // inherited unchanged; the owning subsystem frees
                        // the memory).
                        let phys_ppn = pte1.ppn() as usize;
                        page_desc(phys_ppn).map_or(pte1, |page| {
                            // RO alias (cow_flags::PCACHE_RO): the child's
                            // copy is mapcount-only TOO — no pin to
                            // duplicate, no descriptor ref to take; the
                            // inc_mapcount below is the child's whole
                            // claim on the frame (eviction safety).
                            let leaf_is_ro =
                                pte1.bits() & cow_flags::PCACHE_RO != 0;
                            // PCACHE leaf (filemap_fault): the child's copy
                            // owns its own pin — without this, the parent's
                            // unmap would drop the LAST pin and eviction
                            // could free a frame the child still maps.
                            if !leaf_is_ro && pte1.bits() & cow_flags::PCACHE != 0 {
                                let key = page.mapping() as u64;
                                let index = page.index() as u64;
                                if !crate::fs::page_cache::get_page_cache()
                                    .pin_by_key(key, index)
                                {
                                    // Entry vanished while a pin existed —
                                    // cache/frame bookkeeping drift. The
                                    // mapping still works (frame is pinned
                                    // by the parent's not-yet-dropped pin);
                                    // do not COW-mark so the child's write
                                    // takes the normal COW copy path.
                                }
                            }

                            // Increment refcount for shared user pages (one ref per sharer)
                            if !leaf_is_ro {
                                page.get_page();
                            }
                            page.inc_mapcount();

                            if is_writable && !cow_exempt_leaf {
                                // COW: mark both parent and child PTEs as read-only
                                page.set_flag(crate::mm::page_desc::PageFlag::Cow);

                                let cow_pte_bits = pte1.bits() & !PageTableEntry::W | cow_flags::COW;

                                parent_pt.set(vpn1, PageTableEntry::from_bits(cow_pte_bits));

                                PageTableEntry::from_bits(cow_pte_bits)
                            } else {
                                pte1
                            }
                        })
                    } else {
                        pte1
                    };

                    child_pt_ref.set(vpn1, new_pte);
                    // forkprof scalar: PTEs copied (hoisted armed check —
                    // one relaxed load when off).
                    if fp_count {
                        crate::debug::forkprof::bump(crate::debug::forkprof::S_COW_PTES, 1);
                    }
                        }
                        } // (sysmm-2x) end VMA-range-bounded leaf scan window
                    } // else (non-leaf) — end of leaf-table processing
                } // end one-leaf-table chunk (PTE lock released)

                // Chunk boundary: no lock is held and the parent mm stays
                // Arc-pinned by the caller, so the walk state is stable.
                // cond_resched() yields ONLY when task context + fully
                // preemptible (it no-ops under any lock/bh/rcu section) —
                // with need_resched set this is what breaks the CPU
                // monopoly of a large-mm fork walk.
                crate::sched::cond_resched();
            }
        }
    }

    // SMP coherence: the walk above DOWNGRADED the parent's writable PTEs
    // to read-only+COW. A remote CPU's stale WRITABLE entries would bypass
    // COW and land in the frame now shared with the child (a silently LOST
    // private write), and stale reads resurrect pre-fork page contents.
    // PTE permission changes on a live mm require a TLB shootdown on ALL
    // CPUs that ever ran the mm (Linux flush_tlb_mm shape): IPI exactly
    // those peers (mask-filtered, 2026-11-12), full-flush locally.
    crate::arch::ipi::flush_tlb_others_mm(parent.tlb_cpu_mask(), 0, 0);
    crate::arch::mm::asid::flush_tlb_all();

    // The tree is complete: nothing is left behind for the caller to release.
    *partial = None;
    Some(child_root_ppn)
}

/// Outcome of a COW fault resolution attempt.
///
/// Keeps the "PTE changed under us" race apart from a genuine allocation
/// failure — mapping both to OutOfMemory SIGKILLed race losers with the
/// allocator nearly full (the riscv64 "fake OOM layer 2" family).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CowFaultResult {
    /// COW resolved: PTE is writable again (exclusive fast path, or a
    /// private copy was installed and mapped).
    Resolved,
    /// The PTE changed under us between the lock-free COW check and the
    /// locked re-walk. Not an error: re-execute the faulting instruction
    /// (mirrors Linux do_wp_page()'s re-check under the PTL).
    Retry,
    /// Allocating the private copy failed — a genuine out-of-memory.
    OutOfMemory,
}

/// Handle copy-on-write page fault (4-level walk under the faulting mm's
/// PTE section, INV-LOCK-7). `mm` must be the address space that owns
/// `root_ppn`.
pub fn handle_cow_fault(
    mm: &crate::mm::mm_struct::MmStruct,
    root_ppn: u64,
    fault_addr: VirtAddr,
) -> CowFaultResult {
    // S7-oom01wedge (x86 twin of the riscv64 fix): the private-copy
    // alloc_pages(GFP_USER) used to run INSIDE this PTE section — the
    // allocator slowpath under the PTE epoch starves global PTE writers
    // and same-mm sections on the other hart for the slowpath's full
    // duration (fleet s2 dump: 100+ s strands; riscv64 twin carried the
    // observed wedges). Linux discipline (wp_page_copy): allocate the
    // private copy BEFORE the PTE lock; every no-copy outcome here
    // already returns Retry/Resolved, so a wasted page is just freed.
    let spec_phys = match alloc_user_phys_page() {
        Some(p) => p,
        None => return CowFaultResult::OutOfMemory,
    };
    struct SpecPage(Option<u64>);
    impl Drop for SpecPage {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                crate::mm::page_alloc::free_pages(p as usize, 0);
            }
        }
    }
    let mut spec = SpecPage(Some(spec_phys));

    let _pte_guard = pte_lock_for(mm).lock();
    use crate::mm::page_desc::page_desc;

    let virt_addr = fault_addr.bits();

    let a = VirtAddr::new(virt_addr);
    let vpn4 = a.pgd_index() as usize;
    let vpn3 = a.pud_index() as usize;
    let vpn2 = a.pmd_index() as usize;
    let vpn1 = a.pte_index() as usize;

    // Re-walk under the section; a guard miss returns the same Retry the
    // restructured-tree arms below produce.
    let Some(root_table) = PtTable::from_phys(root_ppn << PAGE_SHIFT) else {
        return CowFaultResult::Retry;
    };
    let pte4 = root_table.get(vpn4);
    if !pte4.is_valid() {
        // Walk failure at re-check time: the upper levels were restructured
        // (teardown/fork) after handle_mm_fault's lock-free COW check.
        return CowFaultResult::Retry;
    }

    let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
        return CowFaultResult::Retry;
    };
    let pte3 = table3.get(vpn3);
    if !pte3.is_valid() || pte3.is_leaf() {
        return CowFaultResult::Retry;
    }

    let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
        return CowFaultResult::Retry;
    };
    let pte2 = table2.get(vpn2);
    if !pte2.is_valid() || pte2.is_leaf() {
        return CowFaultResult::Retry;
    }

    let table1_phys = pte2.ppn() << PAGE_SHIFT;
    let Some(table1) = PtTable::from_phys(table1_phys) else {
        return CowFaultResult::Retry;
    };

    let old_pte = table1.get(vpn1);
    if !old_pte.is_valid() {
        return CowFaultResult::Retry;
    }

    let old_bits = old_pte.bits();
    if old_bits & cow_flags::COW == 0 {
        // COW bit gone at re-check time: a sibling thread sharing this mm
        // broke the COW first (or the page was mprotected/remapped). The
        // winner's PTE (possibly a fresh private copy, RW) is already
        // installed for the whole mm — re-execute the store, do NOT kill.
        return CowFaultResult::Retry;
    }

    let old_ppn = old_pte.ppn();
    let old_page = page_desc(old_ppn as usize);

    let refcount = match old_page {
        Some(p) => p.refcount(),
        None => 1,
    };

    // If refcount <= 1, we're the only owner - just enable write.
    // EXCEPT a cache-backed leaf: the page cache holds the frame's base
    // reference for as long as the entry lives, so refcount 1 on a
    // PCACHE leaf means the MAPPING's reference is missing (a phantom
    // put consumed it) — enabling W in place would (a) let MAP_PRIVATE
    // stores land in the shared cache frame and (b) arm the unmap path
    // to zero-put the frame the cache still owns. Force the copy path;
    // the copy's put then just exposes the drift (pcachewedge lane).
    if refcount <= 1 && old_bits & cow_flags::PCACHE == 0 {
        let new_pte = PageTableEntry::from_bits(
            (old_bits & !cow_flags::COW) | PageTableEntry::W | PageTableEntry::P
        );

        // the page is exclusively owned now — clear the descriptor flag
        // too, or stats/invariants see "COW set with refcount 1" (R7-C9).
        if let Some(p) = old_page {
            p.clear_flag(crate::mm::page_desc::PageFlag::Cow);
        }

        table1.set(vpn1, new_pte);

        // SMP coherence: the fast-path PTE replacement (RO+COW → RW) must
        // be visible to EVERY CPU that may hold the old entry — the task
        // can migrate, and a remote stale entry turns the retry into a
        // permanent fault or serves stale page contents. Shoot the entry
        // down on the peers that ever loaded this mm (mask-filtered,
        // 2026-11-12; the remote handler takes no locks, so doing this
        // under PTE_MODIFY_LOCK cannot deadlock).
        crate::arch::ipi::flush_tlb_others_mm(mm.tlb_cpu_mask(), virt_addr, virt_addr + PAGE_SIZE);
        crate::arch::cpu::invlpg(virt_addr);

        return CowFaultResult::Resolved;
    }

    // NOTE: put_page() on the old page is deferred until AFTER the copy and
    // PTE update. Calling it earlier opens a race window: the child on
    // another CPU could see refcount drop to 1, re-enable W without
    // copying, then exec and free the page — all before this side finishes
    // copying from it.

    // Allocate new page and copy content. The page came from the
    // speculative pre-lock alloc (S7-oom01wedge): the allocator slowpath
    // must never run inside this PTE section. Sole consumer.
    let new_phys = match spec.0.take() {
        Some(p) => p,
        None => {
            return CowFaultResult::OutOfMemory;
        }
    };
    let new_ppn = new_phys >> PAGE_SHIFT;

    // Copy while old page is still pinned (refcount >= 2)
    super::unsafe_edges::copy_page(old_ppn << PAGE_SHIFT, new_phys);

    // Preserve V/U/G/A/D and the exec state (NX); add W; drop COW.
    let flags = (old_bits & (PageTableEntry::P | PageTableEntry::U | PageTableEntry::GLOBAL
        | PageTableEntry::ACCESSED | PageTableEntry::DIRTY | PageTableEntry::NX))
        | PageTableEntry::W;
    let new_pte = PageTableEntry::from_bits((new_ppn << PAGE_SHIFT) | flags);

    // Install new PTE before dropping our reference to the old page
    table1.set(vpn1, new_pte);

    // SMP coherence: this replacement (old frame → private copy) is exactly
    // the stale-entry hazard — without a shootdown, a CPU the task migrated
    // from keeps translating the VA onto the OLD frame, splitting the
    // task's memory view. Mask-filtered shootdown (2026-11-12): only the
    // CPUs that ever loaded this mm can hold the old entry.
    crate::arch::ipi::flush_tlb_others_mm(mm.tlb_cpu_mask(), virt_addr, virt_addr + PAGE_SIZE);
    crate::arch::cpu::invlpg(virt_addr);

    // Now safe to release our share of the old page.
    // Both refcount and mapcount must be released: the mapping no longer
    // points to the old shared page. Without dec_mapcount the count leaks
    // across COW cycles and eventually corrupts page reclaim / rmap
    // decisions.
    if let Some(p) = old_page {
        p.put_page_site(crate::debug::driftwatch::S_COW_X86);
        p.dec_mapcount();
    }

    // PCACHE old leaf (filemap_fault private mapping): the mapping moved to
    // the private copy — this mapping's cache pin goes with it. Same
    // put-after-descriptor-put ordering as unmap_pages.
    if old_bits & cow_flags::PCACHE != 0 {
        release_cache_mapping_pin(old_ppn as usize);
    }

    // Set up reverse mapping for the new COW page
    {
        use crate::mm::page_desc::PageFlag;
        let new_page = page_desc(new_ppn as usize);
        if let Some(np) = new_page {
            np.set_flag(PageFlag::Anonymous);
            // SwapBacked + LRU membership: the COW copy is an ordinary
            // anonymous page and must stay reclaimable (vmscan).
            np.set_flag(PageFlag::SwapBacked);
            np.set_index(virt_addr as usize / (PAGE_SIZE as usize));
            np.inc_mapcount();
        }
        // Multi-mapping bookkeeping + RSS: the copy is a new resident page
        // of the faulting address space (the old page remains resident only
        // for its other owners).
        if let Some(mm) = crate::sched::current().and_then(|t| t.address_space()) {
            if let Some(np) = new_page {
                crate::mm::rmap::page_record_mapping(
                    np,
                    mm as *const _ as usize,
                    virt_addr as usize,
                );
                crate::mm::lru::page_add_anon_lru(np);
            }
            mm.add_rss(1);
        }
    }

    CowFaultResult::Resolved
}

/// Check if page is a COW page
pub fn is_cow_page(root_ppn: u64, addr: VirtAddr) -> bool {
    let a = VirtAddr::new(addr.bits());
    let vpn4 = a.pgd_index() as usize;
    let vpn3 = a.pud_index() as usize;
    let vpn2 = a.pmd_index() as usize;
    let vpn1 = a.pte_index() as usize;

    let Some(root_table) = PtTable::from_phys(root_ppn << PAGE_SHIFT) else {
        return false;
    };
    let pte4 = root_table.get(vpn4);

    if !pte4.is_valid() {
        return false;
    }

    // Leaf levels: a leaf (2MB/1GB) is never a COW PTE (COW only exists
    // on 4KB user leaves; the identity/device windows map as leaves).
    let Some(table3) = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte3 = table3.get(vpn3);

    if !pte3.is_valid() || pte3.is_leaf() {
        return false;
    }

    let Some(table2) = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte2 = table2.get(vpn2);

    if !pte2.is_valid() || pte2.is_leaf() {
        return false;
    }

    let Some(table1) = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT) else {
        return false;
    };
    let pte1 = table1.get(vpn1);

    if !pte1.is_valid() {
        return false;
    }

    (pte1.bits() & cow_flags::COW) != 0
}

/// Check if page has required permissions: (read, write, exec, user)
pub fn check_pte_permissions(root_ppn: u64, addr: VirtAddr) -> Option<(bool, bool, bool, bool)> {
    let a = VirtAddr::new(addr.bits());
    let vpn4 = a.pgd_index() as usize;
    let vpn3 = a.pud_index() as usize;
    let vpn2 = a.pmd_index() as usize;
    let vpn1 = a.pte_index() as usize;

    let root_table = PtTable::from_phys(root_ppn << PAGE_SHIFT)?;
    let pte4 = root_table.get(vpn4);

    if !pte4.is_valid() {
        return None;
    }

    let table3 = PtTable::from_phys(pte4.ppn() << PAGE_SHIFT)?;
    let pte3 = table3.get(vpn3);

    if !pte3.is_valid() {
        return None;
    }
    // Superpage leaf (identity/device windows): report the LEAF's
    // permissions — following its PPN as a table pointer would read device
    // memory as PTEs.
    if pte3.is_leaf() {
        let bits = pte3.bits();
        return Some((
            (bits & PageTableEntry::P) != 0,
            (bits & PageTableEntry::W) != 0,
            (bits & PageTableEntry::NX) == 0,
            (bits & PageTableEntry::U) != 0,
        ));
    }

    let table2 = PtTable::from_phys(pte3.ppn() << PAGE_SHIFT)?;
    let pte2 = table2.get(vpn2);

    if !pte2.is_valid() {
        return None;
    }
    if pte2.is_leaf() {
        let bits = pte2.bits();
        return Some((
            (bits & PageTableEntry::P) != 0,
            (bits & PageTableEntry::W) != 0,
            (bits & PageTableEntry::NX) == 0,
            (bits & PageTableEntry::U) != 0,
        ));
    }

    let table1 = PtTable::from_phys(pte2.ppn() << PAGE_SHIFT)?;
    let pte1 = table1.get(vpn1);

    if !pte1.is_valid() {
        return None;
    }

    let bits = pte1.bits();
    let has_read = (bits & PageTableEntry::P) != 0;
    let has_write = (bits & PageTableEntry::W) != 0;
    let has_exec = (bits & PageTableEntry::NX) == 0;
    let is_user = (bits & PageTableEntry::U) != 0;

    Some((has_read, has_write, has_exec, is_user))
}

/// mprotect PTE rewrite for x86_64: set the protection bits of every leaf
/// PTE in [start_virt, start_virt + num_pages * PAGE_SIZE).
///
/// The shared syscall code previously carried an Sv39-shaped 3-level walk
/// (`vpn2/vpn1/vpn0`, `ppn << 10`): on the 4-level x86_64 table that
/// indexed the wrong tables, "rebuilt" entries with the riscv PTE layout,
/// and clobbered PMD link entries — while the real 4K leaf PTEs were left
/// untouched. Every mprotect silently no-opped on the leaves, so a
/// PROT_READ|PROT_WRITE JIT mapping later upgraded with
/// mprotect(PROT_READ|PROT_EXEC) stayed NX and the first jump into the
/// code died with `pagefault: Permission denied, rip == fault_addr`
/// (gnome-shell: SpiderMonkey/llvmpipe executable pages).
///
/// x86 encoding notes (vs the riscv64 twin):
/// - readable is implied by PRESENT; non-exec is the NX bit (bit 63), not
///   a missing X bit;
/// - PROT_NONE is expressed as P=0 plus an NX|U|A|D software marker:
///   non-zero (not a hole), bits 61/62 clear (not a swap/migration
///   entry) — any access faults and the VMA layer raises SIGSEGV. The
///   PPN is preserved so a later re-protect restores the same page
///   instead of the demand-fault path installing a fresh zero page over
///   live data;
/// - the COW software bit (bit 9) is preserved and W stays deferred to
///   the COW fault, matching the fork protocol (INV-COW-1).
///
/// Caller must hold PTE_MODIFY_LOCK; swap/migration entries and huge
/// leaves are left alone.
///
/// The walk is a chain of `mprotect_step` calls. A hoisted walk that
/// resolved the upper chain once per 2 MB block and kept its table
/// pointers across pages (gb-opt lane, 2026-11-15) measured 2.36 µs →
/// ~0.4 µs on the mm-probe D3 shape, but wedged the machine 4/4 boots
/// (soft lockup inside handle_timer_tick, "not servicing IPIs", garbage
/// pc) exactly at this section, while the per-page walk passed it: the
/// per-page walk read every level afresh and so never dereferenced a
/// table that a concurrent mutator had taken away. The steps below keep
/// that property and skip only what an absent upper level covers.
pub fn mprotect_pte_range(root_ppn: u64, start_virt: u64, num_pages: u64, prot: u32) {
    let mut i: u64 = 0;
    while i < num_pages {
        let va = start_virt.wrapping_add(i * PAGE_SIZE as u64);
        i += mprotect_step(root_ppn, va, prot).max(1);
    }
}

/// One step of `mprotect_pte_range` at `va`: the number of pages the
/// walk skips before it looks again. The step is one page after a leaf
/// was rewritten (or where a table could not be read, as the walk
/// always did), and the rest of an upper level's slot when that level
/// is absent: no table hangs below it, and the reference's
/// `change_protection` does not enter it either. mprotect of a range
/// that was never touched then costs what its present tables cost. The
/// per-page walk read four table entries per 4 KiB of the range: 214 ms
/// for 1 TB with the PTE lock held and interrupts off (measured with a
/// guest probe, 2026-12-19: a thread stack's reservation and every
/// protection change over a reserved arena pay it). The host kernel
/// reads 0.7 us for the same range; with the steps below this kernel
/// read 2.9 us.
///
/// Each step reads its upper levels afresh; no table pointer lives
/// from one step to the next. A step may run past the end of the
/// range, which ends the walk.
pub fn mprotect_step(root_ppn: u64, va: u64, prot: u32) -> u64 {
    let a = VirtAddr::new(va);

    // Base flag set for a present leaf. W adds RW; non-exec sets NX.
    // Readable needs no bit (P implies it); PROT_WRITE without
    // PROT_READ still gets P (W-requires-R fold, like the fault path).
    let mut base =
        PageTableEntry::P | PageTableEntry::U | PageTableEntry::A | PageTableEntry::D;
    if prot & 0x2 != 0 {
        base |= PageTableEntry::W;
    }
    if prot & 0x4 == 0 {
        base |= PageTableEntry::NX;
    }
    // PROT_NONE: drop PRESENT, keep the software marker bits.
    if prot & 0x7 == 0 {
        base &= !PageTableEntry::P;
    }

    // One slot of each upper level. A level that is absent covers the
    // rest of its slot with nothing: the first level's slot is what the
    // layout calls PGDIR_SIZE.

    // Read-only walk of the upper levels through the typed handle;
    // a guard miss is one page, as before.
    let Some(pml4) = PtTable::from_phys(root_ppn << PAGE_SHIFT) else {
        return 1;
    };
    let e4 = pml4.get(a.pgd_index() as usize);
    if !e4.is_valid() {
        return pages_to_slot_end(va, PGDIR_SIZE);
    }
    let Some(pud) = PtTable::from_phys(e4.phys_addr()) else {
        return 1;
    };
    let e3 = pud.get(a.pud_index() as usize);
    if !e3.is_valid() || e3.is_leaf() {
        // 1GB leaves never cover mprotect'able user 4K pages.
        return pages_to_slot_end(va, PUD_SIZE);
    }
    let Some(pmd) = PtTable::from_phys(e3.phys_addr()) else {
        return 1;
    };
    let e2 = pmd.get(a.pmd_index() as usize);
    if !e2.is_valid() || e2.is_leaf() {
        // 2MB leaves: kernel/device windows only.
        return pages_to_slot_end(va, PMD_SIZE);
    }
    let Some(pt) = PtTable::from_phys(e2.phys_addr()) else {
        return 1;
    };
    let e1 = pt.get(a.pte_index() as usize);
    let raw = e1.bits();
    // Not populated at all, or a swap/migration entry (P=0 with the
    // signature bits) — the latter must survive for swap-in.
    if raw == 0
        || crate::mm::swap::is_swap_entry(raw)
        || crate::mm::swap::is_migration_entry(raw)
    {
        return 1;
    }
    // A P=0 non-swap leaf is our own PROT_NONE marker: still rewrite
    // (restoring P) while preserving its PPN.

    let cow_bit = raw & cow_flags::COW;
    // PCACHE/PCACHE_SHARED/PCACHE_RO are mapping-ownership bits (this
    // PTE owns a page-cache pin — or, for PCACHE_RO, holds the
    // mapcount-only read-only alias), not protection bits — they must
    // survive protection rewrites exactly like the COW bit, or a later
    // unmap/COW would leak the pin (frame unevictable forever).
    let pcache_bit =
        raw & (cow_flags::PCACHE | cow_flags::PCACHE_SHARED | cow_flags::PCACHE_RO);
    let mut new_bits = (raw & PageTableEntry::PHYS_MASK_PUBLIC) | base;
    if cow_bit != 0 {
        new_bits |= cow_bit;
        new_bits &= !PageTableEntry::W; // W deferred to the COW fault
    }
    if pcache_bit != 0 {
        new_bits |= pcache_bit;
        if pcache_bit & (cow_flags::PCACHE_SHARED | cow_flags::PCACHE_RO) != 0 {
            // SHARED cache leaf (session 25): W is granted IN PLACE —
            // stores must land in the cache frame (every mapper + the
            // writeback path observe them). A COW copy here would fork
            // a private frame and silently detach this mapping from
            // the file's shared state. An upgrade that GRANTS W is a
            // W-install (the leaf faulted under an RO VMA): mark the
            // cache page dirty (conservative v1) so a later msync/fsync
            // persists stores made through it — fault-path installs
            // only mark dirty for leaves that faulted under a W VMA.
            if new_bits & PageTableEntry::W != 0 && raw & PageTableEntry::W == 0 {
                crate::fs::page_cache::get_page_cache()
                    .mark_dirty_pfn(e1.ppn() as usize);
            }
        } else {
            // A (private) cache-backed leaf NEVER gets W in place: the
            // frame is shared with the page cache (and possibly other
            // mappers). A W-upgrade on a leaf that faulted under a
            // read-only VMA (no COW bit yet) must divert the first
            // write through COW like every other private file page
            // (Linux writenotify).
            if new_bits & PageTableEntry::W != 0 {
                new_bits |= cow_flags::COW;
                new_bits &= !PageTableEntry::W;
            }
        }
    }
    pt.set(a.pte_index() as usize, PageTableEntry::from_bits(new_bits));

    // Invalidates the TLB entry for the rewritten leaf so the next
    // access observes the new permissions.
    crate::arch::cpu::invlpg(va);
    1
}

/// Pages from `va` up to the end of the slot of `slot` bytes that holds
/// it (one page at least).
fn pages_to_slot_end(va: u64, slot: u64) -> u64 {
    let next = (va + slot) & !(slot - 1);
    ((next - va) / PAGE_SIZE as u64).max(1)
}

// Repatriated from the arch unsafe floor (unsafe-home2): these MmStruct
// methods verified fully safe (their pre-collection home was this file;
// INV-ARCH-MM-OPS notes carried with the verbatim bodies).
impl MmStruct {
            // INV-ARCH-MM-OPS-27 (collected 2026-11-27 from x86_64/mm/mm_ops.rs): verbatim body; callers use the safe
            // wrapper at the original path — obligations unchanged.

                /// Unmap physical pages in specified range
                ///
                /// Reference-parity fast path (mmprof attribution, lb332/333): the old
                /// body ran a full PageTableWalker::walk PER PAGE — four dependent
                /// memory references per 4KB — measuring 23us per 1MB chunk under the
                /// OH FFRT arena churn (fixed_cold 24us / fixed_hot 64us vs the
                /// reference kernel's 1.2/3.4us, pbench P8). The reference walks the
                /// leaf table directly: resolve the upper chain ONCE per 2MB block,
                /// then iterate the 512 leaf PTEs. An absent entry of the first or
                /// the second level is stepped over by its whole slot (512 GB, 1 GB),
                /// the reference's pgd_addr_end/pud_addr_end nesting. Per-page semantics are bit-exact
                /// with the old body (same swap/kernel-window/foreign-frame/rmap/
                /// refcount/clear discipline); exotic shapes (an upper-level leaf in
                /// the user range) fall back to the per-page walk.
                pub(crate) fn unmap_pages(
                    &self,
                    start: PageVirtAddr,
                    size: usize,
                    defer_tlb_flush: bool,
                    free_emptied_tables: bool,
                ) -> Result<(), MapError>  {

                    // Serialize against fork's table walk and COW faults (this mm's
                    // PTE section, INV-LOCK-7).
                    let mp = crate::debug::mmprof::on();
                    let mp_tw = if mp { crate::debug::mmprof::now() } else { 0 };
                    let _pte_guard = pte_lock_for(self).lock();
                    let mut addr = start.as_usize();
                    let end = addr.saturating_add(size);

                    // Root guard (same shape as PageTableWalker::walk): a freed-mm
                    // root fed a garbage PPN used to die in phys_to_virt overflow.
                    {
                        let root_pa = self.pgd << PAGE_SHIFT;
                        if crate::mm::page_desc::descs_published()
                            && root_pa != 0
                            && !crate::mm::phys_valid(root_pa as usize)
                        {
                            return Ok(());
                        }
                    }
                    let Some(root_table) = PtTable::from_phys(self.pgd << PAGE_SHIFT) else {
                        return Ok(());
                    };

                    // PCACHE pin-release batching (perf-gap-hunt 2026-11-04): the
                    // per-page release_cache_mapping_pin cost a hash probe + claim +
                    // inode lock + BTreeMap get PER PAGE (~40ns — the dominant cost
                    // of tearing down fault-around windows). Consecutive PCACHE
                    // leaves of one inode accumulate their cache indices here and
                    // flush through ONE put_range_by_key per (inode-change | 64
                    // pages | end). Ordering discipline unchanged: each page's
                    // descriptor put_page still happens BEFORE the flush that
                    // releases its pin ("the pin's release may free an invalidated
                    // frame — every reference must be gone by then": later is
                    // stricter than per-page, never earlier).
                    const PIN_BATCH: usize = 64;
                    let mut pin_key: u64 = u64::MAX;
                    let mut pin_batch: [u64; PIN_BATCH] = [0; PIN_BATCH];
                    let mut pin_n: usize = 0usize;
                    let mut rss_delta: u64 = 0u64;
                    macro_rules! flush_pin_batch {
                        () => {
                            if pin_n > 0 {
                                crate::fs::page_cache::get_page_cache()
                                    .put_range_by_key(pin_key, &pin_batch[..pin_n]);
                                pin_n = 0;
                            }
                        };
                    }

                    while addr < end {
                        let a = VirtAddr::new(addr as u64);
                        let pmd_base = addr & !(PMD_SIZE as usize - 1);
                        let pmd_end = pmd_base + PMD_SIZE as usize;
                        let block_end = end.min(pmd_end);
                        // Where the walk goes on when the entry of the
                        // first or the second level is absent or
                        // unusable: the end of that level's slot, as the
                        // reference's unmap_page_range nests
                        // pgd_addr_end/pud_addr_end/pmd_addr_end. Nothing
                        // hangs below such an entry, so the rest of its
                        // slot is one step, and a range that was never
                        // touched costs what its present tables cost
                        // (instead of three reads per 2 MB of it).
                        let pgd_end = end.min((addr & !(PGDIR_SIZE as usize - 1)) + PGDIR_SIZE as usize);
                        let pud_end = end.min((addr & !(PUD_SIZE as usize - 1)) + PUD_SIZE as usize);

                        let pte4 = root_table.get(a.pgd_index() as usize);
                        if !pte4.is_valid() {
                            addr = pgd_end;
                            continue;
                        }
                        if pte4.is_leaf() {
                            // 1GB leaf at PML4/PUD level: unreachable for user VAs in
                            // practice; keep the old per-page behavior exactly.
                            self.unmap_pages_slow(addr, block_end);
                            addr = block_end;
                            continue;
                        }
                        {
                            let pa = pte4.phys_addr();
                            if crate::mm::page_desc::descs_published()
                                && pa != 0
                                && !crate::mm::phys_valid(pa as usize)
                            {
                                // Stale intermediate (freed/recycled table): the old
                                // walk bailed None and the read_pte_raw tail did
                                // nothing for a non-swap raw — skip the slot.
                                addr = pgd_end;
                                continue;
                            }
                        }
                        let Some(table3) = PtTable::from_phys(pte4.phys_addr()) else {
                            addr = pgd_end;
                            continue;
                        };
                        let pte3 = table3.get(a.pud_index() as usize);
                        if !pte3.is_valid() {
                            addr = pud_end;
                            continue;
                        }
                        if pte3.is_leaf() {
                            if pte3.bits() & PageTableEntry::U == 0 {
                                // Kernel identity/device window leaf: the old body
                                // skipped these via the U-bit check, one page at a
                                // time; skipping the block is the same outcome.
                                addr = pmd_end;
                                continue;
                            }
                            self.unmap_pages_slow(addr, block_end);
                            addr = block_end;
                            continue;
                        }
                        {
                            let pa = pte3.phys_addr();
                            if crate::mm::page_desc::descs_published()
                                && pa != 0
                                && !crate::mm::phys_valid(pa as usize)
                            {
                                addr = pud_end;
                                continue;
                            }
                        }
                        let Some(table2) = PtTable::from_phys(pte3.phys_addr()) else {
                            addr = pud_end;
                            continue;
                        };
                        let pte2 = table2.get(a.pmd_index() as usize);
                        if !pte2.is_valid() {
                            addr = pmd_end;
                            continue;
                        }
                        if pte2.is_leaf() {
                            if pte2.bits() & PageTableEntry::U == 0 {
                                addr = pmd_end;
                                continue;
                            }
                            // A USER 2MB leaf covers the whole block; keep the old
                            // per-page behavior exactly (fallback).
                            self.unmap_pages_slow(addr, block_end);
                            addr = block_end;
                            continue;
                        }
                        {
                            let pa = pte2.phys_addr();
                            if crate::mm::page_desc::descs_published()
                                && pa != 0
                                && !crate::mm::phys_valid(pa as usize)
                            {
                                addr = pmd_end;
                                continue;
                            }
                        }
                        let Some(table1) = PtTable::from_phys(pte2.phys_addr()) else {
                            addr = pmd_end;
                            continue;
                        };

                        // Leaf-table iteration: identical per-page semantics to the
                        // old walk()-based body.
                        let mut va = addr;
                        while va < block_end {
                            let idx = (((va as u64) >> PAGE_SHIFT) & 0x1ff) as usize;
                            let raw = table1.get_raw(idx);
                            if raw == 0 {
                                va += PAGE_SIZE_USIZE;
                                continue;
                            }
                            if mp {
                                crate::debug::mmprof::bump(crate::debug::mmprof::S_UNPAGES, 1);
                            }
                            if raw & PageTableEntry::P == 0 {
                                // Swap entry (P=0 leaf): free the swap slot and clear
                                // the PTE (the old read_pte_raw tail). A non-swap P=0
                                // leaf (PROT_NONE marker / migration entry) is left
                                // alone, exactly like the old body.
                                if crate::mm::swap::is_swap_entry(raw) {
                                    crate::mm::swap::swap_free_slot(
                                        crate::mm::swap::swap_entry_type(raw),
                                        crate::mm::swap::swap_entry_offset(raw),
                                    );
                                    Self::unmap_clear_leaf(table1, idx, va);
                                }
                                va += PAGE_SIZE_USIZE;
                                continue;
                            }
                            // E8-MM: a valid leaf WITHOUT the U bit is a KERNEL
                            // translation the user VA range overlaps (identity device
                            // windows cloned into every root). Not this mm's page.
                            if raw & PageTableEntry::U == 0 {
                                va += PAGE_SIZE_USIZE;
                                continue;
                            }
                            let ppn_val = (raw & PageTableEntry::PHYS_MASK_PUBLIC) >> PAGE_SHIFT;
                            // Foreign frame (kernel-heap GEM/fb backing): not this
                            // mm's to put/free — clear the PTE only.
                            if crate::mm::page_alloc::is_foreign_user_frame(
                                (ppn_val as usize) << PAGE_SHIFT,
                            ) {
                                 Self::unmap_clear_leaf(table1, idx, va) ;
                                va += PAGE_SIZE_USIZE;
                                continue;
                            }
                            // Remove reverse mapping before clearing PTE, then drop
                            // this mapping's reference; the last reference frees the
                            // page.
                            use crate::mm::page_desc::page_desc;
                            let leaf_is_pcache = raw & cow_flags::PCACHE != 0;
                            // RO alias (PCACHE_RO): the leaf owns NEITHER a descriptor
                            // reference NOR a cache pin — only the mapcount. The
                            // mapcount drop (page_remove_rmap above) is its whole
                            // teardown.
                            let leaf_is_ro = raw & cow_flags::PCACHE_RO != 0;
                            if let Some(page) = page_desc(ppn_val as usize) {
                                // Multi-mapping bookkeeping: drop this (mm, vpn) from
                                // the page's alternate rmap slots. PCACHE leaves never
                                // record an rmap (the frame's mapping/index keys
                                // belong to the page cache) — the alt-slot scan is a
                                // guaranteed no-op for them, so skip it (perf-gap-hunt:
                                // it costs a scan per page in fault-around teardown).
                                if !leaf_is_pcache {
                                    page.rmap_alt_remove(
                                        self as *const _ as usize,
                                        va / PAGE_SIZE_USIZE,
                                    );
                                }
                                if page.is_mapped() {
                                    crate::mm::rmap::page_remove_rmap(page);
                                }
                                if !leaf_is_ro {
                                    let new_ref =
                                        page.put_page_site(crate::debug::driftwatch::S_UNMAP_X86);
                                    if new_ref == 0 {
                                        // Cache-backed leaf: the frame still belongs to
                                        // the page cache — a zero put here is a phantom
                                        // put; leaking beats wiring the live cache frame
                                        // into the zone (pcachewedge lane; see
                                        // pcache_leaf_phantom_zero_put).
                                        if leaf_is_pcache {
                                            crate::mm::page_alloc::pcache_leaf_phantom_zero_put(
                                                (ppn_val as usize) << PAGE_SHIFT,
                                                "unmap-fast",
                                            );
                                        } else {
                                            crate::mm::page_alloc::free_pages(
                                                (ppn_val as usize) << PAGE_SHIFT, 0,
                                            );
                                        }
                                    }
                                    // PCACHE mapping (filemap_fault): drop this mapping's
                                    // page-cache pin AFTER the descriptor put (see
                                    // release_cache_mapping_pin). Order matters: the pin's
                                    // release may free an invalidated frame — every
                                    // reference must be gone by then. Consecutive leaves
                                    // of one inode BATCH through put_range_by_key (one
                                    // claim + lock per 64 pages; per-page release only on
                                    // key change / batch full / end).
                                    if leaf_is_pcache {
                                        let key = page.mapping() as u64;
                                        let index = page.index() as u64;
                                        if pin_n == PIN_BATCH || (pin_n > 0 && key != pin_key) {
                                            flush_pin_batch!();
                                            pin_key = key;
                                        }
                                        pin_batch[pin_n] = index;
                                        pin_n += 1;
                                    }
                                }
                            }
                             Self::unmap_clear_leaf(table1, idx, va) ;
                            // RSS accounting: one resident page leaves this address
                            // space (accumulated; one atomic for the whole range —
                            // perf-gap-hunt: the per-page fetch_add showed up in
                            // fault-around window teardown).
                            rss_delta += 1;
                            va += PAGE_SIZE_USIZE;
                        }

                        // (fork-frag lane) EMPTIED-TABLE FREE — the fragmentation
                        // source fix. munmap historically left emptied leaf tables
                        // linked (36 tables vs 61 present PTEs in the pbench p4
                        // parent); every later fork allocated a child frame per
                        // table and every teardown walked them all. When this pass
                        // just finished a table's LAST block, the table's PTEs are
                        // as final as this syscall makes them: scan the whole 512
                        // entries; all-zero (no mappings, no swap slots, no
                        // PROT_NONE markers, no kernel device-window leaves) means
                        // the frame is dead weight — unlink the PMD entry and
                        // defer-free the frame behind the TLB-flush epoch
                        // (mmu_init::pt_free_emptied_table owns the protocol).
                        // `free_emptied_tables` is set by munmap only — madvise
                        // (MADV_DONTNEED) zaps keep tables under live VMAs.
                        if free_emptied_tables && block_end == pmd_end && table1.all_zero() {
                            crate::arch::x86_64::mm::mmu_init::pt_free_emptied_table(
                                table2,
                                a.pmd_index() as usize,
                                pte2.phys_addr(),
                                self.tlb_cpu_mask(),
                            );
                        }
                        addr = block_end;
                    }

                    // Release the tail of the pin batch.
                    if pin_n > 0 {
                        crate::fs::page_cache::get_page_cache()
                            .put_range_by_key(pin_key, &pin_batch[..pin_n]);
                    }
                    if rss_delta > 0 {
                        self.sub_rss(rss_delta);
                    }
                    // hp89 hunt: record this PTE-clearing pass for post-hoc #GP
                    // attribution (mm/unwatch — no printk on the record path).
                    crate::mm::unwatch::note(
                        crate::mm::unwatch::KIND_UNMAP_PAGES,
                        start.as_usize() as u64,
                        end as u64,
                        rss_delta,
                    );

                    if mp {
                        crate::debug::mmprof::add(crate::debug::mmprof::MU_WALK, mp_tw);
                    }
                    let mp_tt = if mp { crate::debug::mmprof::now() } else { 0 };
                    if !defer_tlb_flush {
                        crate::arch::ipi::flush_tlb_others_mm(
                            self.tlb_cpu_mask(),
                            start.as_usize() as u64,
                            end as u64,
                        );
                        // Full TLB flush (CR3 reload); required after clearing PTEs so
                        // subsequent accesses use the updated page table.
                        crate::arch::mm::asid::flush_tlb_all();
                    }
                    if mp {
                        crate::debug::mmprof::add(crate::debug::mmprof::MU_TLB, mp_tt);
                    }

                    Ok(())
                }


            // INV-ARCH-MM-OPS-26 (collected 2026-11-27 from x86_64/mm/mm_ops.rs): verbatim body; callers use the safe
            // wrapper at the original path — obligations unchanged.

                /// Copy address space using Copy-on-Write mechanism
                pub fn fork(&self) -> Result<MmStruct, MapError>  {

                    // R-WRITESTORM-3 (fork/VMA atomicity), phase-2 shape: SNAPSHOT
                    // FIRST. The original protocol held ONE vma_read guard across the
                    // cow_exempt scan, the COW page-table copy, AND the VMA snapshot so
                    // the child could never pair OLD PTEs with NEW (mprotect-upgraded)
                    // VMA flags — the SIGSEGV/EACCES "Permission denied" family. But a
                    // vma_read guard is preempt-disabling, so that shape also pinned the
                    // whole (multi-second, large-mm) COW walk to one CPU — the launcher
                    // line's structural wall (session-G sc62/64 strand monsters).
                    //
                    // Snapshot-first keeps the consistency and drops the long hold:
                    // exempt scan AND VMA snapshot come from the SAME read-guard era,
                    // so the child pairs PTEs and VMAs of one coherent pre-fork
                    // generation. The walk then runs with NO vma lock and only
                    // per-leaf-table PTE-lock chunks (see copy_page_table_cow); a
                    // concurrent mprotect/munmap/mmap on the parent interleaves at
                    // per-PTE granularity and simply stays out of the child's
                    // snapshot — the race-equivalent outcome POSIX already assigns to
                    // mm writers concurrent with fork.
                    // forkprof (cmdline forkprof=1): phase split of the mm fork —
                    // snapshot / COW walk / VMA replay. One relaxed load when off.
                    let fp = crate::debug::forkprof::on();
                    let fp_t_snap = if fp { crate::debug::forkprof::now() } else { 0 };
                    let (cow_exempt, vma_snapshot, vma_ranges): (Vec<(u64, u64)>, Vec<Vma>, Vec<(u64, u64)>) = {
                        let parent_vma_guard = self.vma_read();

                        // COW-exempt VMA regions (MAP_SHARED / device mappings). fork's COW
                        // walk historically write-protected EVERY user-writable PTE — in
                        // the PARENT too. A MAP_SHARED mapping then COW-faulted on the
                        // first post-fork store: the fault handler allocated a private
                        // copy and every subsequent store landed there, never in the
                        // shared backing (the fbterm framebuffer-freeze root cause on
                        // riscv64). Shared and device VMAs must be inherited as-is:
                        // bump the refcount, keep the write permission.
                        let exempt: Vec<(u64, u64)> = parent_vma_guard
                            .iter()
                            .filter(|vma| {
                                vma.flags().contains(crate::mm::vma::VmaFlags::SHARED)
                                    || vma.vma_type() == crate::mm::vma::VmaType::Device
                            })
                            .map(|vma| (vma.start().0 as u64, vma.end().0 as u64))
                            .collect();

                        // Snapshot VMA data under the SAME parent read-guard (R-WRITESTORM-3
                        // consistency era — see the comment above). Whole records: the
                        // child is built from them as-is (Vma is Copy), so `vm_ops` and
                        // its private word — the mapping's reference on a driver's
                        // object — cross with the rest (INV-VMA-5).
                        let snapshot: Vec<Vma> = parent_vma_guard.iter().copied().collect();

                        // (sysmm-2x lane) Full VMA range list, same guard, same era:
                        // bounds the COW walk's leaf-table scans (see
                        // copy_page_table_cow). VMA iteration is sorted and disjoint.
                        let ranges: Vec<(u64, u64)> = parent_vma_guard
                            .iter()
                            .map(|vma| (vma.start().0 as u64, vma.end().0 as u64))
                            .collect();

                        (exempt, snapshot, ranges)
                    };
                    if fp {
                        crate::debug::forkprof::add(crate::debug::forkprof::P_MM_SNAPSHOT, fp_t_snap);
                        crate::debug::forkprof::bump(
                            crate::debug::forkprof::S_FORKS_VMASES,
                            vma_snapshot.len() as u64,
                        );
                    }

                    // SAFETY: self.pgd is a valid root PPN for the current address space. The caller
                    // (fork) guarantees the parent address space is fully initialized and consistent.
                    // The walk takes the PARENT's per-mm PTE section internally per leaf
                    // table and may cond_resched between chunks (launcher wall fix — see
                    // the function's own comment for the exclusion argument).
                    let fp_t_cow = if fp { crate::debug::forkprof::now() } else { 0 };
                    let mut partial = None;
                    let new_root_ppn = match copy_page_table_cow(self, &cow_exempt, &vma_ranges, &mut partial) {
                        Some(root) => root,
                        None => {
                            // The copy stopped part-way: release the part of
                            // the child's tree it had built. No lock is held
                            // here (the walk takes its per-leaf sections
                            // internally), and the parent keeps the pages it
                            // had downgraded to read-only + COW: they are its
                            // own again, and the next write takes the COW
                            // fault that reuses them.
                            if let Some(root) = partial {
                                crate::mm::mm_struct::release_partial_fork_tree(root);
                            }
                            return Err(MapError::OutOfMemory);
                        }
                    };
                    if fp {
                        crate::debug::forkprof::add(crate::debug::forkprof::P_MM_COW, fp_t_cow);
                    }

                    // new_root_ppn was just returned from copy_page_table_cow, so it
                    // points to a valid, freshly allocated root page table. space_type
                    // and brk are valid by construction from the current address space.
                    // (new_shared still carries the mm-tree's root contract — the
                    // mm/ lane owns its conversion.)
                    let new_space = 
                        MmStruct::new_shared(new_root_ppn, self.space_type(), self.brk())
                    ;

                    {
                        // Everything after this point only touches the CHILD's manager
                        // (the snapshot was taken before the walk — no parent lock held).
                        let fp_t_replay = if fp { crate::debug::forkprof::now() } else { 0 };
                        if !vma_snapshot.is_empty() {
                            let mut new_vma_mgr = new_space.vma_write();
                            for parent_vma in vma_snapshot {
                                let start = parent_vma.start();
                                let vma_type = parent_vma.vma_type();
                                let file_fd = parent_vma.file_fd();
                                // The child's record IS the parent's record (the
                                // Vma::slice rule: never rebuilt field by field —
                                // `vm_ops` and its private word ride along). Only
                                // the origin stamp changes: inherit the parent's
                                // stamp and add the FORKED modifier (adjudication:
                                // "mprotect+FORK" = an mprotect established the
                                // shape pre-fork).
                                let mut new_vma = parent_vma;
                                let mut o = parent_vma.origin();
                                o.mark_forked();
                                new_vma.set_origin(o);
                                // Clone the parent's pinned vm_file so the child's
                                // demand faults read the file even after fd close.
                                if vma_type == crate::mm::vma::VmaType::FileBacked {
                                    if let Some(f) = self.get_vma_file(start.as_usize()) {
                                        new_space.pin_vma_file(start.as_usize(), f);
                                    }
                                }
                                // Increment nattch for shared memory attachments inherited by child
                                if vma_type == crate::mm::vma::VmaType::SharedMemory && file_fd >= 0 {
                                    crate::ipc::sysv_shm::shm_attach_vma(file_fd);
                                }
                                // Fork copy: the child's mapping carries the same
                                // virtual size as the parent's (the reference kernel
                                // copies mm->total_vm with the VMA set). Charge the
                                // copied VMA's own pages; the merge the manager may
                                // perform keeps the neighbour's charge intact.
                                let copied_pages = new_vma.page_count() as u64;
                                let _ = new_vma_mgr.add(new_vma);
                                new_space.add_total_vm(copied_pages);
                            }
                        }
                        if fp {
                            crate::debug::forkprof::add(crate::debug::forkprof::P_MM_REPLAY, fp_t_replay);
                        }
                    }

                    new_space.set_start_code(self.start_code());
                    new_space.set_end_code(self.end_code());
                    new_space.set_start_data(self.start_data());
                    new_space.set_end_data(self.end_data());
                    new_space.set_start_stack(self.start_stack());
                    new_space.set_arg_start(self.arg_start());
                    new_space.set_arg_end(self.arg_end());
                    new_space.set_env_start(self.env_start());
                    new_space.set_env_end(self.env_end());
                    // Linux dup_mm copies mm->saved_auxv: a forked child that later
                    // crashes dumps the auxv of the exec that built its image.
                    {
                        let auxv = self.saved_auxv();
                        if !auxv.is_empty() {
                            new_space.set_saved_auxv(&auxv);
                        }
                    }

                    // RSS: the child's page tables map (COW-shared) every page the
                    // parent had resident — inherit the count so OOM badness sees
                    // forked hogs, not zero-rss newborns.
                    new_space.add_rss(self.rss());

                    Ok(new_space)
                }
}
