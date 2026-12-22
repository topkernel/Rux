//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The sync subsystem's ONE audited unsafe file (framework zone).
//!
//! Mainline layout (2026-11-27): this is the former edges.rs renamed
//! per the 2026-11-25 edges->unsafe.rs ruling, now holding the whole
//! subsystem's unsafe — the L1 INV-SY edges, the guard-cell family
//! (INV-SY-4), the lock debug-probe family (INV-SY-5), the percpu row
//! family (INV-SY-6), the RCU list family (INV-SY-7), the seqlock
//! volatile snapshot (INV-SY-8), and every Send/Sync commitment.
//! Every OTHER file in the subsystem is safe (file-level forbid).
//!
//! unsafe-slim round L1 (2026-11-20), framekernel doctrine: the sync
//! POLICY files (futex.rs, futex_pi.rs) are safe by construction; the
//! genuinely-unsafe memory edges they need live here with INV-SY
//! contracts. Task pointer→reference derivations reuse
//! [`crate::sched::edges::task_shared`] (same INV-SCE-2 contract).
//!
//! INV registry:
//! - INV-SY-1 `*_via_task` — cross-task USER-memory diagnostic reads:
//!   walk the (foreign) task's page tables, translate, read volatile.
//!   `task` is live (walker pin / GRQ / census caller); the reads are
//!   diagnostic (racy by nature, exactly like the raw reads replaced);
//!   the mapped user page cannot be unmapped for the duration of the
//!   single volatile read that follows the walk (the owning task is
//!   parked on the futex being diagnosed).
//! - INV-SY-2 `entry_frame_*` — the task's trap frame at the top of
//!   its own kernel stack (the pt_regs window), read-only: same layout
//!   contract as `Task::pt_regs_ref`.
//! - INV-SY-3 `word_read`/`word_cas` — the futex user word through the
//!   arch uaccess accessors (fault-isolated); caller holds the hash
//!   bucket that serializes kernel-side accessors of the word.

use crate::process::task::Task;

// ---------------------------------------------------------------------------
// INV-SY-1: cross-task user-memory diagnostic reads
// ---------------------------------------------------------------------------

/// Read up to `buf.len()` bytes in `task`'s user address space via its
/// page tables, stopping at the first unmapped page (KILLDUMP sc97:
/// iovec arrays, path strings, log payload heads of the wedged task).
/// Returns how many bytes were actually read.
pub fn read_bytes_via_task(task: *const Task, va: usize, buf: &mut [u8]) -> usize {
    let tk = crate::sched::edges::task_shared(task);
    let aspace = match tk.address_space_arc() {
        Some(a) => a,
        None => return 0,
    };
    let root = aspace.root_ppn();
    let mut done = 0usize;
    while done < buf.len() {
        let cur = va + done;
        // SAFETY: INV-SY-1 — the page-table walk is read-only.
        let (ppn, _) = match unsafe {
            crate::arch::mm::mm_ops::PageTableWalker::walk(root, cur as u64)
        } {
            Some(p) => p,
            None => break,
        };
        let pa = (ppn as usize) << 12;
        let kv = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(pa as u64))
            .bits() as usize
            + (cur & 0xfff);
        let chunk = core::cmp::min(buf.len() - done, 0x1000 - (cur & 0xfff));
        for i in 0..chunk {
            // SAFETY: INV-SY-1 — one volatile byte read of the mapped
            // user page the walk just resolved.
            buf[done + i] = unsafe { core::ptr::read_volatile((kv + i) as *const u8) };
        }
        done += chunk;
    }
    done
}

/// Read one u32 in `task`'s user address space via its page tables
/// (khungtaskd's get_user would read through the wrong mm).
pub fn read_u32_via_task(task: *const Task, va: usize) -> Option<u32> {
    let tk = crate::sched::edges::task_shared(task);
    let aspace = tk.address_space_arc()?;
    let root = aspace.root_ppn();
    // SAFETY: INV-SY-1 — read-only page-table walk.
    let (ppn, _) = unsafe { crate::arch::mm::mm_ops::PageTableWalker::walk(root, va as u64)? };
    let pa = (ppn as usize) << 12;
    let kv = crate::arch::mm::phys_to_virt(crate::arch::mm::PhysAddr::new(pa as u64)).bits()
        as usize
        + (va & 0xfff);
    // SAFETY: INV-SY-1 — one volatile u32 read of the mapped page.
    Some(unsafe { core::ptr::read_volatile(kv as *const u32) })
}

// ---------------------------------------------------------------------------
// INV-SY-3: the futex user word
// ---------------------------------------------------------------------------

/// Read the futex user word at `uaddr` (fault-isolated; `None` on a bad
/// pointer). Caller holds the hash bucket that serializes kernel-side
/// accessors of the word (the plain side's WAKE_OP contract).
pub fn word_read(uaddr: usize) -> Option<u32> {
    // SAFETY: INV-SY-3 — uaddr came from the futex syscall's validated
    // user pointer; get_user is fault-isolated.
    unsafe { crate::arch::uaccess::get_user(uaddr as *const u32) }
}

