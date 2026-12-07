//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! VMA vm_ops open/close accounting (tests/vma_vmops.rs) and the DRM GEM
//! mapping-reference protocol built on it (INV-VMA-5).
//!
//! A VMA record that carries `vm_ops` holds one reference on the kernel
//! object whose pages it maps: `open` for every record that comes to
//! exist, `close` for every record that stops existing. Driven here on a
//! counting VmaOps through every structural operation of VmaManager
//! (add, remove, merge, split surgery, replace, clear, fork's copy,
//! drop), then through the DRM GEM hooks the protocol exists for — at
//! the table level and through the real mprotect/mlock/munmap surgery.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::mm::vma::{Vma, VmaFlags, VmaManager, VmaOps, VirtAddr};

static OPENS: AtomicUsize = AtomicUsize::new(0);
static CLOSES: AtomicUsize = AtomicUsize::new(0);
static OPEN_PRIV: AtomicUsize = AtomicUsize::new(0);
static CLOSE_PRIV: AtomicUsize = AtomicUsize::new(0);
/// Lowest live count ever seen right after a close.
static MIN_LIVE_AT_CLOSE: AtomicUsize = AtomicUsize::new(usize::MAX);

fn t_open(v: &Vma) {
    OPENS.fetch_add(1, Ordering::Relaxed);
    OPEN_PRIV.fetch_add(v.vm_private(), Ordering::Relaxed);
}

fn t_close(v: &Vma) {
    CLOSES.fetch_add(1, Ordering::Relaxed);
    CLOSE_PRIV.fetch_add(v.vm_private(), Ordering::Relaxed);
    let live = OPENS.load(Ordering::Relaxed) - CLOSES.load(Ordering::Relaxed);
    MIN_LIVE_AT_CLOSE.fetch_min(live, Ordering::Relaxed);
}

static TEST_OPS: VmaOps = VmaOps {
    open: t_open,
    close: t_close,
};

fn reset() {
    OPENS.store(0, Ordering::Relaxed);
    CLOSES.store(0, Ordering::Relaxed);
    OPEN_PRIV.store(0, Ordering::Relaxed);
    CLOSE_PRIV.store(0, Ordering::Relaxed);
    MIN_LIVE_AT_CLOSE.store(usize::MAX, Ordering::Relaxed);
}

/// References the callbacks account as live (opens minus closes).
fn live() -> usize {
    OPENS.load(Ordering::Relaxed) - CLOSES.load(Ordering::Relaxed)
}

fn hooked(start: usize, end: usize, private: usize) -> Vma {
    let mut v = Vma::new(VirtAddr::new(start), VirtAddr::new(end), VmaFlags::new());
    v.set_vm_ops(&TEST_OPS, private);
    v
}

fn plain(start: usize, end: usize) -> Vma {
    Vma::new(VirtAddr::new(start), VirtAddr::new(end), VmaFlags::new())
}

/// Records of `m` that carry vm_ops — what `live()` must equal.
fn hooked_records(m: &VmaManager) -> usize {
    m.iter().filter(|v| v.vm_ops().is_some()).count()
}

fn at(start: usize) -> VirtAddr {
    VirtAddr::new(start)
}

