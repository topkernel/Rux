//! Deferred-release reference counting for fs objects.
//!
//! The reader-bank walk protocol (fs/dentry.rs) lets lock-free readers
//! hold raw pointers to dentries and inodes for the duration of a
//! WalkClaim. Its liveness rests on one rule: **no release may free
//! the object while a claim is alive**. `alloc::sync::Arc` cannot
//! uphold that rule — any plain drop that reaches zero frees
//! synchronously, and only the hand-picked mutator paths remembered
//! to park instead. That gap is the OH-boot path_lookup panic family
//! (2026-12-11): an Arc clone on freed-and-reused memory.
//!
//! The reference kernel closes this class at dput(): the final
//! release NEVER frees synchronously; it queues an RCU free. This
//! module is that shape: `DeferredArc` is layout- and API-compatible
//! with `alloc::sync::Arc` (repr(C) strong@0 / weak@8 / data@16, so
//! the existing raw-pointer adopt edges keep their arithmetic), but
//! the release that takes the strong count to zero hands the inner
//! allocation to the object type's retire queue. The queue drains
//! only when every reader bank reads zero — the same quiescence the
//! walk claims already provide.
//!
//! Weak semantics stay std-compatible: strong=0 makes `upgrade()`
//! return None; the object is really freed by the drain only after
//! the last user Weak is gone.

use alloc::vec::Vec;
use core::marker::PhantomData;
use core::mem;
use core::ops::Deref;
use core::sync::atomic::{fence, Ordering};

/// The layout twin of `alloc::sync::ArcInner` — the raw-pointer adopt
/// edges in fs/edges.rs increment the first word.
#[repr(C)]
pub struct DeferredArcInner<T> {
    pub strong: core::sync::atomic::AtomicUsize,
    pub weak: core::sync::atomic::AtomicUsize,
    pub data: T,
}

/// A queue-owned raw inner pointer: the retire vecs are statics, and
/// raw pointers are not Send by default. The queue owns each inner
/// exclusively between park and free, so the pointer travels like an
/// owned value.
pub struct DeferredPtr<T: DeferredFree>(pub *mut DeferredArcInner<T>, pub PhantomData<T>);
unsafe impl<T: DeferredFree + Send> Send for DeferredPtr<T> {}
unsafe impl<T: DeferredFree + Sync> Sync for DeferredPtr<T> {}

/// Process one drain batch for `T`: free every inner whose weak count
/// is the self-reference only (no live user Weaks), return (freed,
/// kept). ALL raw-pointer work lives here — the callers in fs/ keep
/// their forbid(unsafe_code) posture.
pub(crate) fn drain_batch<T: DeferredFree>(
    batch: Vec<*mut DeferredArcInner<T>>,
) -> (usize, Vec<*mut DeferredArcInner<T>>) {
    let mut freed = 0usize;
    let mut keep: Vec<*mut DeferredArcInner<T>> = Vec::new();
    for p in batch.into_iter() {
        // SAFETY: queue-owned inner, alive until the caller drops the
        // queue's ownership.
        let inner = unsafe { &*p };
        // Freeable ONLY when the queue holds the last strong reference
        // AND no user Weak is alive. A strong != 1 means an upgrade
        // (DeferredWeak::upgrade is not claim-protected) raced this
        // drain — the object is alive again, keep it; its next release
        // re-parks and a later drain finishes the job.
        if inner.strong.load(Ordering::Relaxed) != 1
            || inner.weak.load(Ordering::Relaxed) > 1
        {
            keep.push(p);
        } else {
            // SAFETY: the queue's reference is the only strong one,
            // weak == self-ref only, quiescence guaranteed by the
            // caller.
            unsafe { deferred_arc_free(p) };
            freed += 1;
        }
    }
    (freed, keep)
}

/// A type whose LAST strong release is deferred instead of freeing.
/// Implemented by Dentry (parks into DENTRY_RET_DENTRY) and Inode
/// (parks into DENTRY_RET_INODE); the queues drain under the walk
/// reader banks' quiescence.
pub trait DeferredFree: Sized {
    /// Called exactly once, when the strong count transitions to
    /// zero. The implementation must take ownership of `inner` (the
    /// full DeferredArcInner allocation, strong=0, weak>=1 with the
    /// self-reference held) and arrange for `deferred_arc_free` to
    /// run on it once no reader can be mid-read.
    fn defer_free(inner: *mut DeferredArcInner<Self>);

