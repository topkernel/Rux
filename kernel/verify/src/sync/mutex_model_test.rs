//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Fast deterministic tests over the extracted sleeping-mutex protocol
//! steps (mutex_model.rs). These run in the plain `cargo test` suite
//! (no kani, no loom): the invariant table INV-M1..M4 on a table of
//! owner words, the step table of each function, and the hand-off
//! sequence of 2026-12-19 twice, in the protocol the kernel had, where
//! it strands the lock, and in the kernel's, where the lock is
//! delivered. The loom harness (mutex_loom.rs) checks the kernel's
//! protocol under every interleaving; kani (mutex_kani.rs) proves the
//! step invariants for every owner word.

use std::collections::VecDeque;

use super::mutex_model::{
    handoff_violation, legacy, representable, step_violation, try_violation, unlock_violation, Guards, MutexState, Op,
    Step, Unlock,
};

#[test]
fn unrepresentable_words_are_refused_by_the_table_builder() {
    use super::mutex_model::is_owned;
    // The hand-off and the pick-up bit together, on any owner.
    assert!(!representable(word(OWNER) | FLAG_HANDOFF | FLAG_PICKUP));
    // A queue bit on a word without an owner.
    assert!(!representable(FLAG_HANDOFF));
    assert!(!representable(FLAG_PICKUP));
    assert!(!representable(FLAG_UNNAMED | FLAG_PICKUP));
    // An owner without a task that also has a pid.
    assert!(!representable(FLAG_UNNAMED | word(OWNER)));
    // A waiter may demand the hand-off from an owner without a task.
    assert!(representable(FLAG_UNNAMED | FLAG_HANDOFF));
    assert!(!representable(1usize << (PID_SHIFT + 32)));
    // A bit between the flags and the pid (kani found this one).
    assert!(!representable(0x10));
    assert!(!representable(0x11));
    assert!(representable(0));
    assert!(representable(FLAG_WAITERS));
    assert!(representable(word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF));
    assert!(representable(word(WAITER) | FLAG_PICKUP));
    assert!(is_owned(FLAG_UNNAMED));
}

const OWNER: u32 = 1;
const WAITER: u32 = 2;
const NEWCOMER: u32 = 3;
const FLAG_WAITERS: usize = 1;
const FLAG_HANDOFF: usize = 2;
const FLAG_PICKUP: usize = 4;
const FLAG_UNNAMED: usize = 8;
const PID_SHIFT: usize = 8;

fn word(pid: u32) -> usize {
    (pid as usize) << 8
}

/// INV-M1..M4 on one owner word, for one caller (the checker the loom
/// harness and the kani proofs share).
fn check_step(owner: usize, pid: u32, handoff: bool) {
    assert_eq!(
        super::mutex_model::step_violation(owner, pid, handoff),
        None,
        "owner {owner:#x}, pid {pid}, handoff {handoff}"
    );
}

/// A table of the owner words the kernel can produce (INV-M0): free,
/// with the waiters bit, owned without a task, and owned by each pid
/// with each flag combination.
fn words() -> Vec<usize> {
    let mut v = vec![0, FLAG_WAITERS];
    for flags in 0..8 {
        v.push(FLAG_UNNAMED | flags);
    }
    for pid in [OWNER, WAITER, NEWCOMER] {
        for flags in 0..8 {
            v.push(word(pid) | flags);
        }
    }
    // INV-M0: the hand-off and the pick-up bit never together.
    v.retain(|w| representable(*w));
    assert!(v.contains(&(word(OWNER) | FLAG_HANDOFF)) && v.contains(&(word(OWNER) | FLAG_PICKUP)));
    v
}

/// INV-M1..M4 hold for every caller and every owner word the kernel can
/// produce; the table builder refuses the words it cannot.
#[test]
fn step_invariants_hold_on_the_word_table() {
    for owner in words() {
        for pid in [0, OWNER, WAITER, NEWCOMER, 9] {
            check_step(owner, pid, false);
            check_step(owner, pid, true);
        }
    }
}

