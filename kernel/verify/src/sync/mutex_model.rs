//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The sleeping mutex's protocol steps (kernel/src/sync/mutex.rs)
//! extracted for host-side verification.
//!
//! # What this file is
//!
//! The kernel keeps the protocol's state in one owner word (the
//! owner's pid and three flag bits) and the owner's nesting level.
//! Each step of the acquire, the unlock and the hand-off is a pure
//! function of the word that was read, with the atomic exchange around
//! it. This module extracts those functions verbatim
//! (`scripts/verify_sync_check.py` compares the bodies):
//!
//!   - `try_step`     <- `SleepMutex::try_step` (the reference's
//!                       `__mutex_trylock_common`, one round)
//!   - `unlock_step`  <- `SleepMutex::unlock_step`
//!                       (`__mutex_unlock_slowpath`, one round)
//!   - `handoff_step` <- `SleepMutex::handoff_step` (`__mutex_handoff`)
//!   - `owns`         <- `SleepMutex::owns`
//!
//! The environment (the atomic word, the wait list under its lock, the
//! scheduler) is the harness's part: mutex_model_test.rs drives the
//! steps in a fixed interleaving, mutex_loom.rs explores every
//! interleaving of a modeled lock around them, mutex_kani.rs proves the
//! step invariants. The protocol before 2026-12-19 is kept in `legacy`
//! as the planted bug: its hand-off could be lost, and the loom and
//! unit tests demonstrate that.
//!
//! # Invariant table (INV-M*)
//!
//! - INV-M0 (words): `FLAG_HANDOFF` and `FLAG_PICKUP` are only ever set
//!   on a word that names an owner (a demand needs an owner, the
//!   hand-off writes the next owner's pid), never both at once (a
//!   hand-off drops the hand-off bit, and nobody demands while a pick-up
//!   is pending), a pick-up names a task, and an owner without a task
//!   has no pid. The kernel produces only such words (`representable`);
//!   the tests and the proofs keep to them.
//! - INV-M1 (ownership): a `Step::Exchange` with `taken` makes exactly
//!   its caller the owner of the new word; `Step::Recurse` is only
//!   returned to a caller that already owns the word.
//! - INV-M2 (refusal): with `FLAG_PICKUP` set, no caller but the
//!   designated one gets `taken`; with the lock owned, no caller gets
//!   `taken` at all.
//! - INV-M3 (release): the word `unlock_step` hands out carries no pid
//!   and none of `FLAG_HANDOFF`, `FLAG_PICKUP`, `FLAG_UNNAMED`; its
//!   `waiters` is true exactly when `FLAG_WAITERS` is in it.
//! - INV-M4 (hand-off): `handoff_step` makes exactly `pid` the owner
//!   with `FLAG_PICKUP`, keeps `FLAG_WAITERS` and drops every other
//!   bit; with `pid == 0` the result is free of an owner.
//! - INV-M5 (depth, kernel): the owner alone writes `depth`: 1 on a
//!   fresh or handed-over take, one more on recursion, one less per
//!   release; the lock is released only on the drop from 1. In the
//!   model: the owner's guards equal its nesting level (while the word
//!   names it and no pick-up is pending), and no other task holds a
//!   guard (`Guards::violation`).
//! - INV-M6 (liveness, loom): a waiter on the wait list is woken by the
//!   unlock that frees the lock, or takes the free lock itself; no
//!   interleaving ends with a free lock and a parked waiter.

/// The wait list is not empty (the reference's MUTEX_FLAG_WAITERS).
pub(crate) const FLAG_WAITERS: usize = 1;
/// The first waiter asked for the lock (MUTEX_FLAG_HANDOFF).
pub(crate) const FLAG_HANDOFF: usize = 2;
/// The lock was handed to a waiter that has not taken it yet
/// (MUTEX_FLAG_PICKUP).
pub(crate) const FLAG_PICKUP: usize = 4;
/// The owner has no task: a boot-time context, which the reference
/// never has. A pid of zero without this bit is the free lock.
pub(crate) const FLAG_UNNAMED: usize = 8;
/// The three bits the wait list owns; they leave with the last waiter.
pub(crate) const QUEUE_FLAGS: usize = FLAG_WAITERS | FLAG_HANDOFF | FLAG_PICKUP;
const FLAGS: usize = QUEUE_FLAGS | FLAG_UNNAMED;
const PID_SHIFT: usize = 8;