/// Compare-and-swap the user word: writes `new` only when it reads
/// `expect`. Returns the observed pre-value; callers compare against
/// `expect` to learn whether the swap happened.
pub fn word_cas(uaddr: usize, expect: u32, new: u32) -> Option<u32> {
    let cur = word_read(uaddr)?;
    // SAFETY: INV-SY-3 — the fault-isolated store; a `false` return
    // (write faulted) is treated as a lost CAS.
    if cur == expect && !unsafe { crate::arch::uaccess::put_user(uaddr as *mut u32, new) } {
        return None;
    }
    Some(cur)
}

/// Walk a (foreign) task's page tables (INV-SY-1 walk edge): read-only
/// translation; `root` is the aspace's root_ppn of a live task.
pub fn pt_walk(root: u64, va: u64) -> Option<(u64, u64)> {
    // SAFETY: INV-SY-1 — the page-table walk is read-only.
    unsafe { crate::arch::mm::mm_ops::PageTableWalker::walk(root, va) }
}

/// One volatile u64 read of an address the caller has validated
/// (INV-SY-1 diag): kernel-stack windows, translated user pages.
/// Volatile by contract — the data may be written concurrently by the
/// owning CPU; readers take what they see.
#[inline]
pub fn read_volatile_u64(addr: usize) -> u64 {
    // SAFETY: INV-SY-1 — single volatile load of a validated address.
    unsafe { core::ptr::read_volatile(addr as *const u64) }
}

/// One volatile u32 read (INV-SY-1 diag twin of read_volatile_u64).
#[inline]
pub fn read_volatile_u32(addr: usize) -> u32 {
    // SAFETY: INV-SY-1 — single volatile load of a validated address.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

// Debug-register edges (INV-SY-DR-1): DR0..DR3/DR7 arm and DR6 status
// for the hbpwatch wide data watchpoints (the reference hw_breakpoint DR
// discipline — up to HBP_NUM=4 words watched per cpu, write-only, 8
// bytes each).

/// Load watch address `addr` into DRn (n = 0..3). The caller arms DR7
/// separately once every slot is loaded. x86_64 only.
#[cfg(feature = "x86_64")]
#[inline]
pub fn hbp_set_drn(n: u32, addr: u64) {
    // SAFETY: INV-SY-DR-1 — pure debug-register write (DRn = watch
    // address). No memory access.
    unsafe {
        match n {
            0 => core::arch::asm!("mov dr0, {a}", a = in(reg) addr, options(nostack)),
            1 => core::arch::asm!("mov dr1, {a}", a = in(reg) addr, options(nostack)),
            2 => core::arch::asm!("mov dr2, {a}", a = in(reg) addr, options(nostack)),
            _ => core::arch::asm!("mov dr3, {a}", a = in(reg) addr, options(nostack)),
        }
    }
}

/// Load DR7 (the enable/condition word the caller composed). x86_64 only.
#[cfg(feature = "x86_64")]
#[inline]
pub fn hbp_write_dr7(d7: u64) {
    // SAFETY: INV-SY-DR-1 — pure debug-register write (arm bits).
    unsafe {
        core::arch::asm!("mov dr7, {d}", d = in(reg) d7, options(nostack));
    }
}

/// Read DR6 (the #DB status word; Bn set = DRn hit). x86_64 only.
#[cfg(feature = "x86_64")]
#[inline]
pub fn hbp_read_dr6() -> u64 {
    let v: u64;
    // SAFETY: INV-SY-DR-1 — pure debug-register read.
    unsafe {
        core::arch::asm!("mov {v}, dr6", v = out(reg) v, options(nomem, nostack));
    }
    v
}

/// Write DR6. The #DB handler writes the reference's DR6_RESET_VALUE
/// (0xFFFF0FF0: every trap bit 0, the reserved 1s). x86_64 only.
#[cfg(feature = "x86_64")]
#[inline]
pub fn hbp_write_dr6(v: u64) {
    // SAFETY: INV-SY-DR-1 — pure debug-register write (condition clear).
    unsafe {
        core::arch::asm!("mov dr6, {v}", v = in(reg) v, options(nostack));
    }
}

/// copy_from_user with a byte count (INV-SY-3): fault-isolated user
/// read into kernel memory; returns the bytes NOT copied (Linux
/// convention — 0 means full success).
pub fn copy_from_user_bytes(dst: *mut u8, src: usize, len: usize) -> usize {
    // SAFETY: INV-SY-3 — the futex syscall's validated user pointer;
    // copy_from_user is fault-isolated.
    unsafe { crate::arch::uaccess::copy_from_user(dst, src as *const u8, len) }
}

/// Store the futex user word unconditionally (INV-SY-3): the
/// fault-isolated put; returns true when the write landed.
pub fn word_write(uaddr: usize, value: u32) -> bool {
    // SAFETY: INV-SY-3 — validated futex user pointer.
    unsafe { crate::arch::uaccess::put_user(uaddr as *mut u32, value) }
}



// ===========================================================================
// INV-SY-4: the guard-cell family (mainline consolidation, 2026-11-27).
// The lock guards (SpinlockGuard and its irq/bh twins, the rwlock/rwsem/
// seqlock guards) deref their protected cell exactly while the lock is
// held — the guard's own lifetime is the exclusivity proof. The guard
// impls live in the home files; every raw crossing is these two fns.
// ===========================================================================

#[inline]
pub fn cell_ref<T: ?Sized>(c: &core::cell::UnsafeCell<T>) -> &T {
    // SAFETY: INV-SY-4 — the caller holds the owning lock's guard (or
    // the documented boot write-once contract); no concurrent &mut can
    // exist while that guard is alive.
    unsafe { &*c.get() }
}

#[inline]
pub fn cell_mut<T: ?Sized>(c: &core::cell::UnsafeCell<T>) -> &mut T {
    // SAFETY: INV-SY-4 — the caller holds the owning lock's WRITE
    // guard; the guard protocol makes the &mut exclusive.
    unsafe { &mut *c.get() }
}

// ===========================================================================
// INV-SY-5: the lock debug-probe family (mainline consolidation,
// 2026-11-27). Cold-path deadlock/wedge reports only: raw views of a
// wedged holder's lock word, owner stamp, and heap span, plus the
// call-site capture register read. `lock_addr` is always an address
// captured by lock() itself, so the lock is live (wedged) while read.
// ===========================================================================

/// Capture this function's return address (the spinlock call site) for
/// deadlock diagnostics. Moved whole from spinlock.rs.
#[inline]
pub fn caller_return_address() -> usize {
    let ra: usize;
    #[cfg(feature = "riscv64")]
    // SAFETY: pure register read, no memory access or side effects.
    unsafe {
        core::arch::asm!("mv {}, ra", out(reg) ra, options(nomem, nostack));
    }
    #[cfg(feature = "x86_64")]
    // SAFETY: frame pointers are forced on, so [rbp+8] is the return
    // address of this inlined function's caller.
    unsafe {
        core::arch::asm!("mov {}, qword ptr [rbp + 8]", out(reg) ra, options(nomem, nostack));
    }
    #[cfg(not(any(feature = "riscv64", feature = "x86_64")))]
    {
        ra = 0;
    }
    ra
}

/// Raw view of a wedged RawSpinlock (INV-SY-5). The borrow is confined
/// to the report scope; the lock is live (wedged) for the whole report.
pub fn rawspin_ref<'a>(
    lock_addr: *const crate::sync::spinlock::RawSpinlock,
) -> &'a crate::sync::spinlock::RawSpinlock {
    // SAFETY: INV-SY-5 — lock_addr is a valid RawSpinlock pointer (from
    // lock(), the wedged holder); diagnostic read-only view.
    unsafe { &*lock_addr }
}