pub fn test_vma_vmops() {
    crate::tests::test_group_start("mm: VMA vm_ops open/close accounting (INV-VMA-5)");

    {
        // ---- one record: opened on add, closed on remove ---------------------
        reset();
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(hooked(0x1000, 0x3000, 7)).is_ok(), "vmops: hooked add");
        crate::test_assert!(live() == 1 && hooked_records(&m) == 1, "vmops: add opens once");
        crate::test_assert!(m.remove(at(0x1000)).is_ok(), "vmops: hooked remove");
        crate::test_assert!(live() == 0, "vmops: remove closes once");
        crate::test_assert!(
            OPEN_PRIV.load(Ordering::Relaxed) == 7 && CLOSE_PRIV.load(Ordering::Relaxed) == 7,
            "vmops: callbacks see the record's private word"
        );
    }

    {
        // ---- plain records never call back (counters carry over: still
        // exactly one open so far) ------------------------------------------
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(plain(0x1000, 0x3000)).is_ok(), "vmops: plain add");
        let _ = m.remove(at(0x1000));
        m.clear();
        crate::test_assert!(live() == 0 && OPENS.load(Ordering::Relaxed) == 1,
            "vmops: a record without vm_ops opens nothing");
    }

    {
        // ---- Vma::slice: a derived piece keeps vm_ops and the private word ----
        reset();
        let mut whole = hooked(0x10000, 0x14000, 3);
        whole.set_offset(0x5000);
        let piece = whole.slice(at(0x12000), at(0x13000));
        crate::test_assert!(
            piece.vm_ops().is_some()
                && piece.vm_private() == 3
                && piece.offset() == 0x5000 + 0x2000
                && piece.vma_type() == whole.vma_type()
                && piece.flags() == whole.flags()
                && piece.origin() == whole.origin(),
            "vmops: slice keeps every attribute, offset advanced by the piece's start"
        );
        let (a, b) = match whole.split(at(0x12000)) {
            Some(p) => p,
            None => {
                crate::tests::test_fail("vmops: split halves", "Vma::split refused a mid-range address");
                return;
            }
        };
        crate::test_assert!(
            a.vm_ops().is_some() && b.vm_ops().is_some() && a.vm_private() == 3 && b.vm_private() == 3,
            "vmops: split copies vm_ops and the private word"
        );

        // ---- split surgery: remove, then re-add both halves ------------------
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(whole).is_ok(), "vmops: split source add");
        crate::test_assert!(m.remove(at(0x10000)).is_ok(), "vmops: split remove");
        crate::test_assert!(live() == 0, "vmops: the removed record closed");
        crate::test_assert!(m.add(a).is_ok(), "vmops: split re-add");
        crate::test_assert!(m.add(b).is_ok(), "vmops: split re-add 2");
        crate::test_assert!(
            m.count() == 1 && live() == 1 && hooked_records(&m) == 1,
            "vmops: adjacent halves merge back into one record with one reference"
        );
    }

    {
        // ---- replace: the pieces open before the old record closes -----------
        reset();
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(hooked(0x20000, 0x23000, 5)).is_ok(), "vmops: replace source");
        let head = hooked(0x20000, 0x21000, 5);
        let tail = hooked(0x22000, 0x23000, 5);
        crate::test_assert!(
            m.replace(at(0x20000), &[head, tail]).is_ok(),
            "vmops: replace by the pieces around a hole"
        );
        crate::test_assert!(
            live() == 2 && hooked_records(&m) == 2,
            "vmops: the two pieces carry two references"
        );
        crate::test_assert!(
            MIN_LIVE_AT_CLOSE.load(Ordering::Relaxed) == 2,
            "vmops: the reference count never dipped below the pieces' references during replace"
        );
        crate::test_assert!(m.add(hooked(0x21000, 0x22000, 5)).is_ok(), "vmops: fill the hole");
        crate::test_assert!(
            m.count() == 1 && live() == 1,
            "vmops: filling the hole merges to one record with one reference"
        );
        crate::test_assert!(m.replace(at(0x20000), &[]).is_ok(), "vmops: replace by nothing");
        crate::test_assert!(live() == 0 && m.count() == 0, "vmops: replace by nothing is a remove");
    }

    {
        // ---- replace refuses a piece outside the old range, record untouched --
        reset();
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(hooked(0x30000, 0x32000, 6)).is_ok(), "vmops: replace refusal setup");
        let stray = hooked(0x31000, 0x33000, 6);
        crate::test_assert!(
            m.replace(at(0x30000), &[stray]).is_err(),
            "vmops: a piece reaching past the old record is refused"
        );
        crate::test_assert!(
            m.count() == 1 && live() == 1 && hooked_records(&m) == 1,
            "vmops: the refused replace left the record and its reference in place"
        );
        crate::test_assert!(m.remove(at(0x30000)).is_ok() && live() == 0, "vmops: refusal cleanup");
    }

    {
        // ---- merge: the absorbed mapping never becomes a record --------------
        reset();
        let mut m = VmaManager::new();
        crate::test_assert!(m.add(hooked(0x40000, 0x41000, 5)).is_ok(), "vmops: merge first");
        crate::test_assert!(m.add(hooked(0x41000, 0x42000, 5)).is_ok(), "vmops: merge second");
        crate::test_assert!(
            m.count() == 1 && live() == 1,
            "vmops: same vm_ops + private word adjacent: one record, one reference"
        );
        crate::test_assert!(m.add(hooked(0x42000, 0x43000, 6)).is_ok(), "vmops: other object");
        crate::test_assert!(
            m.count() == 2 && live() == 2 && hooked_records(&m) == 2,
            "vmops: a different private word is a different object: never merged"
        );
        crate::test_assert!(m.add(plain(0x43000, 0x44000)).is_ok(), "vmops: plain neighbour");
        crate::test_assert!(
            m.count() == 3 && live() == 2,
            "vmops: a plain neighbour is not absorbed into a hooked record"
        );
        crate::test_assert!(m.remove(at(0x40000)).is_ok() && m.remove(at(0x42000)).is_ok(),
            "vmops: merge removes");
        crate::test_assert!(live() == 0, "vmops: merged record closes once");
    }

    {
        // ---- clear and drop close what is left -------------------------------
        reset();
        let mut m = VmaManager::new();
        for (s, e, p) in [(0x50000, 0x51000, 1), (0x60000, 0x61000, 2), (0x70000, 0x71000, 3)] {
            crate::test_assert!(m.add(hooked(s, e, p)).is_ok(), "vmops: clear setup");
        }
        crate::test_assert!(live() == 3, "vmops: three records before clear");
        m.clear();
        crate::test_assert!(live() == 0, "vmops: clear closes every record");
        crate::test_assert!(m.add(hooked(0x80000, 0x81000, 4)).is_ok(), "vmops: drop setup");
        crate::test_assert!(m.add(hooked(0x90000, 0x91000, 5)).is_ok(), "vmops: drop setup 2");
        crate::test_assert!(live() == 2, "vmops: two records before drop");
        drop(m);
        crate::test_assert!(live() == 0, "vmops: dropping the manager closes its records");
    }

    {
        // ---- fork's copy: every record re-added opens again ------------------
        reset();
        let mut parent = VmaManager::new();
        crate::test_assert!(parent.add(hooked(0xA0000, 0xA1000, 9)).is_ok(), "vmops: fork parent");
        crate::test_assert!(parent.add(hooked(0xB0000, 0xB1000, 9)).is_ok(), "vmops: fork parent 2");
        let mut child = VmaManager::new();
        for v in parent.iter() {
            // The replay hands the parent's whole record over (Vma is Copy).
            crate::test_assert!(child.add(*v).is_ok(), "vmops: fork child copy");
        }
        crate::test_assert!(live() == 4, "vmops: the child's records hold their own references");
        drop(child);
        crate::test_assert!(live() == 2, "vmops: the parent's survive the child");
        drop(parent);
        crate::test_assert!(live() == 0, "vmops: fork balanced at the end");
    }
}

