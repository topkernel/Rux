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
//!   slot: [ guard (2 pages) ][ stack (KERNEL_STACK_SIZE, P|RW|NX) ]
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
//! The stack size is the configured task kernel stack
//! (KERNEL_STACK_SIZE — the reference's THREAD_SIZE, 16 KiB).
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

/// Queue one arena stack for release. Called when the dead task is
/// released (`release_task`), which the waiter does in process context
/// and the exit path's task work in timer SOFTIRQ context, IF=0.
///
/// The reference's CONFIG_VMAP_STACK delays the release behind an RCU
/// grace period (free_thread_stack, thread_stack_delayed_free,
/// call_rcu): a dying task can still be executing its final exit-path
/// bytes on the stack, and readers on OTHER cpus may hold references to
/// it until their next quiescent state. Rux does the same: the release
/// is queued through `call_rcu`, and the grace-period callback hands the
/// bottom to the reaper's queue. The release itself (PTE section + page
/// release + broadcast flush) still runs in the reaper's PROCESS
/// context: spinning for the PTE or ZONE lock from the softirq window is
/// the silent self-deadlock shape (this cpu's own interrupted
/// fork/reclaim holds them; observed OH 12-04: DEADLOCK
/// ra=Zone::free_pages, cpu words leaking SOFTIRQ_OFFSET, grace periods
/// frozen).
///
/// Nothing is dropped. Until 2026-12-19 the delay was a HZ/2 time box on
/// a queue capped at 1024 entries, and the entry dropped at the cap was
/// leaked with its stack: a storm of 17,000 task exits per second filled
/// the queue in 60 ms and leaked the whole arena, 43,691 stacks and
/// 854 MB, in under three seconds (LTP fork13; the guest then ran every
/// later test with 13 MB free). The grace period bounds the queue by the
/// exit rate alone, and the reaper has no age test left to wait for.
#[cfg(target_arch = "x86_64")]
pub fn defer_release(bottom: *mut u8) {
    imp::defer_release(bottom)
}

#[cfg(not(target_arch = "x86_64"))]
pub fn defer_release(_bottom: *mut u8) {}

