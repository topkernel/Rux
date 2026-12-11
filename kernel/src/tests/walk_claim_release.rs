//! INV-VFS-WALK-4 contract test: a release that reaches the last
//! reference while a WalkClaim is held MUST defer the free.
//!
//! The reader-bank walk protocol (dentry.rs) lets lock-free readers
//! hold raw pointers to dentries and inodes; its liveness rests on
//! "no release frees the object while a claim is alive". The mutator
//! paths (remove_child, set_inode, ...) park the replaced object, but
//! a PLAIN last release (a file close, a cwd drop, any future code
//! path) freed synchronously — the OH-boot path_lookup panic family
//! (an Arc clone on freed-and-reused memory, 2026-12-11). The
//! reference kernel closes this class at the dput level: the final
//! release NEVER frees synchronously; it queues an RCU free.
//!
//! This test pins that contract without timing: single thread, the
//! claim is held across the release, and the deferred-release
//! counter must grow (the free is queued, not run). After the claim
//! drops and the drain runs, the queued free completes and the
//! counter returns to baseline.

use crate::fs::dentry::{DArc, WalkClaim, Dentry};

/// A fresh detached dentry: no parent, no map entry — its DArc is the
/// only strong reference, exactly the shape of a plain last release.
fn make_detached(name: &str) -> DArc {
    DArc::new(Dentry::new(alloc::string::String::from(name)))
}

/// How many deferred (parked) dentry releases are pending right now.
fn pending_deferred() -> usize {
    crate::fs::dentry::pending_deferred_releases()
}

#[test]
fn last_release_under_claim_defers_the_free() {
    let d = make_detached("defer-me");
    let raw = d.as_ptr();

    let claim = WalkClaim::acquire();
    let before = pending_deferred();

    // The last strong reference drops while the claim is alive. The
    // object must NOT be freed here — a banked reader may hold its
    // raw pointer (the memo slot / the inode mirror).
    drop(d);

    let after = pending_deferred();
    assert!(
        after > before,
        "last release under a live claim freed the object synchronously \
         (pending {} -> {}): a banked reader holding a raw pointer would \
         clone freed memory — the OH-boot path_lookup panic family",
        before,
        after
    );

    // The deferred object is still alive: the clone from the raw the
    // reader holds must return a valid Arc.
    let reborn = crate::fs::dentry::dentry_arc_from_raw(raw);
    assert_eq!(reborn.get_name(), "defer-me");
    drop(reborn);

    // Releasing the claim makes the reader bank quiescent; the drain
    // then completes the queued free and the counter settles back.
    drop(claim);
    crate::fs::dentry::drain_now_for_test();
    assert!(
        pending_deferred() <= before,
        "deferred releases did not complete after quiescence (pending {})",
        pending_deferred()
    );
}

#[test]
fn last_release_without_claim_may_defer_but_frees_after_drain() {
    // No reader is live: the release may park (the drain runs at the
    // next mutation) — the contract only requires that the object is
    // GONE after an explicit quiescent drain, and that nothing leaks.
    let before = pending_deferred();
    let d = make_detached("defer-me-2");
    let raw = d.as_ptr();
    drop(d);
    drop(claim_quiet());
    crate::fs::dentry::drain_now_for_test();
    assert!(
        pending_deferred() <= before,
        "deferred releases leaked across a quiescent drain (pending {})",
        pending_deferred()
    );
    // The raw must not be resurrectable after the real free: clone
    // from it is UB — covered by the red-zone handout validation
    // instead of an assert here.
    let _ = raw;
}

/// A claim acquire/drop pair with no reader work (drives the drain's
/// quiescence accounting the same way a real walk does).
fn claim_quiet() -> WalkClaim {
    WalkClaim::acquire()
}