/// One unaligned u64 read of a mapped kernel window (INV-SY-5): the
/// hexdump of the heap allocation containing a wedged lock (offline
/// symbolization). Races cost at worst a torn-but-bounded word.
#[inline]
pub fn read_unaligned_u64(addr: usize) -> u64 {
    // SAFETY: INV-SY-5 — diagnostic read within a mapped kernel span.
    unsafe { (addr as *const u64).read_unaligned() }
}

// ===========================================================================
// INV-SY-6: the percpu row family (mainline consolidation, 2026-11-27).
// CpuLocal's raw row walk: cpu is bounds-checked by the caller; the row
// is private to this cpu while IRQs (or preemption) stay disabled, and
// the in_use flag refuses a second live guard, so the handed-out &mut
// is exclusive. All access through raw pointers derived from the
// UnsafeCell — never through a &-path (the D-7 incident family).
// ===========================================================================

#[inline]
pub(crate) fn cpu_local_row_ptr<T, const N: usize>(
    rows: *mut [crate::sync::percpu::Row<T>; N],
    cpu: usize,
) -> *mut crate::sync::percpu::Row<T> {
    // SAFETY: INV-SY-6 — cpu bounds-checked by the caller; the row is
    // this cpu's private slot for the guard's lifetime.
    unsafe { rows.cast::<crate::sync::percpu::Row<T>>().add(cpu) }
}

/// Field address derivation for a row (no deref; INV-SY-6).
#[inline]
pub(crate) fn cpu_local_field_ptrs<T>(
    row: *mut crate::sync::percpu::Row<T>,
) -> (*mut T, *mut bool) {
    // SAFETY: INV-SY-6 — addr_of_mut forms no reference to the fields.
    unsafe { (
        core::ptr::addr_of_mut!((*row).val),
        core::ptr::addr_of_mut!((*row).in_use),
    ) }
}

/// The row's in_use flag read (INV-SY-6): owner-cpu-only plain bool.
#[inline]
pub(crate) fn cpu_local_in_use(p: *mut bool) -> bool {
    // SAFETY: INV-SY-6 — only the owning cpu reads/writes this flag.
    unsafe { *p }
}

/// The row's in_use flag store (INV-SY-6): owner-cpu-only plain bool.
#[inline]
pub(crate) fn cpu_local_in_use_set(p: *mut bool, v: bool) {
    // SAFETY: INV-SY-6 — only the owning cpu reads/writes this flag.
    unsafe { *p = v }
}

/// The row's value slot (INV-SY-6): exclusive by the in_use protocol.
#[inline]
pub(crate) fn cpu_local_val<'a, T>(p: *mut T) -> &'a mut T {
    // SAFETY: INV-SY-6 — the in_use handshake refused every alias, so
    // the &mut is exclusive while the guard lives.
    unsafe { &mut *p }
}

