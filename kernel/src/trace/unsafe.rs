//! The trace subsystem's ONE audited unsafe file (mainline minimal-first
//! consolidation, 2026-11-27): the Send/Sync commitments, the ring's
//! slot-protocol edges and the ring-storage allocator edges live here;
//! mod.rs and files.rs are `#![forbid(unsafe_code)]` safe code over
//! them.

use core::alloc::Layout;
use core::sync::atomic::Ordering;

use super::TraceEvent;
use super::TraceRecord;
use super::TraceRing;

// SAFETY: the event table is read-only after boot except for the
// per-event `enabled` flag, which is an atomic.
unsafe impl Send for TraceEvent {}
unsafe impl Sync for TraceEvent {}

// SAFETY: the ring's mutable state is behind atomics; the slot array's
// interior mutability is behind the slot protocol (INV-TRACERING-1/2).
unsafe impl Send for TraceRing {}
unsafe impl Sync for TraceRing {}

impl TraceRing {

    /// Shared slot view (INV-TRACERING-1): a reader may trust the slot
    /// only for slots below the published `count` — the same contract
    /// printk's RecordsArray documents for its ring.
    ///
    /// INV-TRACERING-2: `buf`/`idx` come from a gen-validated pair
    /// (push) or a stable same-capacity read pass (collect/stats/
    /// snapshot save) — idx < the buffer's allocated capacity.
    #[inline]
    pub(super) fn slot(&self, buf: *mut TraceRecord, idx: usize) -> &TraceRecord {
        // SAFETY: INV-TRACERING-1/2 — idx < capacity == the allocation
        // length of buf (the callers' modulo keeps it in range); buf is
        // the live or gen-validated slot storage, machine-lifetime
        // against this read (resize frees a retired buffer only two
        // transitions later — the one-deep grace, struct doc).
        unsafe { &*buf.add(idx) }
    }

    /// Exclusive slot view for the writer that owns the slot between
    /// the head hand-out and the count publication (INV-TRACERING-1),
    /// with the buffer proven live by the gen validation (INV-
    /// TRACERING-2).
    #[inline]
    pub(super) fn slot_mut(&self, buf: *mut TraceRecord, idx: usize) -> &mut TraceRecord {
        // SAFETY: INV-TRACERING-1/2 — the head counter hands out distinct
        // slots to concurrent writers; the gen validation proved buf is
        // the live buffer and idx < its capacity; the record is written
        // before the count is published. A reader may race with the
        // write and observe a torn record — the documented
        // debug-facility trade.
        unsafe { &mut *buf.add(idx) }
    }
}

/// Allocate `n` zeroed record slots (INV-TRACERING-ALLOC: `n` is the
/// clamp-validated buffer_size_kb request; zeroed so unwritten slots
/// read defined bytes like the former .bss array did). Null = the
/// allocation failed (the caller keeps the old buffer).
pub(super) fn alloc_slots(n: usize) -> *mut TraceRecord {
    if n == 0 {
        return core::ptr::null_mut();
    }
    let layout = Layout::array::<TraceRecord>(n).unwrap_or_else(|_| Layout::new::<u8>());
    if layout.size() == 0 {
        return core::ptr::null_mut();
    }
    // SAFETY: INV-TRACERING-ALLOC — a validated record count; the
    // layout matches the element type; the result is zeroed and only
    // handed out through the ring's records pointer.
    unsafe { alloc::alloc::alloc_zeroed(layout) as *mut TraceRecord }
}

/// Free a storage returned by [`alloc_slots`] (INV-TRACERING-ALLOC:
/// `n` is the SAME count the allocation used — the ring keeps
/// retired_len for exactly this pairing; the buffer is freed only from
/// resize/init, two transitions after its last writer could hold it).
pub(super) fn free_slots(buf: *mut TraceRecord, n: usize) {
    if buf.is_null() || n == 0 {
        return;
    }
    let layout = Layout::array::<TraceRecord>(n).unwrap_or_else(|_| Layout::new::<u8>());
    // SAFETY: INV-TRACERING-ALLOC — the pointer is the untouched result
    // of alloc_slots with the same layout; retired readers were
    // excluded by the one-deep grace window.
    unsafe { alloc::alloc::dealloc(buf as *mut u8, layout) }
}

// ============================================================================
// ACTIVE instrumentation edges (debug-active feature) — the kprobe /
// ftrace breakpoint-step-rearm engine's audited unsafe floor.
// ============================================================================

/// Re-exports (the trace modules call these as `edges::text_poke` etc.).
#[cfg(feature = "debug-active")]
pub(crate) use poke::{text_poke, text_read};