    /// Called when the last USER weak reference released (weak left
    /// at 1 = the self-reference only) — the object type nudges its
    /// drain so a parked inner whose user Weaks are gone actually
    /// frees.
    fn weak_released_notify();
}

/// The one-shot free the drain runs on a parked inner: drop the data
/// (cascading releases of children/inodes park THEIR inners — the
/// drain loops until the queues are empty) and deallocate the
/// allocation.
///
/// # Safety
/// `inner` must come from the retire queue: strong == 0, weak >= 1,
/// and no reader may hold a raw pointer into it (the caller
/// guarantees quiescence).
/// Take the queue's reference (1 -> 0) and run the real free.
/// Returns false when an upgrade raced the take — the inner is alive
/// again and the caller keeps it queued for a later drain.
pub unsafe fn deferred_arc_free<T: DeferredFree>(inner: *mut DeferredArcInner<T>) -> bool {
    if (*inner)
        .strong
        .compare_exchange(1, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    // Drop the data. A Dentry's Drop releases its child map and its
    // parent Arc — those cascading releases park their own inners;
    // the drain iterates until the queues are empty.
    let data = &mut (*inner).data as *mut T;
    core::ptr::drop_in_place(data);
    let layout = alloc::alloc::Layout::new::<DeferredArcInner<T>>();
    alloc::alloc::dealloc(inner as *mut u8, layout);
    true
}

/// Deferred-release strong reference. Clone/drop semantics mirror
/// `alloc::sync::Arc`; the underflow check matches (panic=abort).
pub struct DeferredArc<T: DeferredFree> {
    ptr: *mut DeferredArcInner<T>,
    _marker: PhantomData<T>,
}

// Same variance and thread-safety bounds as alloc::sync::Arc.
unsafe impl<T: DeferredFree + Sync + Send> Send for DeferredArc<T> {}
unsafe impl<T: DeferredFree + Sync + Send> Sync for DeferredArc<T> {}

impl<T: DeferredFree> DeferredArc<T> {
    fn inner(&self) -> &DeferredArcInner<T> {
        // SAFETY: the pointer is valid for reads for as long as this
        // reference is alive (the strong count owns it, and a strong
        // count >= 1 pins it against the drain).
        unsafe { &*self.ptr }
    }

    pub fn new(data: T) -> Self {
        let inner = DeferredArcInner {
            strong: core::sync::atomic::AtomicUsize::new(1),
            weak: core::sync::atomic::AtomicUsize::new(1),
            data,
        };
        let ptr = unsafe {
            let raw = alloc::alloc::alloc(alloc::alloc::Layout::new::<
                DeferredArcInner<T>,
            >()) as *mut DeferredArcInner<T>;
            if raw.is_null() {
                alloc::alloc::handle_alloc_error(alloc::alloc::Layout::new::<
                    DeferredArcInner<T>,
                >());
            }
            core::ptr::write(raw, inner);
            raw
        };
        DeferredArc {
            ptr,
            _marker: PhantomData,
        }
    }

    pub fn as_ptr(&self) -> *const T {
        // Arc::as_ptr returns the inner allocation pointer (strong at
        // +0) — the layout twin keeps this identical.
        self.ptr as *const T
    }

    /// # Safety
    /// `p` must be a pointer returned by `as_ptr`/`into_raw` whose
    /// strong count is >= 1 (the adopt edges increment under a walk
    /// claim).
    pub unsafe fn from_raw(p: *const T) -> Self {
        DeferredArc {
            ptr: p as *mut DeferredArcInner<T>,
            _marker: PhantomData,
        }
    }

    pub fn ptr_eq(a: &Self, b: &Self) -> bool {
        core::ptr::eq(a.ptr, b.ptr)
    }

    /// std Arc::get_mut equivalent: an exclusive handle when strong==1
    /// (and no user Weaks beyond the self-ref).
    pub fn get_mut(&mut self) -> Option<&mut T> {
        if self.strong_count() == 1
            && self.inner().weak.load(Ordering::Relaxed) <= 1
        {
            // SAFETY: the exclusive reference owns the data.
            Some(unsafe { &mut (*self.ptr).data })
        } else {
            None
        }
    }

    pub fn strong_count(&self) -> usize {
        self.inner().strong.load(Ordering::Relaxed)
    }

    /// Consume without running the release (the drain uses this on
    /// reconstruction paths).
    pub fn into_raw(self) -> *const T {
        let p = self.ptr;
        mem::forget(self);
        p as *const T
    }
}

impl<T: DeferredFree> Clone for DeferredArc<T> {
    fn clone(&self) -> Self {
        // Same increment and underflow check as alloc::sync::Arc —
        // cloning a dropped reference is UB; abort through the panic
        // handler (the oops printer names the site).
        let old = self.inner().strong.fetch_add(1, Ordering::Acquire);
        if old == 0 || old > isize::MAX as usize {
            panic!("deferred-arc strong count underflow/overflow");
        }
        DeferredArc {
            ptr: self.ptr,
            _marker: PhantomData,
        }
    }
}

impl<T: DeferredFree> Drop for DeferredArc<T> {
    fn drop(&mut self) {
        // The last release does NOT drop the count to zero and does
        // NOT free: restore the count to 1 (the RETIRE QUEUE now owns
        // this reference — the old retire-vec semantics) and hand the
        // inner over. The queue-held reference is what keeps an
        // adopt-from-parked safe: a reader reviving a parked inner
        // bumps 1->2, and ITS release (2->1) cannot re-park. Without
        // the revival, park(0) + adopt(0->1) + drop(1->0) parked the
        // SAME inner twice and the drain double-freed it — the slab
        // corruption behind the early-boot kfree spin wedge.
        if self.inner().strong.fetch_sub(1, Ordering::Release) == 1 {
            fence(Ordering::Acquire);
            self.inner()
                .strong
                .store(1, Ordering::Release);
            T::defer_free(self.ptr);
        }
    }
}

impl<T: DeferredFree> Deref for DeferredArc<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.inner().data
    }
}