/// The step table of the try: free, taken; held by another, refused;
/// held by the caller, nested.
#[test]
fn try_step_table() {
    use Step::*;
    assert_eq!(MutexState::try_step(0, OWNER, false), Exchange { word: word(OWNER), taken: true });
    assert_eq!(
        MutexState::try_step(FLAG_WAITERS, OWNER, false),
        Exchange { word: word(OWNER) | FLAG_WAITERS, taken: true }
    );
    assert_eq!(MutexState::try_step(word(OWNER), WAITER, false), Fail);
    assert_eq!(MutexState::try_step(word(OWNER), OWNER, false), Recurse);
    assert_eq!(MutexState::try_step(word(OWNER) | FLAG_WAITERS, OWNER, true), Recurse);
}

/// The first waiter that cannot take the lock demands it; a second
/// demand is refused; a demand on a lock nobody owns takes it.
#[test]
fn first_waiter_demands_the_handoff() {
    use Step::*;
    assert_eq!(
        MutexState::try_step(word(OWNER) | FLAG_WAITERS, WAITER, true),
        Exchange { word: word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF, taken: false }
    );
    assert_eq!(MutexState::try_step(word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF, WAITER, true), Fail);
    assert_eq!(
        MutexState::try_step(FLAG_WAITERS, WAITER, true),
        Exchange { word: word(WAITER) | FLAG_WAITERS, taken: true }
    );
}

/// After a hand-off only the chosen waiter takes the lock; it clears
/// the pick-up bit and starts at nesting level one.
#[test]
fn pickup_is_reserved_for_the_chosen_waiter() {
    use Step::*;
    let handed = word(WAITER) | FLAG_WAITERS | FLAG_PICKUP;
    assert_eq!(MutexState::try_step(handed, OWNER, false), Fail);
    assert_eq!(MutexState::try_step(handed, OWNER, true), Fail);
    assert_eq!(MutexState::try_step(handed, WAITER, false), Exchange { word: word(WAITER) | FLAG_WAITERS, taken: true });
    let mut st = MutexState::new();
    st.owner = handed;
    assert!(st.acquire(WAITER, false));
    assert_eq!((st.owner, st.depth), (word(WAITER) | FLAG_WAITERS, 1));
}

/// An owner without a task: the unnamed bit marks the lock as taken
/// for a caller without a pid, and such a caller nests.
#[test]
fn unnamed_owner() {
    use Step::*;
    assert_eq!(MutexState::try_step(0, 0, false), Exchange { word: FLAG_UNNAMED, taken: true });
    assert_eq!(MutexState::try_step(FLAG_UNNAMED, 0, false), Recurse);
    assert_eq!(MutexState::try_step(FLAG_UNNAMED, OWNER, false), Fail);
    assert!(MutexState::owns(FLAG_UNNAMED, 0));
    assert!(!MutexState::owns(0, 0));
}

/// The unlock: a plain owner frees the word and keeps the waiters bit;
/// with the hand-off bit set the word is left alone.
#[test]
fn unlock_step_table() {
    assert_eq!(MutexState::unlock_step(word(OWNER)), Unlock::Release { word: 0, waiters: false });
    assert_eq!(
        MutexState::unlock_step(word(OWNER) | FLAG_WAITERS),
        Unlock::Release { word: FLAG_WAITERS, waiters: true }
    );
    assert_eq!(MutexState::unlock_step(word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF), Unlock::Handoff);
}

/// The hand-off keeps the waiters bit, names the new owner with the
/// pick-up bit, and frees the lock when no waiter is left.
#[test]
fn handoff_step_table() {
    assert_eq!(
        MutexState::handoff_step(word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF, WAITER),
        word(WAITER) | FLAG_WAITERS | FLAG_PICKUP
    );
    assert_eq!(MutexState::handoff_step(word(OWNER) | FLAG_WAITERS | FLAG_HANDOFF, 0), FLAG_WAITERS);
}