// ===========================================================================
// INV-SY-7: the RCU state family (tree RCU port, 2026-12-03).
// - `RcuData` sits in a static array and `RcuNode` in a static: their
//   addresses are stable for the life of the kernel.
// - Every `rcu_seg*` edge mutates or reads ONE cpu's callback list. Only
//   that cpu touches its own list, and only with its interrupts disabled
//   (call_rcu, rcu_core and rcu_do_batch all bracket their edits with
//   local_irq_save): the disabled interrupts are the list's lock, exactly
//   the reference's rcu_lockdep_assert_cblist_protected().
// - `rcu_head_setup`/`rcu_cb_invoke` write and read the two words of an
//   RcuHead that its owner handed to call_rcu; from the enqueue to the
//   end of its callback the head belongs to the list.
// ===========================================================================

/// The per-cpu RCU state (`this_cpu_ptr(&rcu_data)` / `per_cpu_ptr`).
#[inline]
pub(crate) fn rcu_rdp(cpu: usize) -> &'static crate::sync::rcu::RcuData {
    // SAFETY: INV-SY-7 — static array element; the caller passes a cpu
    // below MAX_CPUS (smp_processor_id() or an online mask iteration).
    unsafe { &crate::sync::rcu::RCU_DATA[cpu] }
}

/// The single rcu_node (`rcu_get_root()`).
#[inline]
pub(crate) fn rcu_rnp() -> &'static crate::sync::rcu::RcuNode {
    // SAFETY: INV-SY-7 — the static node.
    unsafe { &crate::sync::rcu::RCU_NODE }
}

/// rcu_segcblist_init(): all four tails point at the list head.
pub(crate) fn rcu_seg_init(cpu: usize) {
    // SAFETY: INV-SY-7 — boot or irq-disabled own-cpu access.
    unsafe {
        let raw = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        (*raw).head = core::ptr::null_mut();
        for t in (*raw).tails.iter_mut() {
            *t = core::ptr::addr_of_mut!((*raw).head);
        }
        crate::sync::rcu::RCU_DATA[cpu].cblist.len.store(0, core::sync::atomic::Ordering::Relaxed);
        (*raw).seglen = [0; 4];
        (*raw).flags |= crate::sync::rcu::SEGCBLIST_ENABLED;
    }
}

#[inline]
pub(crate) fn rcu_seg_enabled(cpu: usize) -> bool {
    // SAFETY: INV-SY-7 — own-cpu read.
    unsafe { (*crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get()).flags & crate::sync::rcu::SEGCBLIST_ENABLED != 0 }
}

/// rcu_segcblist_empty(): !rsclp->head.
#[inline]
pub(crate) fn rcu_seg_empty(cpu: usize) -> bool {
    // SAFETY: INV-SY-7 — own-cpu read.
    unsafe { (*crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get()).head.is_null() }
}

/// rcu_segcblist_restempty(rsclp, seg): !*rsclp->tails[seg].
#[inline]
pub(crate) fn rcu_seg_restempty(cpu: usize, seg: usize) -> bool {
    // SAFETY: INV-SY-7 — own-cpu read of a tail that always points into
    // the list (the head word or a queued RcuHead's next).
    unsafe { (*(*crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get()).tails[seg]).is_null() }
}

/// rcu_segcblist_ready_cbs(): enabled && &head != tails[RCU_DONE_TAIL].
#[inline]
pub(crate) fn rcu_seg_ready_cbs(cpu: usize) -> bool {
    // SAFETY: INV-SY-7 — own-cpu read.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        let enabled = (*rsclp).flags & crate::sync::rcu::SEGCBLIST_ENABLED != 0;
        enabled
            && core::ptr::addr_of_mut!((*rsclp).head) as *mut *mut _
                != (*rsclp).tails[crate::sync::rcu::RCU_DONE_TAIL]
    }
}

/// rcu_segcblist_pend_cbs(rsclp): enabled && !restempty(RCU_DONE_TAIL).
#[inline]
pub(crate) fn rcu_seg_pend_cbs(cpu: usize) -> bool {
    // SAFETY: INV-SY-7 — own-cpu read of the enabled flag and one tail.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        (*rsclp).flags & crate::sync::rcu::SEGCBLIST_ENABLED != 0
            && !(*(*rsclp).tails[crate::sync::rcu::RCU_DONE_TAIL]).is_null()
    }
}

/// rcu_segcblist_n_cbs(): rsclp->len (kept in an atomic word: rcu_barrier
/// class readers may look locklessly).
#[inline]
pub(crate) fn rcu_seg_n_cbs(cpu: usize) -> i64 {
    crate::sync::rcu::RCU_DATA[cpu].cblist.len.load(core::sync::atomic::Ordering::Relaxed)
}

#[inline]
pub(crate) fn rcu_seg_add_len(cpu: usize, v: i64) {
    crate::sync::rcu::RCU_DATA[cpu].cblist.len.fetch_add(v, core::sync::atomic::Ordering::Relaxed);
}

#[inline]
pub(crate) fn rcu_seg_get_seglen(cpu: usize, seg: usize) -> i64 {
    // SAFETY: INV-SY-7 — own-cpu read.
    unsafe { (*crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get()).seglen[seg] }
}