/// The text-poke alias: ONE fixmap slot per arch, only dereferenced
/// under trace::kprobe::POKE_LOCK (INV-KPROBE-POKE: every poke maps +
/// flushes before the write and unmaps + flushes after, so the alias
/// never survives the lock and no cross-CPU TLB coherence exists).
#[cfg(feature = "debug-active")]
pub(crate) mod poke {
    #[cfg(target_arch = "x86_64")]
    use crate::arch::x86_64::mm::fixmap::{clear_fixmap, fix_to_virt, FixedAddress};
    #[cfg(target_arch = "x86_64")]
    use crate::arch::x86_64::mm::pagetable::PageTableEntry;
    #[cfg(target_arch = "riscv64")]
    use crate::arch::riscv64::mm::fixmap::{clear_fixmap, set_fixmap, FixedAddress};

    /// The dedicated poke slot (x86: the DynamicBase slot; riscv: the
    /// first post-permanent slot).
    #[cfg(target_arch = "x86_64")]
    const SLOT: FixedAddress = FixedAddress::DynamicBase;
    #[cfg(target_arch = "riscv64")]
    const SLOT: crate::arch::riscv64::mm::fixmap::FixedAddress =
        crate::arch::riscv64::mm::fixmap::FixedAddress::EndOfPermanentFixed;

    /// Write `bytes` over the kernel text at `addr` (same length).
    /// False = the poke failed (mapping error) — callers must treat
    /// the text as UNCHANGED.
    pub fn text_poke(addr: u64, bytes: &[u8]) -> bool {
        if bytes.is_empty() {
            return true;
        }
        // Page-crossing pokes would need two alias windows — the
        // engines never patch across a page (1-4 byte patches at
        // function entries).
        let base = addr & !0xfff;
        if addr + bytes.len() as u64 > base + 0x1000 {
            return false;
        }
        let phys = virt_to_phys_of(addr);
        if phys == 0 {
            return false;
        }
        #[cfg(target_arch = "x86_64")]
        {
            // NO-FLUSH map + INVLPG only: the alias VA is dereferenced
            // exclusively by THIS cpu under POKE_LOCK (INV-KPROBE-POKE),
            // so a page-flush-class global flush per poke would pay a
            // full TLB invalidation twice per traced call — the armed
            // bench measured ~16us/call with the flushing set_fixmap;
            // noflush+invlpg is the whole poke.
            crate::arch::x86_64::mm::mmu_init::map_kernel_page_noflush(
                fix_to_virt(SLOT as usize) as u64,
                phys,
                PageTableEntry::P | PageTableEntry::RW | PageTableEntry::ACCESSED
                    | PageTableEntry::DIRTY | PageTableEntry::NX,
            );
            let va = fix_to_virt(SLOT as usize) as u64 + (addr - base);
            // SAFETY: INV-KPROBE-POKE — the alias is valid and
            // exclusively ours under POKE_LOCK; the write covers
            // bytes.len() bytes of kernel text.
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), va as *mut u8, bytes.len());
            }
            crate::arch::cpu::invlpg(va);
            clear_fixmap(SLOT);
            crate::arch::cpu::invlpg(fix_to_virt(SLOT as usize) as u64);
        }
        #[cfg(target_arch = "riscv64")]
        {
            use crate::arch::riscv64::mm::pagetable as rvpte;
            set_fixmap(
                SLOT,
                phys as usize,
                rvpte::PageTableEntry::V | rvpte::PageTableEntry::R
                    | rvpte::PageTableEntry::W | rvpte::PageTableEntry::A
                    | rvpte::PageTableEntry::D,
            );
            let va = crate::arch::riscv64::mm::fixmap::fix_to_virt(SLOT as usize) as u64
                + (addr - base);
            // SAFETY: INV-KPROBE-POKE (see above).
            unsafe {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), va as *mut u8, bytes.len());
            }
            // Local sfence.vma covers the alias VA.
            crate::arch::riscv64::mm::asid::flush_tlb_page(va as usize, 0);
            clear_fixmap(SLOT);
            crate::arch::riscv64::mm::asid::flush_tlb_page(
                crate::arch::riscv64::mm::fixmap::fix_to_virt(SLOT as usize),
                0,
            );
        }
        true
    }

    /// Read kernel-text bytes (the direct mapping is readable; no
    /// alias needed).
    pub fn text_read(addr: u64, out: &mut [u8]) -> bool {
        let base = addr & !0xfff;
        if addr + out.len() as u64 > base + 0x1000 {
            return false;
        }
        // SAFETY: kernel text is always mapped readable in the direct
        // kernel window; the caller bounds the read to one page.
        unsafe {
            core::ptr::copy_nonoverlapping(addr as *const u8, out.as_mut_ptr(), out.len());
        }
        true
    }

    /// The physical address of a kernel virtual address (0 = not
    /// translated). KERNEL-TEXT addresses live in the image window
    /// (LMA = VMA - KERNEL_LINK_BASE), NOT in the linear map —
    /// the generic virt_to_phys (linear-map only) returned garbage
    /// for text and the poke would land on a random physical page
    /// (found live, dbg-active smoke-20: phys=0x777f805e5020).
    #[cfg(target_arch = "x86_64")]
    fn virt_to_phys_of(addr: u64) -> u64 {
        use crate::arch::x86_64::mm::memory_layout::KERNEL_LINK_BASE;
        if addr >= KERNEL_LINK_BASE as u64 {
            // Kernel-image window: LMA = VMA - KERNEL_LINK_BASE.
            addr - KERNEL_LINK_BASE as u64
        } else {
            // Linear map (heap, per-cpu, alloc'd trampoline data).
            use crate::arch::x86_64::mm::memory_layout::{virt_to_phys, VirtAddr};
            virt_to_phys(VirtAddr(addr)).0
        }
    }

    /// The physical address of a kernel virtual address (0 = not
    /// translated).
    #[cfg(target_arch = "riscv64")]
    fn virt_to_phys_of(addr: u64) -> u64 {
        use crate::arch::riscv64::mm::memory_layout::{virt_to_phys, VirtAddr};
        virt_to_phys(VirtAddr(addr)).0
    }

    /// The physical address of a kernel virtual address (aarch64). The
    /// probe ENGINE is x86_64+riscv64 in this lane (install refuses on
    /// aarch64); the translation exists so the poke module compiles and
    /// any future aarch64 port starts from the correct primitive.
    #[cfg(target_arch = "aarch64")]
    fn virt_to_phys_of(addr: u64) -> u64 {
        use crate::arch::aarch64::mm::memory_layout::{virt_to_phys, VirtAddr};
        virt_to_phys(VirtAddr(addr)).0
    }
}

