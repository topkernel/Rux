//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Task kernel stacks with guard pages — the reference's CONFIG_VMAP_STACK
//! shape (x86_64 first; stack-align lane, 2026-12-03).
//!
//! ## Why
//!
//! Until now task kernel stacks were carved out of packed buddy blocks
//! (two 128 KB slots per order-6 block, slots adjacent, no guard page).
//! A stack overflow therefore wrote SILENTLY through its slot bottom into
//! the adjacent slot or block — the amplifier that let one entry-path
//! recursion scribble hundreds of MB of memory before the first visible
//! fault (the 12-03 NMI-entry write-through). With a guard page below
//! every stack, the same overflow is an immediate #PF at a locatable VA.
//!
//! ## Shape (reference mapping)
//!
//! The reference vmaps every kernel stack into the vmalloc region with an
//! unmapped guard page below (CONFIG_VMAP_STACK: alloc_thread_stack_node
//! vmallocs the stack plus a guard page; arch/x86 map_irq_stack vmaps the
//! IRQ backing store the same way). Rux mirrors that with a dedicated
//! kernel-VA arena inside the vmalloc range:
//!
//! ```text
//!   slot: [ guard page (UNMAPPED) ][ 128 KiB stack (32 pages, P|RW|NX) ]
//! ```
//!
//! Slots are contiguous, so each stack is fenced below by its own guard
//! and above by the NEXT slot's guard. Slots recycle through a free list
//! (the reference recycles its vmalloc stack ranges the same way); the
//! physical pages are released at slot free and re-allocated at reuse.
//! VA reuse needs a TLB flush on every CPU that may hold stale
//! translations: kernel-half mappings survive CR3 switches, so stale
//! entries can outlive the free.
//!
//! ## Boot-time establishment
//!
//! [`init_arena`] runs right after the device windows are built (before
//! the first fork). It installs the arena's PML4 slot into the static
//! kernel root; `copy_kernel_mappings` shares kernel-half PML4 links into
//! every later address space, so the arena is reachable under ANY CR3
//! from the first user process on. Lower table levels are created
//! lazily by the map helper inside the already-shared slot, exactly like
//! the ioremap arena above the device windows.
//!
//! The stacks stay 128 KiB (the compat-r3 floor, Kernel.toml); shrinking
//! toward the reference's 16 KiB is a separately measured change (P5).
//!
//! Other arches: the hooks below degrade to "unavailable" and task.rs
//! keeps the buddy-carve path (unchanged behavior).

// ==================== Generic hooks (all arches compile these) ====================

/// Establish the arena before the first fork (no-op off x86_64).
#[cfg(target_arch = "x86_64")]
pub fn init_arena() {
    imp::init_arena();
}

#[cfg(not(target_arch = "x86_64"))]
pub fn init_arena() {}