#[inline]
pub(crate) fn word(pid: u32) -> usize {
    (pid as usize) << PID_SHIFT
}

#[inline]
fn owner_pid(owner: usize) -> u32 {
    (owner >> PID_SHIFT) as u32
}

#[inline]
pub(crate) fn is_owned(owner: usize) -> bool {
    owner & !FLAGS != 0 || owner & FLAG_UNNAMED != 0
}

/// What one round of the lock's try does with the owner word it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Exchange the word for this one. `taken` tells whether the caller
    /// owns the lock afterwards; if not, only the hand-off bit was
    /// demanded.
    Exchange { word: usize, taken: bool },
    /// The owner entered a nested section.
    Recurse,
    /// This caller cannot take the lock now.
    Fail,
}

/// What one round of the unlock does with the owner word it read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unlock {
    /// Exchange the word for this one (the owner's pid is gone); then
    /// stop, or go to the wait list when it is not empty.
    Release { word: usize, waiters: bool },
    /// The first waiter asked for the lock: leave the word alone and
    /// go to the wait list.
    Handoff,
}

/// The protocol's state as the steps read it: the owner word and the
/// owner's nesting level. The kernel keeps the two in separate atomics
/// of `SleepMutex`; the deterministic tests keep one per modeled lock
/// and run the steps without the atomic races (the loom harness has
/// its own atomics around the same steps).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MutexState {
    /// The owner's pid and the FLAG_* bits.
    pub owner: usize,
    /// Nesting level of the owner. Only the owner writes it.
    pub depth: u32,
}

impl Default for MutexState {
    fn default() -> Self {
        Self::new()
    }
}

impl MutexState {
    pub const fn new() -> Self {
        Self { owner: 0, depth: 0 }
    }

    pub(crate) fn try_step(owner: usize, pid: u32, handoff: bool) -> Step {
        if (owner_pid(owner) == pid && pid != 0 && owner & FLAG_PICKUP == 0)
            || (pid == 0 && owner & FLAG_UNNAMED != 0)
        {
            return Step::Recurse;
        }
        let mut flags = owner & FLAGS;
        let mut task = owner & !FLAGS;
        let mut taken = false;
        if is_owned(owner) {
            if flags & FLAG_PICKUP != 0 {
                if task != word(pid) {
                    return Step::Fail;
                }
                flags &= !FLAG_PICKUP;
                taken = true;
            } else if handoff {
                if flags & FLAG_HANDOFF != 0 {
                    return Step::Fail;
                }
                flags |= FLAG_HANDOFF;
            } else {
                return Step::Fail;
            }
        } else {
            task = word(pid);
            if pid == 0 {
                flags |= FLAG_UNNAMED;
            }
            taken = true;
        }
        Step::Exchange { word: task | flags, taken }
    }

    pub(crate) fn unlock_step(owner: usize) -> Unlock {
        if owner & FLAG_HANDOFF != 0 {
            return Unlock::Handoff;
        }
        Unlock::Release { word: owner & FLAG_WAITERS, waiters: owner & FLAG_WAITERS != 0 }
    }

    pub(crate) fn handoff_step(owner: usize, pid: u32) -> usize {
        let mut new = owner & FLAG_WAITERS | word(pid);
        if pid != 0 {
            new |= FLAG_PICKUP;
        }
        new
    }

    pub(crate) fn owns(owner: usize, pid: u32) -> bool {
        is_owned(owner) && owner_pid(owner) == pid
    }

    /// `SleepMutex::trylock` without the races: every exchange
    /// succeeds. True when `pid` owns the lock afterwards (fresh,
    /// picked up, or nested).
    pub fn acquire(&mut self, pid: u32, handoff: bool) -> bool {
        match Self::try_step(self.owner, pid, handoff) {
            Step::Recurse => {
                self.depth += 1;
                true
            }
            Step::Fail => false,
            Step::Exchange { word, taken } => {
                self.owner = word;
                if taken {
                    self.depth = 1;
                }
                taken
            }
        }
    }