/// rcu_segcblist_enqueue(): append at RCU_NEXT_TAIL.
pub(crate) fn rcu_seg_enqueue(cpu: usize, rhp: *mut crate::sync::rcu::RcuHead) {
    // SAFETY: INV-SY-7 — own-cpu, interrupts disabled (the list's lock);
    // *tails[NEXT] addresses the last queued head's next word (or the
    // list head) while rhp is not yet reachable from any other cpu.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        crate::sync::rcu::RCU_DATA[cpu].cblist.len.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        (*rsclp).seglen[crate::sync::rcu::RCU_NEXT_TAIL] += 1;
        let raw = (*rhp).inner.get();
        (*raw).next = core::ptr::null_mut();
        *(*rsclp).tails[crate::sync::rcu::RCU_NEXT_TAIL] = rhp;
        (*rsclp).tails[crate::sync::rcu::RCU_NEXT_TAIL] = core::ptr::addr_of_mut!((*raw).next);
    }
}

/// rcu_segcblist_extract_done_cbs(): move the ready segment to `rclp`.
pub(crate) fn rcu_seg_extract_done_cbs(cpu: usize, rclp: &mut crate::sync::rcu::RcuCblist) {
    // SAFETY: INV-SY-7 — own-cpu, interrupts disabled. The splice moves
    // the [head, *tails[DONE]) chain out and repoints every tail that
    // sat at the DONE tail back to the (now empty) list head.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        let done = crate::sync::rcu::RCU_DONE_TAIL;
        let enabled = (*rsclp).flags & crate::sync::rcu::SEGCBLIST_ENABLED != 0;
        if !(enabled && core::ptr::addr_of_mut!((*rsclp).head) as *mut *mut _ != (*rsclp).tails[done]) {
            return;
        }
        // ->len stays: rcu_barrier()-class readers must stay conservative
        // until rcu_do_batch() accounts the invoked count.
        rclp.len = (*rsclp).seglen[done];
        *rclp.tail = (*rsclp).head;
        rclp.tail = (*rsclp).tails[done];
        (*rsclp).head = *(*rsclp).tails[done];
        *(*rsclp).tails[done] = core::ptr::null_mut();
        let headp = core::ptr::addr_of_mut!((*rsclp).head) as *mut *mut _;
        for i in (done..crate::sync::rcu::RCU_CBLIST_NSEGS).rev() {
            if (*rsclp).tails[i] == (*rsclp).tails[done] {
                (*rsclp).tails[i] = headp;
            }
        }
        (*rsclp).seglen[done] = 0;
    }
}

/// rcu_segcblist_insert_done_cbs(): put `rclp` back at the list head.
pub(crate) fn rcu_seg_insert_done_cbs(cpu: usize, rclp: &mut crate::sync::rcu::RcuCblist) {
    // SAFETY: INV-SY-7 — own-cpu, interrupts disabled; rclp is the
    // caller's private extraction list.
    unsafe {
        if rclp.head.is_null() {
            return;
        }
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        (*rsclp).seglen[crate::sync::rcu::RCU_DONE_TAIL] += rclp.len;
        *rclp.tail = (*rsclp).head;
        (*rsclp).head = rclp.head;
        let headp = core::ptr::addr_of_mut!((*rsclp).head) as *mut *mut _;
        for i in 0..4 {
            if headp == (*rsclp).tails[i] {
                (*rsclp).tails[i] = rclp.tail;
            } else {
                break;
            }
        }
        rclp.head = core::ptr::null_mut();
        rclp.tail = core::ptr::addr_of_mut!(rclp.head);
    }
}

/// rcu_segcblist_advance(rsclp, seq): segments whose ->gp_seq is at or
/// below `seq` become ready to invoke.
pub(crate) fn rcu_seg_advance(cpu: usize, seq: u64) {
    // SAFETY: INV-SY-7 — own-cpu, interrupts disabled; every tail word
    // written below belongs to this list.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        let (done, wait, next) = (crate::sync::rcu::RCU_DONE_TAIL, crate::sync::rcu::RCU_WAIT_TAIL, crate::sync::rcu::RCU_NEXT_TAIL);
        if (*(*rsclp).tails[done]).is_null() {
            return;
        }
        let mut i = wait;
        while i < next {
            if seq < (*rsclp).gp_seq[i] {
                break;
            }
            (*rsclp).tails[done] = (*rsclp).tails[i];
            (*rsclp).seglen[done] += (*rsclp).seglen[i];
            (*rsclp).seglen[i] = 0;
            i += 1;
        }
        if i == wait {
            return;
        }
        let mut j = wait;
        while j < i {
            (*rsclp).tails[j] = (*rsclp).tails[done];
            j += 1;
        }
        // Compact: a now-empty WAIT segment with a non-empty
        // NEXT_READY segment gets the latter copied down into the gap.
        let mut j = wait;
        while i < next {
            if (*rsclp).tails[j] == (*rsclp).tails[next] {
                break;
            }
            (*rsclp).tails[j] = (*rsclp).tails[i];
            (*rsclp).seglen[j] += (*rsclp).seglen[i];
            (*rsclp).seglen[i] = 0;
            (*rsclp).gp_seq[j] = (*rsclp).gp_seq[i];
            j += 1;
            i += 1;
        }
    }
}

