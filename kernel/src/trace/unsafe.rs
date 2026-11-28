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
    /// The live slot buffer, as a raw pointer (the caller passes it
    /// back to slot/slot_mut; passing it explicitly keeps one coherent
    /// buffer per read pass instead of re-loading the atomic per slot).
    #[inline]
    pub(super) fn buffer(&self) -> *mut TraceRecord {
        self.records.load(Ordering::SeqCst)
    }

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