/// A nested release only drops a level; the lock is released on the
/// drop from one, and the depth follows a fresh take.
#[test]
fn nesting_levels() {
    let mut st = MutexState::new();
    assert!(st.acquire(OWNER, false));
    assert!(st.acquire(OWNER, false));
    assert_eq!(st.depth, 2);
    assert_eq!(st.release(), None);
    assert_eq!(st.depth, 1);
    assert!(st.owned());
    // The outer drop hands the unlock its word; the exchange frees it.
    let owner = st.release().unwrap();
    assert_eq!(MutexState::unlock_step(owner), Unlock::Release { word: 0, waiters: false });
    st.owner = 0;
    assert_eq!(st.depth, 0);
    assert_eq!(st.release(), None);
    assert!(!st.owned());
}

/// The wake of the legacy protocol's release: the first entry of the
/// queue is woken and leaves the queue to run its loop. Returns the
/// wake count (`wake_up_one`).
fn legacy_wake_one(queue: &mut VecDeque<u32>) -> usize {
    if queue.pop_front().is_some() {
        1
    } else {
        0
    }
}

/// The strand of 2026-12-19, step by step, in the protocol the kernel
/// had (docs/test/2026-12-19-sleep-mutex-handoff.md). The owner is in
/// a nested section. Its inner release wakes the first waiter although
/// it still holds the lock; that waiter's token spend fails and it is
/// off the queue, about to register again. The outer release lands in
/// that moment: the queue is empty, its wake is dropped and only the
/// hand-off epoch moves. A newcomer that arrives now is refused by the
/// gate (the woken waiter is still counted); both register with
/// snapshots taken after the move, and with two waiters counted neither
/// may take the free lock. Both park. No owner is left, and the release
/// is the protocol's only waker.
#[test]
fn legacy_protocol_strands_the_woken_waiter_and_a_newcomer() {
    let mut st = legacy::TokenMutexState::new();
    let mut queue = VecDeque::new();

    // The owner enters a nested section.
    assert!(st.try_acquire_or_recurse_fair(OWNER));
    assert!(st.try_acquire_or_recurse_fair(OWNER));
    assert_eq!(st.depth, 2);
    // A waiter is refused, counted and parked.
    assert!(!st.try_acquire_or_recurse_fair(WAITER));
    let mut waiter_counted = false;
    assert!(!st.register_and_recheck(WAITER, &mut waiter_counted, st.handoff_epoch));
    queue.push_back(WAITER);
    assert_eq!((st.locked, st.waiters), (true, 1));

    // The inner release wakes the first waiter; the owner still holds
    // the lock.
    st.release_outermost();
    assert_eq!(st.locked, true);
    assert_eq!(legacy_wake_one(&mut queue), 1);
    // The woken waiter spends its token: the lock is held, so it fails.
    // The waiter is off the queue, before its next registration.
    assert!(!st.try_acquire_wake_token(WAITER));

    // The outer release finds the queue empty: the wake is dropped,
    // the epoch moves.
    st.release_outermost();
    assert_eq!(legacy_wake_one(&mut queue), 0);
    st.note_dropped_handoff();
    assert_eq!((st.locked, st.waiters, st.handoff_epoch), (false, 1, 1));

    // A newcomer arrives: refused by the gate, then counted.
    assert!(!st.try_acquire_or_recurse_fair(NEWCOMER));
    let mut newcomer_counted = false;
    assert!(!st.register_and_recheck(NEWCOMER, &mut newcomer_counted, st.handoff_epoch));
    queue.push_back(NEWCOMER);
    // The woken waiter registers again; its snapshot is the new epoch.
    assert!(!st.register_and_recheck(WAITER, &mut waiter_counted, st.handoff_epoch));
    queue.push_back(WAITER);

    assert!(st.stranded(), "the lock is free with waiters counted");
    assert_eq!((st.locked, st.owner, st.waiters, st.handoff_epoch), (false, 0, 2, 1));
    assert_eq!(queue, VecDeque::from([NEWCOMER, WAITER]));
    // Both waiters are counted, neither holds a token, and nobody owns
    // the lock: no release will ever run.
    assert!(waiter_counted && newcomer_counted);
    assert!(!st.locked);
}