    /// `SleepMutex::release` without the races: one nesting level
    /// less; when that frees the lock, the word the unlock's rounds
    /// start from.
    pub fn release(&mut self) -> Option<usize> {
        match self.depth {
            0 => None,
            1 => {
                self.depth = 0;
                Some(self.owner)
            }
            _ => {
                self.depth -= 1;
                None
            }
        }
    }

    /// Whether the word names an owner.
    pub fn owned(&self) -> bool {
        is_owned(self.owner)
    }
}

/// INV-M0: whether `owner` is a word the kernel can produce (see the
/// invariant table).
pub(crate) fn representable(owner: usize) -> bool {
    let queue = owner & (FLAG_HANDOFF | FLAG_PICKUP);
    let named = owner & !FLAGS;
    let unnamed = owner & FLAG_UNNAMED != 0;
    let owned = named != 0 || unnamed;
    (queue == 0 || (owned && queue != FLAG_HANDOFF | FLAG_PICKUP))
        && (queue & FLAG_PICKUP == 0 || (named != 0 && !unnamed))
        && (!unnamed || named == 0)
        // The word is only ever written as `pid << PID_SHIFT | flags`:
        // the four bits between the flags and the pid stay zero.
        && owner & 0xF0 == 0
        && owner >> (PID_SHIFT + 32) == 0
}

/// INV-M1 and INV-M2 on the step the try produced for this owner word
/// and caller. None when the step keeps them.
pub(crate) fn try_violation(owner: usize, pid: u32, step: Step) -> Option<&'static str> {
    match step {
        Step::Recurse => {
            if !MutexState::owns(owner, pid) {
                return Some("INV-M1: recursion offered to a task that does not own the lock");
            }
        }
        Step::Fail => {}
        Step::Exchange { word: new, taken } => {
            if owner & FLAG_PICKUP != 0 && owner_pid(owner) != pid {
                return Some("INV-M2: a second caller got past a pending pick-up");
            }
            if taken {
                if !MutexState::owns(new, pid) {
                    return Some("INV-M1: the caller is not the owner after the take");
                }
                if new & (FLAG_HANDOFF | FLAG_PICKUP) != 0 {
                    return Some("INV-M1: bits of a pending hand-off left after the take");
                }
                if is_owned(owner) && !(owner & FLAG_PICKUP != 0 && owner_pid(owner) == pid) {
                    return Some("INV-M2: a take over a lock another task owns");
                }
            } else {
                if MutexState::owns(owner, pid) {
                    return Some("INV-M2: the owner demanded a hand-off");
                }
                if new & !0xff != owner & !0xff {
                    return Some("INV-M2: a demand changed the owner");
                }
                if new & FLAG_HANDOFF == 0 {
                    return Some("INV-M2: the demand set no hand-off bit");
                }
                if new & (FLAG_PICKUP | FLAG_UNNAMED) != owner & (FLAG_PICKUP | FLAG_UNNAMED) {
                    return Some("INV-M2: a demand changed other bits");
                }
            }
        }
    }
    None
}

/// INV-M3 on the step the unlock produced for this owner word. None
/// when the step keeps it.
pub(crate) fn unlock_violation(owner: usize, unlock: Unlock) -> Option<&'static str> {
    if let Unlock::Release { word: new, waiters } = unlock {
        if new & !FLAG_WAITERS != 0 {
            return Some("INV-M3: the release word keeps bits");
        }
        if waiters != (owner & FLAG_WAITERS != 0) {
            return Some("INV-M3: the waiters flag disagrees with the release word");
        }
    }
    None
}

/// INV-M4 on the word a hand-off wrote for this owner word and waiter.
/// None when the word keeps it.
pub(crate) fn handoff_violation(owner: usize, pid: u32, word: usize) -> Option<&'static str> {
    if owner_pid(word) != pid {
        return Some("INV-M4: another pid in the hand-off word");
    }
    if (word & FLAG_PICKUP != 0) != (pid != 0) {
        return Some("INV-M4: the pick-up bit of the hand-off word");
    }
    if word & (FLAG_HANDOFF | FLAG_UNNAMED) != 0 {
        return Some("INV-M4: the hand-off word keeps the hand-off or unnamed bit");
    }
    if word & FLAG_WAITERS != owner & FLAG_WAITERS {
        return Some("INV-M4: the hand-off lost the waiters bit");
    }
    None
}