/// rcu_segcblist_accelerate(rsclp, seq): merge every non-done segment
/// whose ->gp_seq precedes `seq` (and the new-callback segment) into one
/// segment completed by `seq`. Returns true when callbacks remain
/// pending for `seq`.
pub(crate) fn rcu_seg_accelerate(cpu: usize, seq: u64) -> bool {
    // SAFETY: INV-SY-7 — own-cpu, interrupts disabled; every tail word
    // written below belongs to this list.
    unsafe {
        let rsclp = crate::sync::rcu::RCU_DATA[cpu].cblist.inner.get();
        let (done, next) = (crate::sync::rcu::RCU_DONE_TAIL, crate::sync::rcu::RCU_NEXT_TAIL);
        if (*(*rsclp).tails[done]).is_null() {
            return false;
        }
        let mut i = crate::sync::rcu::RCU_NEXT_READY_TAIL;
        while i > done {
            if (*rsclp).tails[i] != (*rsclp).tails[i - 1] && (*rsclp).gp_seq[i] < seq {
                break;
            }
            i -= 1;
        }
        // rcu_segcblist_restempty(rsclp, i)
        if (*(*rsclp).tails[i]).is_null() {
            return false;
        }
        i += 1;
        if i >= next {
            return false;
        }
        let mut j = i + 1;
        while j <= next {
            (*rsclp).seglen[i] += (*rsclp).seglen[j];
            (*rsclp).seglen[j] = 0;
            j += 1;
        }
        while i < next {
            (*rsclp).tails[i] = (*rsclp).tails[next];
            (*rsclp).gp_seq[i] = seq;
            i += 1;
        }
        true
    }
}

/// rcu_cblist_init().
pub(crate) fn rcu_cblist_init(rclp: &mut crate::sync::rcu::RcuCblist) {
    // SAFETY: the caller's private list; tail takes its own head's address.
    unsafe {
        rclp.head = core::ptr::null_mut();
        rclp.tail = core::ptr::addr_of_mut!(rclp.head);
        rclp.len = 0;
    }
}

/// rcu_cblist_dequeue(): pop the first head.
pub(crate) fn rcu_cblist_dequeue(rclp: &mut crate::sync::rcu::RcuCblist) -> *mut crate::sync::rcu::RcuHead {
    // SAFETY: the caller's private list; the popped head left the list
    // before this returns.
    unsafe {
        let rhp = rclp.head;
        if !rhp.is_null() {
            rclp.head = (*(*rhp).inner.get()).next;
            if rclp.head.is_null() {
                rclp.tail = core::ptr::addr_of_mut!(rclp.head);
            }
            (*(*rhp).inner.get()).next = core::ptr::null_mut();
        }
        rhp
    }
}

/// __call_rcu_common(): head->func = func; head->next = NULL.
pub(crate) fn rcu_head_setup(rhp: *const crate::sync::rcu::RcuHead, func: crate::sync::rcu::RcuCallback) {
    // SAFETY: INV-SY-7 — rhp is the caller's live object; not yet queued.
    unsafe {
        (*(*rhp).inner.get()).func = Some(func);
        (*(*rhp).inner.get()).next = core::ptr::null_mut();
    }
}

/// rcu_do_batch(): read the callback and clear it before the call.
pub(crate) fn rcu_cb_invoke(rhp: *mut crate::sync::rcu::RcuHead) -> crate::sync::rcu::RcuCallback {
    // SAFETY: INV-SY-7 — rhp was popped from the caller's private
    // extraction list; its object lives until the callback returns.
    unsafe {
        let raw = (*rhp).inner.get();
        let f = (*raw).func.unwrap_or(|_| {});
        (*raw).func = None;
        f
    }
}

/// container_of(): the object that embeds `rhp`, from the field offset the
/// caller computed with `offset_of!` on its own type.
#[inline]
pub(crate) fn rcu_container_of<T>(rhp: *mut crate::sync::rcu::RcuHead, off: usize) -> *mut T {
    // SAFETY: `off` is the offset of an RcuHead field inside T, so the
    // subtraction lands on the start of the live T that holds rhp.
    unsafe { rhp.byte_sub(off) as *mut T }
}

/// wakeme_after_rcu()'s completion: the on-stack rcu_synchronize the
/// head belongs to is marked done and its sleeper is woken.
pub(crate) fn rcu_synchronize_complete(head: *mut crate::sync::rcu::RcuHead) {
    // SAFETY: INV-SY-7 — `head` is the `head` field of a live
    // RcuSynchronize (wait_rcu_gp keeps it on its stack until done).
    unsafe {
        let rsyn = rcu_container_of::<crate::sync::rcu::RcuSynchronize>(
            head,
            core::mem::offset_of!(crate::sync::rcu::RcuSynchronize, head),
        );
        (*rsyn).completion.store(true, core::sync::atomic::Ordering::Release);
        let t = (*rsyn).task.load(core::sync::atomic::Ordering::Relaxed);
        if !t.is_null() {
            crate::process::task::Task::wake_up(t);
        }
    }
}

/// The completion flag of the caller's own on-stack rcu_synchronize.
#[inline]
pub(crate) fn rcu_synchronize_done(rs: &crate::sync::rcu::RcuSynchronize) -> bool {
    rs.completion.load(core::sync::atomic::Ordering::Acquire)
}

// SAFETY: INV-SY-7 — an RcuHead in a static is only written through the
// call_rcu() edges; its raw pointer is never dereferenced through a shared
// reference.
unsafe impl Sync for crate::sync::rcu::RcuHead {}
// SAFETY: INV-SY-7 — RcuData's cross-cpu words are all atomics; the raw
// pointers of its callback list are only ever touched through the
// own-cpu, interrupts-off edges above.
unsafe impl Sync for crate::sync::rcu::RcuData {}
// SAFETY: every field is an atomic or a RawSpinlock.
unsafe impl Sync for crate::sync::rcu::RcuNode {}
// SAFETY: every field is an atomic; the wait queue's own Sync
// commitment covers gp_wq.
unsafe impl Sync for crate::sync::rcu::RcuState {}