/// The control of the legacy test: the woken waiter alone is rescued.
/// Without the newcomer its registration is the only one counted
/// (`waiters == 1`), and it takes the free lock.
#[test]
fn legacy_protocol_rescues_the_woken_waiter_when_it_is_alone() {
    let mut st = legacy::TokenMutexState::new();
    let mut queue = VecDeque::new();
    assert!(st.try_acquire_or_recurse_fair(OWNER));
    assert!(st.try_acquire_or_recurse_fair(OWNER));
    assert!(!st.try_acquire_or_recurse_fair(WAITER));
    let mut waiter_counted = false;
    assert!(!st.register_and_recheck(WAITER, &mut waiter_counted, st.handoff_epoch));
    queue.push_back(WAITER);
    st.release_outermost();
    assert_eq!(legacy_wake_one(&mut queue), 1);
    assert!(!st.try_acquire_wake_token(WAITER));
    st.release_outermost();
    assert_eq!(legacy_wake_one(&mut queue), 0);
    st.note_dropped_handoff();
    // No newcomer is counted: the woken waiter registers alone.
    assert!(st.register_and_recheck(WAITER, &mut waiter_counted, st.handoff_epoch));
    assert_eq!((st.locked, st.owner, st.waiters), (true, WAITER, 0));
}

/// The same sequence in the kernel's protocol: the inner release wakes
/// nobody; the outer release frees the lock and wakes the first waiter.
/// A newcomer takes the free lock before that waiter runs; the waiter
/// cannot take it, is the first in the list and demands the hand-off;
/// the newcomer's release then does not free the lock, it hands the
/// lock over to the waiter.
#[test]
fn kernel_protocol_delivers_the_lock_in_the_same_steps() {
    use Step::*;
    let mut st = MutexState::new();
    let mut queue = VecDeque::new();

    // The owner enters a nested section.
    assert!(st.acquire(OWNER, false));
    assert!(st.acquire(OWNER, false));
    assert_eq!(st.depth, 2);
    // The waiter is refused and queued; the waiters bit follows the list.
    assert!(!st.acquire(WAITER, false));
    queue.push_back(WAITER);
    st.owner |= FLAG_WAITERS;

    // The inner release wakes nobody: the lock is still held.
    assert_eq!(st.release(), None);
    assert_eq!(queue, VecDeque::from([WAITER]));
    assert_eq!(st.owner, word(OWNER) | FLAG_WAITERS);

    // The outer release frees the word and wakes the first waiter.
    let owner = st.release().unwrap();
    let Unlock::Release { word: free, waiters } = MutexState::unlock_step(owner) else {
        panic!("no hand-off was demanded");
    };
    assert!(waiters);
    st.owner = free;
    assert_eq!(queue.pop_front(), Some(WAITER));

    // The newcomer takes the free lock before the woken waiter runs.
    assert!(st.acquire(NEWCOMER, false));
    // The woken waiter cannot take it, is the first in the list and
    // demands the hand-off.
    assert!(!st.acquire(WAITER, false));
    assert!(!st.acquire(WAITER, true));
    assert_eq!(st.owner, word(NEWCOMER) | FLAG_WAITERS | FLAG_HANDOFF);
    queue.push_front(WAITER);

    // The newcomer's release does not free the lock: it hands the lock
    // over to the first waiter, which is woken again.
    let owner = st.release().unwrap();
    assert_eq!(MutexState::unlock_step(owner), Unlock::Handoff);
    st.owner = MutexState::handoff_step(owner, WAITER);
    assert_eq!(st.owner, word(WAITER) | FLAG_WAITERS | FLAG_PICKUP);
    assert_eq!(queue.pop_front(), Some(WAITER));

    // Only the chosen waiter takes it now.
    assert!(!st.acquire(NEWCOMER, false));
    assert!(st.acquire(WAITER, false));
    assert_eq!((st.owner, st.depth), (word(WAITER) | FLAG_WAITERS, 1));
    assert!(MutexState::owns(st.owner, WAITER));
}