/// The first of INV-M1..M4 that the kernel's steps break on this owner
/// word for this caller. None when the steps keep them. The unit tests,
/// the loom harness and the kani proofs share this one checker.
pub(crate) fn step_violation(owner: usize, pid: u32, handoff: bool) -> Option<&'static str> {
    if let Some(v) = try_violation(owner, pid, MutexState::try_step(owner, pid, handoff)) {
        return Some(v);
    }
    if let Some(v) = unlock_violation(owner, MutexState::unlock_step(owner)) {
        return Some(v);
    }
    handoff_violation(owner, pid, MutexState::handoff_step(owner, pid))
}

/// One operation of the disciplined callers, around the steps: what the
/// kernel's `lock`, the guard drop, the unlock's exchange, the
/// hand-off and do_exit's force-release do to the owner word. The
/// proptest (mutex_test.rs) and the kani proof (mutex_kani.rs) drive the
/// same system with them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// The lock's try: the caller takes, recurses, or (first waiter)
    /// demands the hand-off.
    Acquire { pid: u32, handoff: bool },
    /// A guard of `pid` is dropped.
    Release { pid: u32 },
    /// The unlock's exchange writes the release word (`unlock_step`).
    UnlockWord,
    /// The hand-off writes the word that makes `next` the owner.
    Handoff { next: u32 },
    /// do_exit's force-release of `pid`.
    Exit { pid: u32 },
}

/// The number of tasks `Guards` models; their pids are 1..=NPID.
pub const NPID: u32 = 3;

/// The protocol state with what the callers hold: one guard per
/// successful acquire (INV-M5). A pid of zero in `Op::Handoff` is the
/// hand-off that finds no waiter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Guards {
    pub st: MutexState,
    /// Outstanding guards per pid (index 0 unused).
    pub guards: [u32; NPID as usize + 1],
}

impl Default for Guards {
    fn default() -> Self {
        Self::new()
    }
}

impl Guards {
    pub const fn new() -> Self {
        Self {
            st: MutexState::new(),
            guards: [0; NPID as usize + 1],
        }
    }

    /// The unlock's exchange on the word the release read: the release
    /// word, or nothing when a hand-off was demanded.
    fn apply_unlock(&mut self, word: usize) {
        if let Unlock::Release { word: new, .. } = MutexState::unlock_step(word) {
            self.st.owner = new;
        }
    }

    /// Run one operation. Out-of-range pids do nothing (the harnesses
    /// keep to the discipline, this only keeps the indexing safe).
    pub fn step(&mut self, op: Op) {
        match op {
            Op::Acquire { pid, handoff } => {
                if pid == 0 || pid > NPID {
                    return;
                }
                if self.st.acquire(pid, handoff) {
                    self.guards[pid as usize] += 1;
                }
            }
            Op::Release { pid } => {
                if pid == 0 || pid > NPID || self.guards[pid as usize] == 0 {
                    return;
                }
                self.guards[pid as usize] -= 1;
                if let Some(word) = self.st.release() {
                    self.apply_unlock(word);
                }
            }
            // Both run in the unlock of a task that let go of the lock
            // (its nesting level is already zero).
            Op::UnlockWord => {
                if self.st.depth == 0 {
                    self.apply_unlock(self.st.owner);
                }
            }
            Op::Handoff { next } => {
                if self.st.depth == 0 && next <= NPID {
                    self.st.owner = MutexState::handoff_step(self.st.owner, next);
                }
            }
            Op::Exit { pid } => {
                if pid == 0 || pid > NPID {
                    return;
                }
                let owner = self.st.owner;
                if MutexState::owns(owner, pid) {
                    self.guards[pid as usize] = 0;
                    self.st.depth = 0;
                    self.apply_unlock(owner);
                }
            }
        }
    }