// ===========================================================================
// INV-SY-8: the seqlock snapshot (mainline consolidation, 2026-11-27).
// One volatile read of the protected cell while the sequence is even
// (no writer) and preemption is disabled by the caller.
// ===========================================================================

#[inline]
pub fn volatile_read_cell<T: Copy>(c: *mut T) -> T {
    // SAFETY: INV-SY-8 — single volatile read of the seqlock cell.
    unsafe { core::ptr::read_volatile(c) }
}

// ===========================================================================
// The keyed-raw unlock edge (mainline consolidation, 2026-11-27): the
// KeyedGuard drop path releases through the raw pointer it holds; the
// nest-key protocol (the caller's own guard) proves the lock is held.
// ===========================================================================

#[inline]
pub fn keyed_raw_unlock<K: crate::sync::lockkey::NestKey>(
    lock: *mut crate::sync::lockkey::KeyedRawSpinlock<K>,
) {
    // SAFETY: the KeyedGuard protocol — the guard exists only while the
    // keyed lock is held, so this is the single legitimate release.
    unsafe { (*lock).raw.unlock() }
}

// ===========================================================================
// INV-SY-9: the sleeping mutex's wait list (the reference's wait_list
// under wait_lock, kernel/locking/mutex.c; 2026-12-19). The caller
// holds the mutex's wait_lock for every link, unlink and walk. A node
// is a `MutexWaiter` on the waiting task's own kernel stack: it is
// live while it is linked because a queued waiter is inside
// SleepMutex::lock_inner (running its wait loop or parked there) and
// unlinks only itself, under the same lock. `node` is freshly made and
// not linked (link), or linked in this list (unlink); `first` and
// `last` are null together or name live nodes of this list.
// ===========================================================================

/// Link `node` at the tail of `list` (the reference's list_add_tail).
pub(crate) fn wait_link_tail(list: &mut crate::sync::mutex::WaitList, node: &mut crate::sync::mutex::MutexWaiter) {
    let n = node as *mut crate::sync::mutex::MutexWaiter;
    // SAFETY: INV-SY-9 — the caller holds wait_lock; the nodes named
    // by `list.last` and `n` are live (see the contract above).
    unsafe {
        (*n).next = core::ptr::null_mut();
        (*n).prev = list.last;
        if list.last.is_null() {
            list.first = n;
        } else {
            (*list.last).next = n;
        }
        list.last = n;
    }
}

/// Unlink `node` from `list` (the reference's list_del).
pub(crate) fn wait_unlink(list: &mut crate::sync::mutex::WaitList, node: &mut crate::sync::mutex::MutexWaiter) {
    let n = node as *mut crate::sync::mutex::MutexWaiter;
    // SAFETY: INV-SY-9 — the caller holds wait_lock; `n` is linked in
    // `list`, so its neighbours are live nodes or the list's ends.
    unsafe {
        let prev = (*n).prev;
        let next = (*n).next;
        if prev.is_null() {
            list.first = next;
        } else {
            (*prev).next = next;
        }
        if next.is_null() {
            list.last = prev;
        } else {
            (*next).prev = prev;
        }
        (*n).next = core::ptr::null_mut();
        (*n).prev = core::ptr::null_mut();
    }
}

/// The node after `node` in its list; null at the end.
pub(crate) fn wait_next(node: *mut crate::sync::mutex::MutexWaiter) -> *mut crate::sync::mutex::MutexWaiter {
    // SAFETY: INV-SY-9 — `node` is a live queued waiter (the caller
    // holds wait_lock and reached `node` from the list).
    unsafe { (*node).next }
}

/// The task waiting at `node`.
pub(crate) fn wait_task(node: *mut crate::sync::mutex::MutexWaiter) -> *mut Task {
    // SAFETY: INV-SY-9 — same liveness as `wait_next`.
    unsafe { (*node).task }
}

// ===========================================================================
// Send/Sync commitments (moved verbatim from their home files by the
// 2026-11-27 mainline consolidation; each carries its original SAFETY
// note — the per-field lock/cell discipline arguments live with the
// type definitions, and these impls add no field access of their own).
// ===========================================================================

// SAFETY: Spinlock<T> only allows &mut T access via the guard, which exists
// only while the inner lock is held.  Send is required so the lock (and its
// data) can be moved between threads; Sync is safe because the lock mediates
// all access.
unsafe impl<T: ?Sized + Send> Send for crate::sync::spinlock::Spinlock<T> {}
unsafe impl<T: ?Sized + Send> Sync for crate::sync::spinlock::Spinlock<T> {}