/// The kernel's protocol when nobody barges: the woken first waiter
/// takes the free lock directly, and the word is left clean.
#[test]
fn kernel_protocol_first_waiter_takes_the_released_lock() {
    let mut st = MutexState::new();
    let mut queue = VecDeque::new();
    assert!(st.acquire(OWNER, false));
    assert!(!st.acquire(WAITER, false));
    queue.push_back(WAITER);
    st.owner |= FLAG_WAITERS;
    let Unlock::Release { word: free, waiters: true } = MutexState::unlock_step(st.release().unwrap()).clone()
    else {
        panic!("no hand-off was demanded");
    };
    st.owner = free;
    assert_eq!(queue.pop_front(), Some(WAITER));
    assert!(st.acquire(WAITER, false));
    // The last waiter leaves the list: the queue bits go with it.
    st.owner &= !(FLAG_WAITERS | FLAG_HANDOFF | FLAG_PICKUP);
    assert_eq!((st.owner, st.depth), (word(WAITER), 1));
    assert_eq!(MutexState::unlock_step(st.release().unwrap()), Unlock::Release { word: 0, waiters: false });
}

/// The checker is not vacuous: the step a planted bug would produce is
/// a named violation.
#[test]
fn the_step_checker_names_planted_steps() {
    use Step::*;
    let held = word(OWNER) | FLAG_WAITERS;
    // A pick-up that lets a second waiter through.
    let pickup = word(WAITER) | FLAG_WAITERS | FLAG_PICKUP;
    assert_eq!(step_violation(pickup, NEWCOMER, false), None);
    assert_eq!(
        try_violation(pickup, NEWCOMER, Exchange { word: word(NEWCOMER) | FLAG_WAITERS, taken: true }),
        Some("INV-M2: a second caller got past a pending pick-up")
    );
    // A take over a lock another task owns.
    assert_eq!(
        try_violation(held, WAITER, Exchange { word: word(WAITER) | FLAG_WAITERS, taken: true }),
        Some("INV-M2: a take over a lock another task owns")
    );
    // A take that leaves the hand-off bit, or another pid.
    assert_eq!(
        try_violation(FLAG_WAITERS, WAITER, Exchange { word: word(WAITER) | FLAG_HANDOFF, taken: true }),
        Some("INV-M1: bits of a pending hand-off left after the take")
    );
    assert_eq!(
        try_violation(0, WAITER, Exchange { word: word(OWNER), taken: true }),
        Some("INV-M1: the caller is not the owner after the take")
    );
    // Recursion for a non-owner; a demand that frees the owner.
    assert_eq!(try_violation(held, WAITER, Recurse), Some("INV-M1: recursion offered to a task that does not own the lock"));
    assert_eq!(
        try_violation(held, WAITER, Exchange { word: FLAG_WAITERS | FLAG_HANDOFF, taken: false }),
        Some("INV-M2: a demand changed the owner")
    );
    // A release word that keeps the pid or a queue bit.
    assert_eq!(
        unlock_violation(held, Unlock::Release { word: word(OWNER) | FLAG_WAITERS, waiters: true }),
        Some("INV-M3: the release word keeps bits")
    );
    assert_eq!(
        unlock_violation(held, Unlock::Release { word: FLAG_WAITERS, waiters: false }),
        Some("INV-M3: the waiters flag disagrees with the release word")
    );
    // A hand-off that names another waiter or keeps the pick-up for
    // nobody.
    assert_eq!(
        handoff_violation(held | FLAG_HANDOFF, WAITER, word(NEWCOMER) | FLAG_WAITERS | FLAG_PICKUP),
        Some("INV-M4: another pid in the hand-off word")
    );
    assert_eq!(
        handoff_violation(held | FLAG_HANDOFF, 0, FLAG_WAITERS | FLAG_PICKUP),
        Some("INV-M4: the pick-up bit of the hand-off word")
    );
    assert_eq!(
        handoff_violation(held | FLAG_HANDOFF, WAITER, word(WAITER) | FLAG_PICKUP),
        Some("INV-M4: the hand-off lost the waiters bit")
    );
}