/// Read one qword from the probed frame's stack (`[regs.sp + 8*n]` on
/// x86_64) — the kretprobe return-address slot and `$stackN` fetchargs
/// (INV-KPROBE-STACK: `regs.sp` is the trap-frame's saved sp image; the
/// qwords ABOVE it belong to the probed frame and are untouched by the
/// trap push).
#[cfg(all(feature = "debug-active", target_arch = "x86_64"))]
pub(crate) fn stack_qword(regs: &crate::arch::pt_regs::PtRegs, n: u64) -> Option<u64> {
    let va = regs.rsp.wrapping_add(n * 8);
    // Kernel-stack range sanity: reject user and non-canonical values.
    if va < 0xffff_8000_0000_0000 {
        return None;
    }
    // SAFETY: the probed frame's stack slot — kernel stack memory the
    // trap frame proves is mapped and live.
    Some(unsafe { core::ptr::read_volatile(va as *const u64) })
}

/// Read one qword from the probed frame's stack (riscv64 twin of the
/// x86 path: `$stackN` fetchargs read [sp + 8n]; the riscv kretprobe
/// return path goes through `ra` and does not use this).
#[cfg(all(feature = "debug-active", target_arch = "riscv64"))]
pub(crate) fn stack_qword(regs: &crate::arch::pt_regs::PtRegs, n: u64) -> Option<u64> {
    let va = regs.sp.wrapping_add(n * 8);
    if va < 0xffff_8000_0000_0000 {
        return None;
    }
    // SAFETY: INV-KPROBE-STACK (see the x86 twin).
    Some(unsafe { core::ptr::read_volatile(va as *const u64) })
}

/// Read one qword from the probed frame's stack (aarch64 twin of the
/// x86 path: `$stackN` fetchargs read [sp + 8n]; probes are refused on
/// aarch64 in this lane — this exists so the fetch surface compiles
/// per-arch).
#[cfg(all(feature = "debug-active", target_arch = "aarch64"))]
pub(crate) fn stack_qword(regs: &crate::arch::pt_regs::PtRegs, n: u64) -> Option<u64> {
    let va = regs.sp.wrapping_add(n * 8);
    if va < 0xffff_8000_0000_0000 {
        return None;
    }
    // SAFETY: INV-KPROBE-STACK (see the x86 twin).
    Some(unsafe { core::ptr::read_volatile(va as *const u64) })
}