#[cfg(not(target_arch = "x86_64"))]
pub fn free_stack(_bottom: *mut u8) -> bool {
    true
}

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

    /// Guard below every stack (CONFIG_VMAP_STACK guard), TWO pages:
    ///   [.. | unmapped page | READ-ONLY detector page | stack ..]
    /// The overflow's first cross writes into the READ-ONLY detector page —
    /// that #PF is deliverable (the nested delivery converts to #DF on the
    /// safe IST1, whose handler detects the guard range and kills the
    /// offending task), so the overflow is DIAGNOSABLE instead of racing
    /// the page-fault delivery into a KVM emulation failure.  Deeper
    /// writes hit the unmapped page: the hard stop.
    pub const GUARD_SIZE: usize =
        2 * crate::arch::x86_64::mm::memory_layout::PAGE_SIZE as usize;

    /// The read-only detector page sits directly below the stack body:
    /// [bottom - PAGE_SIZE, bottom) — the overflow's first crossing lands
    /// here (see the guard comment).
    pub const DETECTOR_SIZE: usize = crate::arch::x86_64::mm::memory_layout::PAGE_SIZE as usize;

    /// Stack size served here — the configured task kernel stack
    /// (KERNEL_STACK_SIZE, 16 KiB).
    const STACK_SIZE: usize = crate::config::KERNEL_STACK_SIZE;

    /// One arena slot: guard + stack pages.
    pub const SLOT_SIZE: usize = GUARD_SIZE + STACK_SIZE;

    /// Arena size: 1 GiB of VA — ~43,000 slots; task churn recycles slots,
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
    /// Release-reaper spawned flag (first arena allocation spawns it).
    static REAPER_SPAWNED: AtomicBool = AtomicBool::new(false);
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
        // Detector page: one real page mapped READ-ONLY directly below the
        // stack body (allocated with the body; released with it).
        let detector_pa = crate::mm::page_alloc::alloc_page(
            crate::mm::zone::GfpFlags::GFP_KERNEL,
        );
        if detector_pa == 0 {
            let mut g = ARENA.lock_irqsave();
            g.free.push(slot);
            return core::ptr::null_mut();
        }
        let bottom = slot + GUARD_SIZE;

        // Fresh physical pages for the stack body (allocated OUTSIDE the
        // PTE section; released below on any failure).
        let page = crate::arch::x86_64::mm::memory_layout::PAGE_SIZE as usize;
        let pages = STACK_SIZE / page;
        let mut got: alloc::vec::Vec<usize> = alloc::vec::Vec::with_capacity(pages);
        for _ in 0..pages {
            let pa = crate::mm::page_alloc::alloc_page(
                crate::mm::zone::GfpFlags::GFP_KERNEL,
            );
            if pa == 0 {
                crate::mm::page_alloc::free_page(detector_pa);
                for pa in got.drain(..) {
                    crate::mm::page_alloc::free_page(pa);
                }
                let mut g = ARENA.lock_irqsave();
                g.free.push(slot);
                return core::ptr::null_mut();
            }
            got.push(pa);
        }

        // Map the detector page READ-ONLY directly below the stack body:
        // PRESENT so the overflow's first cross is a WRITE fault on a
        // MAPPED page (the #PF is deliverable; the nested delivery lands on
        // IST1 where the #DF handler detects the guard range and kills the
        // offending task), READ-ONLY so the write faults.  Then the stack
        // body: P|RW|ACCESSED|DIRTY|NX — data, never executed.  Kernel-root
        // maps serialize under PTE_MODIFY_LOCK (the mm_ops contract for
        // kernel-root maps).
        let mapped = {
            let rw_flags = crate::arch::x86_64::mm::pagetable::PageTableEntry::P
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::RW
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::ACCESSED
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::DIRTY
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::NX;
            let ro_flags = crate::arch::x86_64::mm::pagetable::PageTableEntry::P
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::ACCESSED
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::DIRTY
                | crate::arch::x86_64::mm::pagetable::PageTableEntry::NX;
            let detector_va = slot + GUARD_SIZE - DETECTOR_SIZE;
            let _pte_guard =
                crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.lock();
            let ok_det = crate::arch::x86_64::mm::mmu_init::map_kernel_page(
                detector_va as u64,
                detector_pa as u64,
                ro_flags,
            );
            if !ok_det {
                for pa in got.drain(..) {
                    crate::mm::page_alloc::free_page(pa);
                }
                crate::mm::page_alloc::free_page(detector_pa);
                let mut g = ARENA.lock_irqsave();
                g.free.push(slot);
                return core::ptr::null_mut();
            }
            let mut mapped = 0usize;
            while mapped < pages {
                let va = bottom + mapped * page;
                let ok = crate::arch::x86_64::mm::mmu_init::map_kernel_page(
                    va as u64,
                    got[mapped] as u64,
                    rw_flags,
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
            //
            // Rollback stride MUST match the map loop above (bottom +
            // i * PAGE). The old `i * GUARD_SIZE` walked 8192 instead
            // of 4096: every odd body page kept its leaf while its
            // frame was freed below — a stale PTE pointing at a frame
            // the buddy re-arms as anything (the freed-frame-still-
            // mapped scribbler class) — and the stride reached PAST
            // this slot into the next arena slot, unmapping a page of
            // a LIVE task's stack (its next stack access is a kernel
            // #PF on an unmapped own-stack page, i.e. the nested-fault
            // freeze shape). The detector leaf is cleared here too:
            // its frame is released below, so leaving the RO leaf
            // behind would hand the buddy a still-mapped frame.
            let detector_va = slot + GUARD_SIZE - DETECTOR_SIZE;
            {
                let _pte_guard =
                    crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.lock();
                for i in 0..mapped {
                    clear_stack_leaf(bottom + i * page);
                }
                clear_stack_leaf(detector_va);
            }
            for pa in got.drain(..) {
                crate::mm::page_alloc::free_page(pa);
            }
            let mut g = ARENA.lock_irqsave();
            g.free.push(slot);
            return core::ptr::null_mut();
        }

        // The release reaper is spawned from the first allocation (fork /
        // kthread context — the scheduler is live there; init_arena runs
        // before it).
        if !REAPER_SPAWNED.swap(true, Ordering::AcqRel) {
            spawn_reaper();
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

    pub fn free_stack(bottom: *mut u8) -> bool {
        let addr = bottom as usize;
        let slot = addr - GUARD_SIZE;

        // Unmap the stack body and reclaim the pages.  The PTE section is
        // taken NON-BLOCKING: busy → deferred release (the caller
        // re-queues and yields).  The frames go back to the buddy only
        // after the section is dropped — the allocation side takes none
        // under it either.
        const PAGE: usize = crate::arch::x86_64::mm::memory_layout::PAGE_SIZE as usize;
        const PAGES: usize = STACK_SIZE / PAGE;
        // One PA per body page.  The body was built page by page from
        // SEPARATELY allocated frames (alloc_stack: one alloc_page per
        // page, the reference's __vmalloc_node_range order-0 fallback
        // shape), so it is released the way vfree does: frame by frame.
        // It is NOT one buddy block — a block free at the first frame's
        // PA handed the physically adjacent frames (other owners' pages,
        // live page tables among them) to the buddy and leaked the
        // body's own.
        let mut body_pas = [0usize; PAGES];
        let mut detector_pa = 0usize;
        {
            let Some(_pte_guard) =
                crate::arch::x86_64::mm::mm_ops::PTE_MODIFY_LOCK.try_lock()
            else {
                return false;
            };
            let detector_va = slot + GUARD_SIZE - DETECTOR_SIZE;
            detector_pa = clear_stack_leaf(detector_va);
            crate::arch::cpu::invlpg(detector_va as u64);
            for (i, pa) in body_pas.iter_mut().enumerate() {
                let va = addr + i * PAGE;
                *pa = clear_stack_leaf(va);
                crate::arch::cpu::invlpg(va as u64);
            }
        }
        if detector_pa != 0 {
            crate::mm::page_alloc::free_page(detector_pa);
        }
        for pa in body_pas {
            if pa != 0 {
                crate::mm::page_alloc::free_page(pa);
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
        true
    }

    // ==================== Release queue + reaper kthread ====================

    /// One pending release: the stack bottom and the `rcu_head` its grace
    /// period ends on (the reference's `struct vm_stack`). The box is
    /// owned by the RCU callback list from `call_rcu` until the callback,
    /// by the release queue from the callback until the reaper has
    /// released the stack.
    #[repr(C)]
    struct KstackRcu {
        rcu: crate::sync::RcuHead,
        bottom: usize,
    }

    /// *mut KstackRcu with Send (the box is owned by the queue alone;
    /// ownership transfers callback -> reaper -> drop).
    struct RcuPtr(*mut KstackRcu);
    unsafe impl Send for RcuPtr {}

    /// Releases whose grace period is over and that wait for the reaper.
    /// No cap: an entry leaves only by a completed release.
    static RELEASE_QUEUE: Spinlock<alloc::collections::VecDeque<RcuPtr>> =
        Spinlock::new(alloc::collections::VecDeque::new());
    /// The reaper sleeps here between callbacks.
    static RELEASE_WQ: crate::process::wait::WaitQueueHead =
        crate::process::wait::WaitQueueHead::new();

    fn release_pending() -> bool {
        RELEASE_QUEUE.lock_irqsave().front().is_some()
    }

    /// free_thread_stack's delayed arm: the stack waits for a grace
    /// period, then the reaper thread releases it. A queue node that
    /// cannot be allocated leaks this one stack; the alternative is the
    /// allocator's panic from the exit path.
    pub fn defer_release(bottom: *mut u8) {
        let layout = core::alloc::Layout::new::<KstackRcu>();
        // SAFETY: the layout is that of KstackRcu, a plain heap object.
        let node = unsafe { alloc::alloc::alloc(layout) } as *mut KstackRcu;
        if node.is_null() {
            return;
        }
        // SAFETY: node is a fresh allocation of size and alignment of
        // KstackRcu and is owned here alone until call_rcu takes it.
        unsafe {
            node.write(KstackRcu {
                rcu: crate::sync::RcuHead::new(),
                bottom: bottom as usize,
            });
            crate::sync::rcu::call_rcu(
                core::ptr::addr_of!((*node).rcu),
                grace_period_over,
            );
        }
    }

    /// thread_stack_free_rcu: every read-side section that could still
    /// see the dead task has ended. Runs in softirq context on the cpu
    /// that queued the callback; the queue push and the wake are all it
    /// does.
    fn grace_period_over(head: *mut crate::sync::RcuHead) {
        let rc = (head as usize - core::mem::offset_of!(KstackRcu, rcu)) as *mut KstackRcu;
        RELEASE_QUEUE.lock_irqsave().push_back(RcuPtr(rc));
        RELEASE_WQ.wake_up_all();
    }

    /// The release worker: unmap + page release + TLB broadcast in
    /// PROCESS context (blocking PTE/zone waits are safe here). Every
    /// entry it finds has waited out its grace period already, so it
    /// drains the queue and sleeps until the next callback wakes it.
    extern "C" fn reap_fn(_arg: *mut core::ffi::c_void) -> i32 {
        loop {
            if crate::process::kthread::kthread_should_stop() {
                break;
            }
            loop {
                let next = RELEASE_QUEUE.lock_irqsave().pop_front().map(|p| p.0);
                let Some(rc) = next else { break };
                let bottom = unsafe { (*rc).bottom };
                if !free_stack(bottom as *mut u8) {
                    // PTE section busy (another cpu): re-queue the box
                    // (still OWNED — it is dropped only after a successful
                    // release below) at the front and YIELD — process
                    // context, so the schedule is safe and lets the holder
                    // finish.  Dropping the box before this check and
                    // re-pushing its pointer (the 12-05 bug) left the queue
                    // holding a freed chunk: the retry read the box's
                    // fields out of reused memory — name/path text became
                    // `bottom`, and free_stack walked page tables with it,
                    // unmapping and freeing frames owned by other
                    // allocations (the buddy then handed those frames to a
                    // second owner — file content appeared inside kernel
                    // objects: the rcu callback func, Task fields, the
                    // memset-dest GPFs with "get_reso"/"nt/san").
                    RELEASE_QUEUE.lock_irqsave().push_front(RcuPtr(rc));
                    crate::sched::schedule();
                    continue;
                }
                drop(unsafe { alloc::boxed::Box::from_raw(rc) });
            }

            // Sleep until a callback queues an entry. Interruptible: the
            // idle reaper must not sit in UNINTERRUPTIBLE state, which the
            // hung-task detector reports as a hang. The entry joins the
            // queue under the wait-queue lock, so a wake between the state
            // store and the sleep is never lost.
            let Some(current) = crate::sched::current() else {
                continue;
            };
            let task = core::ptr::from_mut(current);
            RELEASE_WQ.prepare_to_wait(task, false, true);
            if release_pending() {
                RELEASE_WQ.finish_wait(task);
                // A wake that raced the state store left the thread
                // enqueued while it never slept (R8-5): take it back off.
                crate::sched::dequeue_task(&*current);
                continue;
            }
            crate::sched::schedule();
            RELEASE_WQ.finish_wait(task);
        }
        0
    }

    /// Spawn the reaper (once; first arena allocation — process context).
    fn spawn_reaper() {
        let task = crate::process::kthread::kthread_run(
            reap_fn,
            core::ptr::null_mut(),
            "kstack-reap",
        );
        if task.is_none() {
            // Spawn failed (pre-OOM): fall back to leaking — frees stay
            // queued, nothing is ever released (the wedge-free failure
            // mode); the next boot re-runs spawn on first alloc.
            REAPER_SPAWNED.store(false, Ordering::Release);
            crate::pr_err!("vmap_stack: kstack-reap spawn failed (releases deferred indefinitely)");
        }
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