/// INV-M5 over disciplined operations: one guard per successful acquire,
/// the guards of the owner equal its nesting level, a task without the
/// lock holds no guard, also through the force-release and the hand-off.
#[test]
fn guards_follow_ownership_through_release_handoff_and_exit() {
    use Op::*;
    let mut g = Guards::new();
    assert_eq!(g.violation(), None);
    // The owner nests twice.
    g.step(Acquire { pid: OWNER, handoff: false });
    g.step(Acquire { pid: OWNER, handoff: false });
    assert_eq!((g.guards[OWNER as usize], g.st.depth), (2, 2));
    // A waiter is refused and demands the hand-off.
    g.step(Acquire { pid: WAITER, handoff: false });
    g.step(Acquire { pid: WAITER, handoff: true });
    assert_eq!(g.st.owner, word(OWNER) | FLAG_HANDOFF);
    assert_eq!(g.violation(), None);
    // The owner leaves both levels; the second drop's unlock does not
    // free the word.
    g.step(Release { pid: OWNER });
    assert_eq!((g.guards[OWNER as usize], g.st.depth), (1, 1));
    g.step(Release { pid: OWNER });
    assert_eq!((g.guards[OWNER as usize], g.st.depth), (0, 0));
    assert_eq!(g.st.owner, word(OWNER) | FLAG_HANDOFF);
    assert_eq!(g.violation(), None);
    g.step(UnlockWord);
    assert_eq!(g.st.owner, word(OWNER) | FLAG_HANDOFF);
    // The hand-off makes the waiter the owner; it takes the lock.
    g.step(Handoff { next: WAITER });
    assert_eq!(g.st.owner, word(WAITER) | FLAG_PICKUP);
    assert_eq!(g.violation(), None);
    g.step(Acquire { pid: WAITER, handoff: false });
    assert_eq!((g.guards[WAITER as usize], g.st.depth), (1, 1));
    // It dies in its section: the lock is force-released.
    g.step(Exit { pid: WAITER });
    assert_eq!((g.guards[WAITER as usize], g.st.owner, g.st.depth), (0, 0, 0));
    assert_eq!(g.violation(), None);
    g.step(Acquire { pid: NEWCOMER, handoff: false });
    g.step(Release { pid: NEWCOMER });
    assert_eq!((g.st.owner, g.st.depth), (0, 0));
    assert_eq!(g.violation(), None);
}

/// The checker is not vacuous for INV-M5: a guard without the lock and
/// a nesting level without guards are named.
#[test]
fn the_guard_checker_names_planted_breaks() {
    let mut g = Guards::new();
    g.step(Op::Acquire { pid: OWNER, handoff: false });
    g.step(Op::Release { pid: OWNER });
    assert_eq!(g.violation(), None);
    // Plant: a guard put back by hand.
    g.guards[OWNER as usize] = 1;
    assert!(g.violation().is_some());
    g.guards[OWNER as usize] = 0;
    // Plant: a nesting level without the lock.
    g.st.depth = 1;
    assert!(g.violation().is_some());
}