// SAFETY: same contract as WaitQueueHead/SleepMutex — the raw task
// pointers inside the wait list are only ever passed to
// sched::wake_up_process (whose own guards handle stale targets);
// every list mutation is serialized by wait_lock; a queued waiter
// cannot exit (UNINTERRUPTIBLE), so entries never dangle.
unsafe impl Send for crate::sync::rwsem::RwSemaphore {}
unsafe impl Sync for crate::sync::rwsem::RwSemaphore {}
// SAFETY: the sleeping mutex's wait list (INV-SY-9) is only accessed
// through its wait_lock; its raw node pointers name waiters on their
// own stacks, live while queued (a queued waiter cannot leave
// lock_inner, so it cannot exit or be freed).
unsafe impl Send for crate::sync::mutex::WaitList {}
// SAFETY: Waiter is only ever accessed while the per-slot Spinlock is held,
// serialising all reads and writes.  The `task` raw pointer is only
// dereferenced by the waker after validating it is non-null.
unsafe impl Send for crate::sync::futex::Waiter {}
unsafe impl Sync for crate::sync::futex::Waiter {}
// SAFETY: PiWaiter slots are only accessed while the per-slot spinlock
// is held; the task raw pointer is only dereferenced by the waker after
// a non-null check — the same contract as the plain Waiter.
unsafe impl Send for crate::sync::futex_pi::PiWaiter {}
unsafe impl Sync for crate::sync::futex_pi::PiWaiter {}
// (SpinlockGuard Send commitment lives in crate::sync::edges —
// unsafe.rs; mainline consolidation.)
// SAFETY: SpinlockGuard exists only while the lock is held, so the guarded
// data cannot be accessed concurrently from another thread.
unsafe impl<T: ?Sized + Send> Send for crate::sync::spinlock::SpinlockGuard<'_, T> {}
// SAFETY: SpinlockIrqGuard exists only while the lock is held, so the
// guarded data cannot be accessed concurrently.
unsafe impl<T: ?Sized + Send> Send for crate::sync::spinlock::SpinlockIrqGuard<'_, T> {}
// SAFETY: SpinlockBhGuard exists only while the lock is held, so the
// guarded data cannot be accessed concurrently.
unsafe impl<T: ?Sized + Send> Send for crate::sync::spinlock::SpinlockBhGuard<'_, T> {}
// SAFETY: RwSpinlock<T> mediates all access to the inner data: shared (&T) via
// read-locked guards, exclusive (&mut T) via write-locked guards.  Send allows
// moving between threads; Sync allows shared references across threads because
// the rwlock serialises access.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwlock::RwSpinlock<T> {}
unsafe impl<T: ?Sized + Send + Sync> Sync for crate::sync::rwlock::RwSpinlock<T> {}
// SAFETY: ReadGuard exists only while a read lock is held, preventing any
// writer from obtaining exclusive access to the data.
unsafe impl<T: ?Sized + Sync> Send for crate::sync::rwlock::RwSpinlockReadGuard<'_, T> {}
// SAFETY: WriteGuard exists only while the write lock is held exclusively,
// so no other thread can access the data.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwlock::RwSpinlockWriteGuard<'_, T> {}
// SAFETY: IrqReadGuard exists only while a read lock + IRQ disable is held,
// preventing any writer from accessing the data.
unsafe impl<T: ?Sized + Sync> Send for crate::sync::rwlock::RwSpinlockIrqReadGuard<'_, T> {}
// SAFETY: IrqWriteGuard exists only while the write lock + IRQ disable is
// held exclusively, so no other thread can access the data.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwlock::RwSpinlockIrqWriteGuard<'_, T> {}
// SAFETY: BhReadGuard exists only while a read lock + BH disable is held,
// preventing any writer from accessing the data.
unsafe impl<T: ?Sized + Sync> Send for crate::sync::rwlock::RwSpinlockBhReadGuard<'_, T> {}
// SAFETY: BhWriteGuard exists only while the write lock + BH disable is
// held exclusively, so no other thread can access the data.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwlock::RwSpinlockBhWriteGuard<'_, T> {}
// SAFETY: Rwsem<T> mediates all access to the inner data: shared (&T)
// via read-locked guards, exclusive (&mut T) via write-locked guards.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwsem::Rwsem<T> {}
unsafe impl<T: ?Sized + Send + Sync> Sync for crate::sync::rwsem::Rwsem<T> {}
// SAFETY: guard exists only while the read lock is held, preventing
// any writer from obtaining exclusive access to the data.
unsafe impl<T: ?Sized + Sync> Send for crate::sync::rwsem::RwsemReadGuard<'_, T> {}
// SAFETY: guard exists only while the write lock is held exclusively.
unsafe impl<T: ?Sized + Send> Send for crate::sync::rwsem::RwsemWriteGuard<'_, T> {}
// Safety: writers have exclusive access; readers get a Copy snapshot.
unsafe impl<T: Copy + Send> Send for crate::sync::seqlock::SeqLock<T> {}
unsafe impl<T: Copy + Send> Sync for crate::sync::seqlock::SeqLock<T> {}
unsafe impl<T: Copy + Send> Send for crate::sync::seqlock::SeqLockWriteGuard<'_, T> {}
// SAFETY: RawSpinlock's atomic protocol is the synchronization; the
// key is zero-sized and carries no data.
unsafe impl<K: crate::sync::lockkey::NestKey> Sync for crate::sync::lockkey::KeyedRawSpinlock<K> {}
// SAFETY: same rule as Spinlock itself — the atomic protocol
// synchronizes; the key is zero-sized and carries no data.
unsafe impl<K: crate::sync::lockkey::NestKey, T: Send> Sync for crate::sync::lockkey::KeyedSpinlock<K, T> {}
// SAFETY: see the struct comment — rows are cpu-private by
// construction of `with`.
unsafe impl<T, const N: usize> Sync for crate::sync::percpu::CpuLocal<T, N> {}
