//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Property tests over the extracted sleeping-mutex protocol steps
//! (mutex_model.rs), with the checker the loom harness and the kani
//! proofs share. The kernel primitive parks on a wait queue (scheduler
//! machinery that cannot run under std); these cover the part the steps
//! decide:
//!   - the step invariants INV-M0..M4 on random owner words and callers,
//!   - which caller may take the lock (free, or handed to it),
//!   - INV-M5 through random disciplined sequences around the steps
//!     (guards, nesting level, owner word; the force-release).

use proptest::prelude::*;

use crate::sync::mutex_model::{
    is_owned, representable, step_violation, word, FLAG_HANDOFF, FLAG_PICKUP, FLAG_UNNAMED, FLAG_WAITERS, Guards, MutexState, Op, Step, Unlock, NPID,
};

/// An owner word the kernel can produce, with each flag combination on
/// an owner and the free word.
fn owner_word() -> impl Strategy<Value = usize> {
    (0u32..=NPID + 1, 0u8..8, any::<bool>())
        .prop_map(|(pid, flags, unnamed)| {
            if unnamed {
                FLAG_UNNAMED | (flags as usize & 1)
            } else {
                word(pid) | flags as usize
            }
        })
        .prop_filter("INV-M0", |w| representable(*w))
}

fn pid() -> impl Strategy<Value = u32> {
    0..=NPID + 1
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (pid(), any::<bool>()).prop_map(|(pid, handoff)| Op::Acquire { pid, handoff }),
        pid().prop_map(|pid| Op::Release { pid }),
        Just(Op::UnlockWord),
        pid().prop_map(|next| Op::Handoff { next }),
        pid().prop_map(|pid| Op::Exit { pid }),
    ]
}

proptest! {
    /// INV-M1..M4 for random owner words and callers.
    #[test]
    fn step_invariants_on_random_words(owner in owner_word(), pid in pid(), handoff in any::<bool>()) {
        assert_eq!(step_violation(owner, pid, handoff), None);
    }

    /// A free lock is taken by whoever asks; a lock another task owns is
    /// not taken without a pick-up pending for the caller.
    #[test]
    fn take_only_the_free_lock_or_the_pickup(
        owner in owner_word(),
        pid in pid(),
        handoff in any::<bool>(),
    ) {
        match MutexState::try_step(owner, pid, handoff) {
            Step::Recurse => assert!(MutexState::owns(owner, pid)),
            Step::Exchange { word: new, taken: true } => {
                assert!(!is_owned(owner) || (owner & FLAG_PICKUP != 0 && owner >> 8 == pid as usize));
                assert!(MutexState::owns(new, pid));
                assert_eq!(new & (FLAG_HANDOFF | FLAG_PICKUP), 0);
            }
            Step::Exchange { taken: false, .. } => {
                assert!(handoff && is_owned(owner));
            }
            Step::Fail => {}
        }
    }

    /// INV-M5 through random disciplined sequences: one guard per
    /// successful acquire, the owner's guards equal its nesting level,
    /// nobody else holds a guard.
    #[test]
    fn guards_follow_ownership(ops in prop::collection::vec(op(), 0..96)) {
        let mut g = Guards::new();
        assert_eq!(g.violation(), None);
        for op in ops {
            g.step(op);
            assert_eq!(g.violation(), None, "after {:?}", op);
        }
    }

    /// The hand-off of a lock whose first waiter demanded it always
    /// names a waiter with the pick-up bit, and that waiter then takes
    /// it whatever other callers do meanwhile.
    #[test]
    fn handed_lock_goes_to_the_chosen_waiter(
        owner in 1u32..=NPID,
        first in 1u32..=NPID,
        barger in pid(),
    ) {
        prop_assume!(owner != first);
        let mut st = MutexState::new();
        assert!(st.acquire(owner, false));
        // The first waiter links (the waiters bit follows the list),
        // cannot take it and demands the hand-off.
        assert!(!st.acquire(first, false));
        st.owner |= FLAG_WAITERS;
        assert!(!st.acquire(first, true));
        assert_eq!(st.owner, word(owner) | FLAG_WAITERS | FLAG_HANDOFF);
        // The owner's outer drop: the word stays; the hand-off names
        // the waiter.
        let released = st.release().unwrap();
        assert!(matches!(MutexState::unlock_step(released), Unlock::Handoff));
        st.owner = MutexState::handoff_step(released, first);
        assert_eq!(st.owner, word(first) | FLAG_WAITERS | FLAG_PICKUP);
        // Whoever asks meanwhile: only the chosen waiter takes it.
        if barger != first {
            assert!(!st.acquire(barger, false));
            assert!(!st.acquire(barger, true));
        }
        assert!(st.acquire(first, false));
        assert_eq!((st.owner, st.depth), (word(first) | FLAG_WAITERS, 1));
    }
}