/// Overwrite the kretprobe return slot (`[regs.sp]`).
#[cfg(all(feature = "debug-active", target_arch = "x86_64"))]
pub(crate) fn stack_write(regs: &crate::arch::pt_regs::PtRegs, n: u64, val: u64) {
    let va = regs.rsp.wrapping_add(n * 8);
    if va < 0xffff_8000_0000_0000 {
        return;
    }
    // SAFETY: see stack_qword (INV-KPROBE-STACK).
    unsafe {
        core::ptr::write_volatile(va as *mut u64, val);
    }
}

/// Dereference a fetcharg address (kernel linear-map pointer) for
/// `+OFF(%REG)` fetchargs and string capture. None = not mapped.
#[cfg(all(feature = "debug-active", any(feature = "riscv64", feature = "x86_64")))]
#[cfg(feature = "debug-active")]
pub(crate) fn load_qword(addr: u64) -> Option<u64> {
    if addr < 0xffff_8000_0000_0000 {
        return None;
    }
    // SAFETY: kernel linear-map read of a probe-specified address; an
    // unmapped address would fault — the caller only derefs kernel
    // pointers captured from live frames (the same contract the
    // reference's fetcharg deref has), and a fault here is contained
    // by the kernel fault path as an oops, never silent corruption.
    Some(unsafe { core::ptr::read_volatile(addr as *const u64) })
}

/// Store for the riscv64 simulator's STORE emulation (sp-relative
/// prologue saves only — the caller validates the base register).
#[cfg(all(feature = "debug-active", target_arch = "riscv64"))]
pub(crate) fn store_qword(addr: u64, val: u64) -> bool {
    if addr < 0xffff_8000_0000_0000 {
        return false;
    }
    // SAFETY: sp-relative prologue save through the simulator (see
    // load_qword's containment note).
    unsafe {
        core::ptr::write_volatile(addr as *mut u64, val);
    }
    true
}

/// Capture a NUL-terminated kernel string (the `string` fetcharg),
/// capped at `cap` bytes. Returns the captured bytes.
#[cfg(all(feature = "debug-active", any(feature = "riscv64", feature = "x86_64")))]
#[cfg(feature = "debug-active")]
pub(crate) fn read_cstr(addr: u64, cap: usize) -> alloc::vec::Vec<u8> {
    let mut out = alloc::vec::Vec::new();
    if addr < 0xffff_8000_0000_0000 {
        return out;
    }
    for i in 0..cap {
        // SAFETY: kernel linear-map byte read (see load_qword).
        let b = unsafe { core::ptr::read_volatile((addr + i as u64) as *const u8) };
        if b == 0 {
            break;
        }
        out.push(b);
    }
    out
}

/// The leaked AtomicBool filter slice from its published pointer
/// (INV-FTRACE-SETS: written once by ftrace::ensure_sets under its
/// lock; the element count always matches the live ksyms table).
#[cfg(feature = "debug-active")]
pub(crate) fn atomic_bool_slice(ptr: usize, len: usize) -> &'static [AtomicBool] {
    // SAFETY: INV-FTRACE-SETS — the pointer is a leaked Box slice
    // published by ensure_sets; `len` is the published element count
    // for exactly this allocation.
    unsafe { &*core::ptr::slice_from_raw_parts(ptr as *const AtomicBool, len) }
}

/// The leaked glob slice (INV-FTRACE-SETS).
#[cfg(feature = "debug-active")]
pub(crate) fn string_slice(ptr: usize, len: usize) -> &'static [alloc::string::String] {
    // SAFETY: INV-FTRACE-SETS — leaked Box slice, len from the same
    // publication.
    unsafe { &*core::ptr::slice_from_raw_parts(ptr as *const alloc::string::String, len) }
}

/// The leaked FetchSpec slice (INV-KPROBE-1: set before publication,
/// machine lifetime).
#[cfg(feature = "debug-active")]
pub(crate) fn fetchspec_slice(ptr: usize, len: usize) -> &'static [crate::trace::kprobe::FetchSpec] {
    if ptr == 0 || len == 0 {
        return &[];
    }
    // SAFETY: INV-KPROBE-1 — leaked Box slice, len immutable after
    // publication.
    unsafe { &*core::ptr::slice_from_raw_parts(ptr as *const crate::trace::kprobe::FetchSpec, len) }
}

/// The leaked dynamic TraceEvent from its published pointer
/// (INV-KPROBEDYN-1: machine lifetime, never re-pointed).
#[cfg(feature = "debug-active")]
pub(crate) fn event_from_ptr(ptr: usize) -> Option<&'static crate::trace::TraceEvent> {
    if ptr == 0 {
        return None;
    }
    // SAFETY: INV-KPROBEDYN-1.
    Some(unsafe { &*(ptr as *const crate::trace::TraceEvent) })
}

use core::sync::atomic::AtomicBool;