/// Let the grace interval pass. The suite runs with the timer interrupt
/// disabled - nothing advances jiffies - so the counter is moved by the
/// test hook (the tcp-karn control's convention), not by waiting.
fn pass_grace() {
    crate::drivers::timer::test_advance_jiffies(crate::drivers::drm::RETIRE_GRACE_JIFFIES + 2);
}

/// A VMA record showing GEM `id`.
fn showing(id: u32) -> Vma {
    let mut v = Vma::new(VirtAddr::new(0x1000), VirtAddr::new(0x2000), VmaFlags::new());
    v.set_vm_ops(&crate::drivers::drm::GEM_VM_OPS, id as usize);
    v
}

pub fn test_drm_gem_mapping_refs() {
    use alloc::sync::Arc;
    use crate::drivers::drm::{gem_close, gem_create, gem_debug_state, gem_retire_pending, GEM_VM_OPS};

    crate::tests::test_group_start("drivers/drm: a GEM outlives every mapping (INV-VMA-5)");

    // ---- close with no mapping: released after the grace -----------------
    let g = gem_create(8192).ok().unwrap();
    let id = g.id;
    let gone = Arc::downgrade(&g);
    drop(g);
    crate::test_assert!(gem_close(id) == 0, "gem: close with no mapping succeeds");
    crate::test_assert!(
        gem_debug_state(id) == Some((0, true, 1)),
        "gem: closed and unmapped, the table the only owner"
    );
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_some(), "gem: not released inside the grace");
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(
        gem_debug_state(id).is_none() && gone.upgrade().is_none(),
        "gem: released after the grace"
    );

    // ---- close while mapped: kept for the mapping alone ------------------
    let g = gem_create(8192).ok().unwrap();
    let id = g.id;
    let gone = Arc::downgrade(&g);
    drop(g);
    (GEM_VM_OPS.open)(&showing(id));
    crate::test_assert!(gem_close(id) == 0, "gem: close succeeds while mapped");
    crate::test_assert!(gem_debug_state(id) == Some((1, true, 1)), "gem: closed, one mapping");
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_some(), "gem: a mapped object is never a retire candidate");
    (GEM_VM_OPS.close)(&showing(id));
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_some(),
        "gem: inside the grace interval the entry stays (split surgery re-adds records)");
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(
        gem_debug_state(id).is_none() && gone.upgrade().is_none(),
        "gem: last unmap + grace retires the closed handle"
    );

    // ---- fork shape: one record per mapping, retired after the last ------
    let g = gem_create(8192).ok().unwrap();
    let id = g.id;
    drop(g);
    (GEM_VM_OPS.open)(&showing(id));
    (GEM_VM_OPS.open)(&showing(id));
    crate::test_assert!(gem_close(id) == 0, "gem: fork-shape close");
    (GEM_VM_OPS.close)(&showing(id));
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id) == Some((1, true, 1)), "gem: one live mapping keeps a closed handle");
    (GEM_VM_OPS.close)(&showing(id));
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_none(), "gem: retired only after the last mapping");

    // ---- a re-map inside the grace cancels the retirement ----------------
    let g = gem_create(8192).ok().unwrap();
    let id = g.id;
    drop(g);
    (GEM_VM_OPS.open)(&showing(id));
    crate::test_assert!(gem_close(id) == 0, "gem: remap close");
    (GEM_VM_OPS.close)(&showing(id));
    (GEM_VM_OPS.open)(&showing(id));
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id) == Some((1, true, 1)), "gem: re-mapped inside the grace: kept");
    (GEM_VM_OPS.close)(&showing(id));
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_none(), "gem: then retired");

    // ---- another holder (prime fd, framebuffer) delays the retirement ---
    let g = gem_create(8192).ok().unwrap();
    let id = g.id;
    let gone = Arc::downgrade(&g);
    (GEM_VM_OPS.open)(&showing(id));
    crate::test_assert!(gem_close(id) == 0, "gem: holder close");
    (GEM_VM_OPS.close)(&showing(id));
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(
        gem_debug_state(id) == Some((0, true, 2)),
        "gem: a holder besides the table keeps the entry (it can still map through it)"
    );
    drop(g);
    gem_retire_pending();
    crate::test_assert!(
        gem_debug_state(id).is_none() && gone.upgrade().is_none(),
        "gem: last holder gone: the entry and the object are released"
    );

    // ---- closing an unknown handle is still EINVAL -----------------------
    crate::test_assert!(gem_close(u32::MAX) == -22, "gem: unknown handle EINVAL");
}