/// True when `bottom` is a live arena stack bottom (guard + stack slot).
#[cfg(target_arch = "x86_64")]
pub fn is_arena_stack(bottom: usize) -> bool {
    imp::is_arena_stack(bottom)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn is_arena_stack(_bottom: usize) -> bool {
    false
}

/// (lo, hi) of the arena window, for corruption screens that enumerate
/// legitimate kernel-stack address ranges.
#[cfg(target_arch = "x86_64")]
pub fn arena_range() -> (usize, usize) {
    imp::arena_range()
}

#[cfg(not(target_arch = "x86_64"))]
pub fn arena_range() -> (usize, usize) {
    (0, 0)
}

/// Allocate one guarded stack; returns the stack BOTTOM VA (lowest mapped
/// byte — the guard page sits at bottom - GUARD_SIZE), or null when the
/// arena is unavailable/exhausted (caller falls back to the carve path).
#[cfg(target_arch = "x86_64")]
pub fn alloc_stack() -> *mut u8 {
    imp::alloc_stack()
}

#[cfg(not(target_arch = "x86_64"))]
pub fn alloc_stack() -> *mut u8 {
    core::ptr::null_mut()
}

/// Free one arena stack (unmap + release pages + recycle the slot).  The
/// caller has already run the canary verification and the live-rsp0 wait.
#[cfg(target_arch = "x86_64")]
pub fn free_stack(bottom: *mut u8) {
    imp::free_stack(bottom)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn free_stack(_bottom: *mut u8) {}

/// Live (allocated or cached) arena slot count.
#[cfg(target_arch = "x86_64")]
pub fn live_slots() -> usize {
    imp::LIVE_SLOTS.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn live_slots() -> usize {
    0
}

/// Total arena allocations this boot.
#[cfg(target_arch = "x86_64")]
pub fn total_allocs() -> usize {
    imp::TOTAL_ALLOCS.load(core::sync::atomic::Ordering::Relaxed)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn total_allocs() -> usize {
    0
}

// ==================== x86_64 implementation ====================

#[cfg(target_arch = "x86_64")]
mod imp {
    use crate::sync::spinlock::Spinlock;
    use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// One unmapped guard page below every stack (CONFIG_VMAP_STACK guard).
    pub const GUARD_SIZE: usize = crate::arch::x86_64::mm::memory_layout::PAGE_SIZE as usize;

    /// Stack size served here — the configured task kernel stack (128 KiB).
    const STACK_SIZE: usize = crate::config::KERNEL_STACK_SIZE;

    /// One arena slot: guard + stack pages.
    pub const SLOT_SIZE: usize = GUARD_SIZE + STACK_SIZE;

    /// Arena size: 1 GiB of VA — ~8100 slots; task churn recycles slots,
    /// so the cap bounds worst-case VA growth only.
    const ARENA_SIZE: usize = 1024 * 1024 * 1024;

    /// PML4-slot-aligned arena base inside the vmalloc range (the window
    /// must be PML4-aligned so ONE root entry covers it and is shared into
    /// every address space by copy_kernel_mappings).
    fn arena_base() -> usize {
        let pgdir = crate::arch::x86_64::mm::memory_layout::PGDIR_SIZE as usize;
        let vmalloc_start = crate::arch::x86_64::mm::memory_layout::VMALLOC_START;
        (vmalloc_start + pgdir - 1) & !(pgdir - 1)
    }

    /// End of the reserved VA window.
    pub fn arena_end() -> usize {
        arena_base() + ARENA_SIZE
    }

    struct KstackArena {
        /// Next never-used slot base (VA of the guard page).
        bump: usize,
        /// Recycled slot bases (VA of the guard page); LIFO reuse.
        free: alloc::vec::Vec<usize>,
    }

    /// Pool lock: irqsave — the free path runs from softirq context (an
    /// exited task's stack is freed from the timer softirq's task work,
    /// the same F4/F5 discipline as task.rs's stack locks).
    static ARENA: Spinlock<KstackArena> = Spinlock::new(KstackArena {
        bump: 0,
        free: alloc::vec::Vec::new(),
    });

    /// Arena ready flag: set by init_arena after the PML4 slot exists.
    static READY: AtomicBool = AtomicBool::new(false);
    pub static LIVE_SLOTS: AtomicUsize = AtomicUsize::new(0);
    pub static TOTAL_ALLOCS: AtomicUsize = AtomicUsize::new(0);

    /// Establish the arena's PML4 slot in the static kernel root.  MUST
    /// run before the first fork: the kernel half of every address space
    /// created afterwards shares this link (copy_kernel_mappings), so the
    /// arena is visible under every CR3.  Boot-window discipline: a table
    /// allocation failure here is fatal for the window (the
    /// map_pmd_huge_page precedent — .expect is deliberate for boot-time
    /// kernel windows).
    pub fn init_arena() {
        use crate::arch::x86_64::mm::memory_layout::VirtAddr;
        use crate::arch::x86_64::mm::pagetable::PageTableEntry;
        use crate::arch::x86_64::mm::unsafe_edges::PtTable;
        use crate::arch::x86_64::mm::mmu_init::alloc_page_table;

        let base = arena_base();
        let a = VirtAddr::new(base as u64);
        let vpn4 = a.pgd_index() as usize;

        let root = PtTable::static_root();
        let pte4 = root.get(vpn4);
        if !pte4.is_valid() {
            let table_phys =
                alloc_page_table().expect("vmap_stack: arena PUD table alloc failed");
            root.set(vpn4, PageTableEntry::new_table(table_phys >> 12));
        }

        {
            let mut g = ARENA.lock_irqsave();
            g.bump = base;
            g.free.clear();
        }
        READY.store(true, Ordering::Release);
    }

    pub fn is_arena_stack(bottom: usize) -> bool {
        if !READY.load(Ordering::Acquire) {
            return false;
        }
        let base = arena_base();
        bottom >= base + GUARD_SIZE
            && bottom < arena_end()
            && (bottom - base - GUARD_SIZE) % SLOT_SIZE == 0
    }

    pub fn arena_range() -> (usize, usize) {
        (arena_base(), arena_end())
    }

    pub fn alloc_stack() -> *mut u8 {
        if !READY.load(Ordering::Acquire) {
            return core::ptr::null_mut();
        }

        // Pick a slot base (VA of the guard page).
        let slot = {
            let mut g = ARENA.lock_irqsave();
            match g.free.pop() {
                Some(s) => s,
                None => {
                    let s = g.bump;
                    if s + SLOT_SIZE > arena_end() {
                        return core::ptr::null_mut(); // arena exhausted
                    }
                    g.bump = s + SLOT_SIZE;
                    s
                }
            }
        };
        let bottom = slot + GUARD_SIZE;

        // Fresh physical pages for the stack body (allocated OUTSIDE the
        // PTE section; released below on any failure).
        let pages = STACK_SIZE / GUARD_SIZE;
        let mut got: alloc::vec::Vec<usize> = alloc::vec::Vec::with_capacity(pages);
        for _ in 0..pages {
            let pa = crate::mm::page_alloc::alloc_page(
                crate::mm::zone::GfpFlags::GFP_KERNEL,
            );
            if pa == 0 {
                for pa in got.drain(..) {
                    crate::mm::page_alloc::free_page(pa);
                }
                let mut g = ARENA.lock_irqsave();
                g.free.push(slot);
                return core::ptr::null_mut();
            }
            got.push(pa);
        }

        // Map the stack body: P|RW|ACCESSED|DIRTY|NX — data, never
        // executed.  Kernel-root maps serialize under PTE_MODIFY_LOCK
        // (the mm_ops contract for kernel-root maps).
        let mapped = {
            let flags = crate::arch::x86_64::mm::pagetable::PageTableEntry::P
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::RW
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::ACCESSED
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::DIRTY
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::NX;
            let _pte_guard =
                crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.lock();
            let mut mapped = 0usize;
            while mapped < pages {
                let va = bottom + mapped * GUARD_SIZE;
                let ok = crate::arch::x86_64::mm::mmu_init::map_kernel_page(
                    va as u64,
                    got[mapped] as u64,
                    flags,
                );
                if !ok {
                    break;
                }
                mapped += 1;
            }
            mapped
        };
        if mapped < pages {
            // Table allocation failed (fake-OOM family): unmap what
            // landed, release everything, give the slot back.
            {
                let _pte_guard =
                    crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.lock();
                for i in 0..mapped {
                    clear_stack_leaf(bottom + i * GUARD_SIZE);
                }
            }
            for pa in got.drain(..) {
                crate::mm::page_alloc::free_page(pa);
            }
            let mut g = ARENA.lock_irqsave();
            g.free.push(slot);
            return core::ptr::null_mut();
        }

        // VA reuse: other CPUs may hold stale translations of this range
        // from its previous owner.  Broadcast a range flush
        // (map_kernel_page already flushed this CPU per page).
        crate::arch::x86_64::ipi::flush_tlb_others(
            slot as u64,
            (slot + SLOT_SIZE) as u64,
        );

        // Fresh stack: zeroed (the buddy-carve path hands out zeroed
        // memory; recycled pages may hold the previous owner's bytes).
        // The R18-2 canary at the lowest byte is written by the caller
        // (stack_cache_alloc) — inside the mapping, verified at free.
        // SAFETY: [bottom, bottom+STACK_SIZE) is the freshly mapped stack
        // body this function just built, exclusively owned until returned.
        unsafe {
            core::ptr::write_bytes(bottom as *mut u8, 0, STACK_SIZE);
        }

        LIVE_SLOTS.fetch_add(1, Ordering::Relaxed);
        TOTAL_ALLOCS.fetch_add(1, Ordering::Relaxed);
        bottom as *mut u8
    }

    pub fn free_stack(bottom: *mut u8) {
        let addr = bottom as usize;
        let slot = addr - GUARD_SIZE;

        // Unmap the stack body and reclaim the pages.
        let pages = STACK_SIZE / GUARD_SIZE;
        {
            let _pte_guard =
                crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.lock();
            for i in 0..pages {
                let va = addr + i * GUARD_SIZE;
                let pa = clear_stack_leaf(va);
                crate::arch::cpu::invlpg(va as u64);
                if pa != 0 {
                    crate::mm::page_alloc::free_page(pa);
                }
            }
        }
        // The unmap must be visible on every CPU before the VA recycles.
        crate::arch::x86_64::ipi::flush_tlb_others(
            slot as u64,
            (slot + SLOT_SIZE) as u64,
        );

        let mut g = ARENA.lock_irqsave();
        g.free.push(slot);
        LIVE_SLOTS.fetch_sub(1, Ordering::Relaxed);
    }

    /// Clear one 4K leaf in the static kernel root; returns the mapped
    /// physical address (0 if the leaf was not present).  Same round-1
    /// safe-walker shape as map_pmd_huge_page.
    fn clear_stack_leaf(va: usize) -> usize {
        use crate::arch::x86_64::mm::memory_layout::VirtAddr;
        use crate::arch::x86_64::mm::pagetable::PageTableEntry;
        use crate::arch::x86_64::mm::unsafe_edges::PtTable;

        let a = VirtAddr::new(va as u64);
        let root = PtTable::static_root();
        let pte4 = root.get(a.pgd_index() as usize);
        if !pte4.is_valid() || pte4.is_leaf() {
            return 0;
        }
        let Some(pud) = PtTable::from_phys(pte4.ppn() << 12) else {
            return 0;
        };
        let pte3 = pud.get(a.pud_index() as usize);
        if !pte3.is_valid() || pte3.is_leaf() {
            return 0;
        }
        let Some(pmd) = PtTable::from_phys(pte3.ppn() << 12) else {
            return 0;
        };
        let pte2 = pmd.get(a.pmd_index() as usize);
        if !pte2.is_valid() || pte2.is_leaf() {
            return 0;
        }
        let Some(pt) = PtTable::from_phys(pte2.ppn() << 12) else {
            return 0;
        };
        let idx = a.pte_index() as usize;
        let pte = pt.get(idx);
        if !pte.is_valid() {
            return 0;
        }
        let pa = (pte.ppn() << 12) as usize;
        pt.set(idx, PageTableEntry::new());
        pa
    }
}