    /// INV-M5 on the state: None when it holds. A task holds the lock
    /// when the word names it and the pick-up bit is clear (with it
    /// set the lock already belongs to the waiter it was handed to).
    pub fn violation(&self) -> Option<&'static str> {
        let owner = self.st.owner;
        if !is_owned(owner) && self.st.depth != 0 {
            return Some("INV-M5: a nesting level without an owner");
        }
        for pid in 1..=NPID {
            // The owner still owns the lock while a hand-off is only
            // demanded; with the pick-up bit it is already the waiter's.
            let held = MutexState::owns(owner, pid) && owner & FLAG_PICKUP == 0;
            let guards = self.guards[pid as usize];
            if guards > 0 && !held {
                return Some("INV-M5: a task holds a guard of a lock it does not own");
            }
            if held && guards != self.st.depth {
                return Some("INV-M5: the guards and the nesting level disagree");
            }
        }
        None
    }
}

/// The protocol the kernel had until 2026-12-19, kept as the planted
/// bug (docs/test/2026-12-19-sleep-mutex-handoff.md). NOT the kernel
/// protocol, and not sync-checked.
///
/// An unlock handed a wake "token" to one waiter of a wait queue and
/// a waiter count (`waiters`) kept later callers out of a free lock.
/// A release at ANY nesting level called the wake, so with nested
/// sections the first waiter was woken while the owner still held the
/// lock; its token spend failed and it left the queue to register
/// again. An outer release inside that moment found the queue empty:
/// its wake was dropped and only the hand-off epoch was bumped. The
/// epoch recovers a waiter whose registration snapshot predates the
/// bump; one that registers after it, with another waiter counted,
/// parks behind the free lock for good.
pub mod legacy {
    /// The extracted `SleepMutexState` of that protocol.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TokenMutexState {
        pub locked: bool,
        pub owner: u32,
        pub depth: u32,
        pub waiters: u32,
        pub handoff_epoch: u64,
    }

    impl TokenMutexState {
        pub const fn new() -> Self {
            Self {
                locked: false,
                owner: 0,
                depth: 0,
                waiters: 0,
                handoff_epoch: 0,
            }
        }

        /// The acquire for fresh sleepable callers: a free lock is
        /// taken only when no waiter is counted.
        pub fn try_acquire_or_recurse_fair(&mut self, pid: u32) -> bool {
            if !self.locked && self.waiters == 0 {
                self.locked = true;
                self.owner = pid;
                self.depth = 1;
                true
            } else if self.locked && self.owner == pid {
                self.depth += 1;
                true
            } else {
                false
            }
        }

        /// Spend the hand-off token: the woken waiter takes a free lock
        /// and leaves the count. A held lock returns false.
        pub fn try_acquire_wake_token(&mut self, pid: u32) -> bool {
            if self.locked && self.owner == pid {
                self.depth += 1;
                true
            } else if !self.locked {
                if self.waiters > 0 {
                    self.waiters -= 1;
                }
                self.locked = true;
                self.owner = pid;
                self.depth = 1;
                true
            } else {
                false
            }
        }

        /// The registration critical section: count ourselves once,
        /// then take the free lock only when we are the sole counted
        /// waiter, or the hand-off epoch moved since `my_epoch` was
        /// read.
        pub fn register_and_recheck(
            &mut self,
            pid: u32,
            counted: &mut bool,
            my_epoch: u64,
        ) -> bool {
            if !*counted {
                self.waiters += 1;
                *counted = true;
            }
            let take = if !self.locked && (self.waiters == 1 || self.handoff_epoch != my_epoch) {
                self.waiters -= 1;
                *counted = false;
                self.locked = true;
                self.owner = pid;
                self.depth = 1;
                true
            } else {
                false
            };
            take
        }

        /// Drop one nesting level; the outermost drop frees the lock.
        pub fn release_outermost(&mut self) {
            if self.depth > 0 {
                self.depth -= 1;
                if self.depth == 0 {
                    self.locked = false;
                    self.owner = 0;
                }
            }
        }

        /// Called by the release whose wake found the queue empty.
        pub fn note_dropped_handoff(&mut self) {
            if !self.locked && self.waiters > 0 {
                self.handoff_epoch += 1;
            }
        }

        /// Whether the lock is free while waiters are counted: from
        /// here no event of the protocol hands the lock to anybody.
        pub fn stranded(&self) -> bool {
            !self.locked && self.waiters > 0
        }
    }
}