/// Drive a hooked mapping of the test task through the real VMA surgery
/// (a partial munmap, mprotect, mlock/munlock): every surviving piece
/// must keep its reference on the GEM.
pub fn test_drm_gem_mapping_survives_surgery() {
    use crate::drivers::drm::{gem_close, gem_create, gem_debug_state, gem_retire_pending, GEM_VM_OPS};
    use crate::syscall::memory::{sys_mlock, sys_mmap, sys_mprotect, sys_munmap, sys_munlock};

    crate::tests::test_group_start("drivers/drm: a GEM mapping keeps its reference through VMA surgery (INV-VMA-5)");

    let Some(mm) = crate::sched::current().and_then(|t| t.address_space_arc()) else {
        crate::tests::test_skip("gem surgery", "the test task has no address space");
        return;
    };
    const PAGE: usize = 4096;
    let base = sys_mmap([0, (3 * PAGE) as u64, 0x3, 0x22, !0u64, 0]);
    if base <= 0 || base == -1 {
        crate::tests::test_skip("gem surgery", "no VMA context in test");
        return;
    }
    let base = base as usize;

    let g = gem_create(3 * PAGE).ok().unwrap();
    let id = g.id;
    drop(g);

    // Stamp the mapping the way the GEM mmap path does: the record
    // carries the object's id and takes one reference.
    let stamped = {
        let mut mgr = mm.vma_write();
        match mgr.get_mut(VirtAddr::new(base)) {
            Some(v) => {
                v.set_vm_ops(&GEM_VM_OPS, id as usize);
                let v: &Vma = v;
                (GEM_VM_OPS.open)(v);
                true
            }
            None => false,
        }
    };
    if !stamped {
        crate::tests::test_fail("gem surgery", "the fresh mapping has no record");
        return;
    }
    crate::test_assert!(gem_debug_state(id) == Some((1, false, 1)), "surgery: one mapping, one reference");

    // A partial munmap leaves head and tail: two records, two references.
    crate::test_assert!(sys_munmap([base as u64 + PAGE as u64, PAGE as u64, 0, 0, 0, 0]) == 0,
        "surgery: partial munmap");
    crate::test_assert!(gem_debug_state(id) == Some((2, false, 1)),
        "surgery: head and tail keep a reference each");

    // mprotect on the head piece re-derives the covered record.
    crate::test_assert!(sys_mprotect([base as u64, PAGE as u64, 0x1, 0, 0, 0]) == 0,
        "surgery: mprotect the head");
    crate::test_assert!(gem_debug_state(id) == Some((2, false, 1)),
        "surgery: the re-derived head piece keeps its reference");

    // mlock splits the tail's flag; munlock clears it.
    let tail = base as u64 + 2 * PAGE as u64;
    if sys_mlock([tail, PAGE as u64, 0, 0, 0, 0]) == 0 {
        crate::test_assert!(gem_debug_state(id) == Some((2, false, 1)),
            "surgery: mlock keeps the references");
        crate::test_assert!(sys_munlock([tail, PAGE as u64, 0, 0, 0, 0]) == 0, "surgery: munlock");
        crate::test_assert!(gem_debug_state(id) == Some((2, false, 1)),
            "surgery: munlock keeps the references");
    } else {
        crate::tests::test_skip("gem surgery mlock", "mlock refused in the test context");
    }

    // Everything unmapped: no reference left; the close then retires it.
    crate::test_assert!(sys_munmap([base as u64, (3 * PAGE) as u64, 0, 0, 0, 0]) == 0,
        "surgery: unmap the rest");
    crate::test_assert!(gem_debug_state(id) == Some((0, false, 1)), "surgery: no reference left");
    crate::test_assert!(gem_close(id) == 0, "surgery: close");
    pass_grace();
    gem_retire_pending();
    crate::test_assert!(gem_debug_state(id).is_none(), "surgery: released after the grace");
}
