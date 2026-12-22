//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Kani proof harnesses over the extracted sleeping-mutex protocol
//! steps (mutex_model.rs). (mutex_loom.rs covers the interleavings.)
//!
//! Run: `cargo kani --harness mutex` (from kernel/verify) — compiled
//! only by `cargo kani` (cfg(kani) wiring in lib.rs).
//!
//! # What is proven
//!
//! K1 (`verify_try_step_invariants`): for EVERY owner word the kernel can
//! produce (INV-M0, `representable`) and every caller, the try keeps
//! INV-M1 and INV-M2: a take makes exactly the caller the owner with no
//! pending hand-off; nobody takes a lock another task owns; with a
//! pick-up pending nobody but the chosen waiter gets through; recursion
//! is offered to the owner only.
//!
//! K2 (`verify_unlock_step_invariants`): for every word, INV-M3: the
//! release word has no owner and no hand-off, pick-up or unnamed bit, and
//! its `waiters` agrees with the word.
//!
//! K3 (`verify_handoff_step_invariants`): for every word and waiter,
//! INV-M4: the hand-off word names exactly that waiter with the pick-up
//! bit, keeps the waiters bit and no other.
//!
//! K4 (`verify_guarded_system_invariants`): for every disciplined
//! sequence of STEPS operations around the steps (the try, a guard drop,
//! the unlock's exchange, the hand-off, do_exit's force-release), INV-M5:
//! the owner's guards equal its nesting level, a task without the lock
//! holds no guard, and there is no nesting level without an owner.
//!
//! The checker is the one the unit tests and the loom harness use
//! (`mutex_model::{try,unlock,handoff,step}_violation`).

#![cfg(kani)]

use crate::sync::mutex_model::{
    handoff_violation, representable, try_violation, unlock_violation, Guards, MutexState, Op, NPID,
};

const STEPS: usize = 5;

/// An operation with pids of the modeled tasks (0..=NPID).
fn any_op() -> Op {
    let kind: u8 = kani::any();
    let pid: u8 = kani::any();
    let flag: bool = kani::any();
    let pid = u32::from(pid) % (NPID + 1);
    match kind % 5 {
        0 => Op::Acquire { pid, handoff: flag },
        1 => Op::Release { pid },
        2 => Op::UnlockWord,
        3 => Op::Handoff { next: pid },
        _ => Op::Exit { pid },
    }
}

/// K1: INV-M1 and INV-M2 for every representable owner word and caller.
#[kani::proof]
fn verify_try_step_invariants() {
    let owner: usize = kani::any();
    let pid: u32 = kani::any();
    let handoff: bool = kani::any();
    kani::assume(representable(owner));
    assert!(try_violation(owner, pid, MutexState::try_step(owner, pid, handoff)).is_none());
}

/// K2: INV-M3 for every owner word.
#[kani::proof]
fn verify_unlock_step_invariants() {
    let owner: usize = kani::any();
    assert!(unlock_violation(owner, MutexState::unlock_step(owner)).is_none());
}

/// K3: INV-M4 for every owner word and waiter.
#[kani::proof]
fn verify_handoff_step_invariants() {
    let owner: usize = kani::any();
    let pid: u32 = kani::any();
    assert!(handoff_violation(owner, pid, MutexState::handoff_step(owner, pid)).is_none());
}

/// K4: INV-M5 for every disciplined operation sequence of STEPS.
#[kani::proof]
#[kani::unwind(6)]
fn verify_guarded_system_invariants() {
    let mut g = Guards::new();
    assert!(g.violation().is_none());
    for _ in 0..STEPS {
        let op = any_op();
        g.step(op);
        assert!(g.violation().is_none());
    }
}