impl<T: DeferredFree> AsRef<T> for DeferredArc<T> {
    fn as_ref(&self) -> &T {
        &self.inner().data
    }
}

/// Deferred-release weak reference (std-compatible semantics).
pub struct DeferredWeak<T: DeferredFree> {
    ptr: *mut DeferredArcInner<T>,
    _marker: PhantomData<T>,
}

unsafe impl<T: DeferredFree + Sync + Send> Send for DeferredWeak<T> {}
unsafe impl<T: DeferredFree + Sync + Send> Sync for DeferredWeak<T> {}

impl<T: DeferredFree> DeferredWeak<T> {
    /// std Weak::downgrade equivalent: strong >= 1 required.
    pub fn new_from_arc(a: &DeferredArc<T>) -> Self {
        a.inner().weak.fetch_add(1, Ordering::Relaxed);
        DeferredWeak {
            ptr: a.ptr,
            _marker: PhantomData,
        }
    }

    pub fn as_ptr(&self) -> *const T {
        self.ptr as *const T
    }

    pub fn upgrade(&self) -> Option<DeferredArc<T>> {
        // strong == 0 (parked or freed) never upgrades — std
        // semantics.
        let s = self.inner_ref().strong.load(Ordering::Acquire);
        if s == 0 {
            return None;
        }
        let old = self.inner_ref().strong.fetch_add(1, Ordering::Acquire);
        if old == 0 {
            // Lost the race with the last release: undo and fail.
            self.inner_ref().strong.fetch_sub(1, Ordering::AcqRel);
            return None;
        }
        Some(DeferredArc {
            ptr: self.ptr,
            _marker: PhantomData,
        })
    }

    fn inner_ref(&self) -> &DeferredArcInner<T> {
        // SAFETY: the weak count owns a reference to the allocation
        // (the park holds the self-reference until the drain runs,
        // and the drain runs only after the last user Weak dropped).
        unsafe { &*self.ptr }
    }
}

impl<T: DeferredFree> Clone for DeferredWeak<T> {
    fn clone(&self) -> Self {
        self.inner_ref().weak.fetch_add(1, Ordering::Relaxed);
        DeferredWeak {
            ptr: self.ptr,
            _marker: PhantomData,
        }
    }
}

impl<T: DeferredFree> Drop for DeferredWeak<T> {
    fn drop(&mut self) {
        // The self-reference keeps weak >= 1 while parked; when this
        // release leaves only the self-reference (weak == 1 after
        // the sub), the object may become freeable — nudge the drain.
        // (For strong >= 1 objects this is pure bookkeeping.)
        if self.inner_ref().weak.fetch_sub(1, Ordering::AcqRel) == 2 {
            T::weak_released_notify();
        }
    }
}
