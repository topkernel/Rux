//! P4 async-reap: the deferred task-storage drainer.
//!
//! The reference kernel's reap path NEVER synchronously waits on the
//! dying task's context switch or on a grace period: `wait_task_zombie`
//! → `release_task` does its semantics and ends in
//! `put_task_struct_rcu_user()`, and `delayed_put_task_struct` — an RCU
//! callback — runs the last `put_task_struct()` after the grace period,
//! in softirq context. Rux's reaper instead spun on the terminal-switch
//! markers (`release_task_storage`'s RTS window: up to 3 s per reap,
//! leaked stack on deadline) AND synchronized an RCU grace inline. On
//! the P4 storm (x86/KVM, 2026-11-21) EVERY reap burned the full 3 s
//! deadline — the `terminal_switch_done` positive marker never lands for
//! the single-threaded fork+exit shape (the retire sites deliberately
//! skip it on aborted switches — sc191's discriminator — and the R85
//! machinery moves the slot on without it), so 1000 reaps = 3000 s and
//! P4 can never reach DONE.
//!
//! This module moves both waits off the reaper:
//!
//! 1. `release_task` finishes its semantics (pid hash removal, tree,
//!    rusage, PID free) and hands the storage to
//!    [`defer_reap_storage`] — the reaper returns to wait4 in
//!    microseconds.
//! 2. The tick drainer ([`reap_drain_tick`], one CAS-guarded CPU per
//!    tick, budget 8 entries) advances each entry through a
//!    non-blocking switch stage: an entry completes when the dying task
//!    is DEAD, off-CPU, with no in-flight switch-out marker AND either
//!    the positive `terminal_switch_done` marker, OR the R85 sustained
//!    conjunction (no CPU slot names it, no marker of any age, state
//!    DEAD) held for [`SUSTAINED_FREE_TICKS`] consecutive ticks — the
//!    same adjudication `free_dead_member` blesses for members, applied
//!    to the reaped shape. No spinning anywhere: incomplete entries
//!    simply retry next tick.
//! 3. A completed entry is queued with `call_rcu()` — the
//!    `put_task_struct_rcu_user()` the synchronous paths use too — and
//!    `delayed_put_task_struct` (process/exit.rs) frees the kernel
//!    stack, the fork PtRegs, the Arc references and the Task slot
//!    after the grace period, in the RCU softirq. No grace period is
//!    polled, slept or waited for anywhere on the reap path.
//!
//! Safety contract (the L6 wait4-NULL lesson): the queue happens only
//! on the strength of the conjunction re-verified AT THAT TIME — DEAD +
//! `!on_cpu` + no SWITCHING_OUT + (terminal_switch_done | slotless for
//! SUSTAINED ticks). A task still pacing its terminal deschedule loop
//! is named by its CPU's slot (the R55 tp→slot resync re-derives it
//! every schedule pass), so the sustained arm cannot fire under it; a
//! task whose frame is truly abandoned passes every leg and its stack
//! is unreachable by construction (stacks are per-task and the tp
//! register no longer names it on any hart).
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::process::task::Task;

/// Entries drained per tick (the budget that bounds the drainer's own
/// cost in the timer IRQ context: 8 marker checks and queueings are well
/// under a tick, and the storm's 100/s reap rate needs ~1 entry/tick).
const DRAIN_BUDGET: usize = 8;

/// Ticks an entry must hold the R85 conjunction (slotless, unmarked,
/// DEAD, off-CPU) before the sustained arm queues its free. 20 ticks = 200 ms
/// — three orders above any legitimate switch-out settle time, two
/// orders below the old per-reap deadline, and short enough that the
/// storm's stack pool recycles within seconds.
const SUSTAINED_FREE_TICKS: u32 = 20;

/// Pending-list hard cap. Over cap the reaper falls back to
/// release_task_storage (the switch wait run in the reaper's own
/// context, then the same queueing) — the cap only binds if the drainer
/// itself is wedged, which the census families would already have named.
const PENDING_CAP: usize = 1024;

/// ReapClaim — the linearly-owned storage-free obligation for one
/// unreachable task (Round-B pilot; the design page in run/UR-L1.md).
///
/// **MINT** — [`ReapClaim::mint`], exactly once per reap, from
/// `release_task` AFTER pid_hash_remove + tree detach (the
/// unreachability contract): from that moment nobody else can or will
/// free this task's storage — the claim IS that obligation as a type.
///
/// **BURN** — [`ReapClaim::into_rcu`], consumes `self`, queues the
/// storage free (put_task_struct_rcu_user()). Exactly-once is
/// compiler-enforced: the claim is not `Clone`/`Copy` and `into_rcu`
/// takes it by value.
///
/// **READS** — the ladder's checks go through [`ReapClaim::task`]
/// (shared) and [`ReapClaim::as_ptr`] (the identity comparisons
/// against per-CPU slots): no raw task pointer escapes this module.
///
/// **DROP** — the over-cap leak path (explicit, counted in
/// [`CLAIM_DROPPED`]): a dropped claim leaks the Task page loudly,
/// exactly the pre-pilot over-cap semantics.
///
/// The page's own lifecycle (alloc/poison/dealloc, INV-TL-1/2) is
/// UNCHANGED — the claim types the free-obligation, not the page.
/// Identity preservation: `as_ptr()` returns the minted pointer,
/// always; the slot comparison is byte-identical to the raw-pointer
/// form it replaces, and the free itself (process/exit.rs
/// free_task_storage) is the old reap_storage_free body unchanged.
pub struct ReapClaim(core::ptr::NonNull<Task>);

/// Claims ever dropped unburned (the over-cap leak counter — nonzero
/// growth names a wedged drainer, same as the pre-pilot semantics).
static CLAIM_DROPPED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

// The Send commitment moved to the subsystem's one audited unsafe
// file (crate::sched::edges, unsafe.rs) — mainline consolidation: the
// claim crosses CPUs by design (reaper mints, the ticking CPU burns);
// the exclusivity is the linear type itself plus the unreachability
// contract minted on.

impl ReapClaim {
    /// Mint the storage-free obligation for `task`.
    ///
    /// # Contract (the mint side of the pilot)
    /// `task` is non-null and UNREACHABLE: pid_hash_remove and the
    /// tree detach already ran (the caller is `release_task`'s tail);
    /// no slot, queue, or tp register will name it again except
    /// transiently through the ladder's re-verified checks. `None`
    /// means null input (caller bug — the release path never passes
    /// one).
    pub(crate) fn mint(task: *mut Task) -> Option<Self> {
        // SAFETY: NonNull::new is the null check; the unreachability
        // contract is the caller's (documented above, one call site).
        core::ptr::NonNull::new(task).map(ReapClaim)
    }

    /// The identity (bit-identical to the minted pointer, always).
    #[inline]
    pub fn as_ptr(&self) -> *mut Task {
        self.0.as_ptr()
    }

    /// Shared read view for the ladder's checks (the INV-SCE-2
    /// contract: unreachable-but-mapped; the claim keeps the page
    /// alive by postponing the free).
    #[inline]
    fn task(&self) -> &Task {
        // The claim owns the free; until into_rcu queues it the page is
        // mapped and immutable to everyone else (DEAD, unlinked) —
        // the same argument every task_shared caller makes, now with
        // the obligation typed. Crosses the audited INV-SCE-2 edge.
        crate::sched::edges::task_shared(self.0.as_ptr())
    }

    /// The channel boundary: hand the obligation back to a
    /// lock-typed raw channel (the dead_threads lists). The re-park
    /// exits of the sweep/fallback paths use this — the parked channel
    /// is lock-disciplined raw (typing IT needs the Task field change
    /// in the process lane's active zone; see the coverage map).
    #[inline]
    pub(crate) fn into_parked(self) -> *mut Task {
        let p = self.0.as_ptr();
        core::mem::forget(self);
        p
    }

    /// Burn: consume the obligation and queue the storage free —
    /// put_task_struct_rcu_user(). The grace period owns the free from
    /// here; delayed_put_task_struct (process/exit.rs) runs it.
    fn into_rcu(self) {
        let task = self.0.as_ptr();
        core::mem::forget(self);
        crate::process::exit::put_task_struct_rcu_user(task);
    }
}

struct PendingReap {
    claim: ReapClaim,
    /// Consecutive ticks the entry has held the R85 conjunction.
    r85_ticks: u32,
}

static PENDING: crate::sync::spinlock::Spinlock<Vec<PendingReap>> =
    crate::sync::spinlock::Spinlock::new(Vec::new());

/// One drainer per tick (the harvest's CAS pattern).
static DRAIN_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// How many entries ever completed via the sustained arm (the R85
/// adjudication counter — its growth names marker-miss shapes).
static R85_FREED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// wedge-hunt diagnostic: drainer samples blocked ONLY by the pacing
/// gate (DEAD+off-CPU+unmarked but terminal_pacing still set).
pub static PACED_BLOCKED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Hand the storage free of a fully-released task to the drainer.
/// `false` = over cap: the caller must run the synchronous fallback.
pub fn defer_reap_storage(task: *mut Task) -> bool {
    // The mint: the obligation leaves the reaper's hands here. On
    // over-cap return the OBLIGATION stays with the caller (the raw
    // fallback frees it) — the claim is not minted.
    let claim = match ReapClaim::mint(task) {
        Some(c) => c,
        None => return false,
    };
    let mut p = PENDING.lock();
    if p.len() >= PENDING_CAP {
        // Un-mint: hand the obligation back to the caller by
        // returning false; the claim must not drop (that would leak
        // what the fallback is about to free). into_rcu is the only
        // exit — so burn it here into the raw form the fallback
        // expects. (The mint/burn pair at the cap boundary is the
        // one place the raw form resurfaces, by design.)
        core::mem::forget(claim);
        return false;
    }
    p.push(PendingReap { claim, r85_ticks: 0 });
    true
}

/// The conjunction that makes freeing sound, re-verified at free time
/// (the L6 lesson): DEAD, off-CPU, no in-flight marker, and EITHER the
/// positive terminal marker or the R85 physical truth (no slot names
/// the task on any hart). Returns (complete, via_r85).
fn switch_stage_done(claim: &ReapClaim) -> (bool, bool) {
    let task = claim.as_ptr();
    let t = claim.task();
    if !t.state().is_dead() || t.on_cpu() {
        return (false, false);
    }
    if crate::sched::sched::switching_out_names(task) {
        return (false, false);
    }
    if t
        .terminal_switch_done
        .load(core::sync::atomic::Ordering::Acquire)
    {
        return (true, false);
    }
    // boot-63 residue: the PACING gate — a task still executing its
    // terminal deschedule loop publishes positive knowledge
    // (terminal_pacing, set at loop entry, cleared only at the real
    // retire sites). Its abort-retry windows can hold the whole
    // slotless+unmarked+!on_cpu conjunction while the page must not be
    // freed; the 20-tick timing bet is no longer the discriminator.
    if t
        .terminal_pacing
        .load(core::sync::atomic::Ordering::Acquire)
    {
        // wedge-hunt diagnostic: count the samples whose ONLY failing
        // leg is the pacing gate. Nonzero growth while tsd stays 0
        // names "entered the terminal loop, never switched out".
        PACED_BLOCKED.fetch_add(1, Ordering::Relaxed);
        return (false, false);
    }
    // R85 physical truth: no CPU slot names this task. A task still
    // executing its terminal loop is tp on SOME hart and the R55
    // slot resync re-derives it — slotless means the frame is gone.
    let mut named_by_slot = false;
    for c in 0..crate::config::MAX_CPUS {
        if crate::sched::sched::cpu_state(c).current == task {
            named_by_slot = true;
            break;
        }
    }
    (!named_by_slot, true)
}

/// The per-tick drainer. Called from the scheduler tick; one
/// CAS-guarded CPU runs it, budget-bounded, IRQ-context-safe: it only
/// reads the switch markers and queues the RCU callback — the frees run
/// in delayed_put_task_struct, after the grace period.
pub fn reap_drain_tick() {
    // Fast path: nothing pending.
    let pend_empty = PENDING
        .try_lock()
        .map(|p| p.is_empty())
        .unwrap_or(true);
    if pend_empty {
        return;
    }
    if DRAIN_ACTIVE
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    // Adaptive budget (the backpressure that self-heals cap pressure):
    // the nominal 8 grows with pending depth so a full list drains at
    // 4x-8x rate instead of spilling to the fallback.
    let depth = PENDING.try_lock().map(|p| p.len()).unwrap_or(0);
    let budget = if depth > (PENDING_CAP * 3) / 4 {
        DRAIN_BUDGET * 8
    } else if depth > PENDING_CAP / 2 {
        DRAIN_BUDGET * 4
    } else {
        DRAIN_BUDGET
    };
    // wedge-hunt diagnostic: name the pacing-gate blocker growth and
    // the pending depth on a budgeted cadence.
    static DIAG_N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let dn = DIAG_N.fetch_add(1, Ordering::Relaxed);
    if dn < 8 || dn % 512 == 0 {
        let paced = PACED_BLOCKED.load(Ordering::Relaxed);
        let depth = depth;
        crate::debug::taskdump::taskdump_raw_line(b"REAP-DIAG run=");
        crate::debug::taskdump::taskdump_dec(dn as u64);
        crate::debug::taskdump::taskdump_raw_line(b" paced=");
        crate::debug::taskdump::taskdump_dec(paced as u64);
        crate::debug::taskdump::taskdump_raw_line(b" depth=");
        crate::debug::taskdump::taskdump_dec(depth as u64);
        crate::debug::taskdump::taskdump_raw_line(b" r85=");
        crate::debug::taskdump::taskdump_dec(R85_FREED.load(Ordering::Relaxed) as u64);
        crate::debug::taskdump::taskdump_raw_line(b"\n");
    }
    // Snapshot-and-clear of this tick's candidates.
    let mut batch: Vec<PendingReap> = {
        let mut p = PENDING.lock();
        let n = p.len().min(budget);
        let taken: Vec<PendingReap> = p.drain(..n).collect();
        taken
    };

    let mut keep: Vec<PendingReap> = Vec::new();
    for mut e in batch.drain(..) {
        let (done, via_r85) = switch_stage_done(&e.claim);
        if !done {
            keep.push(e);
            continue;
        }
        if via_r85 {
            e.r85_ticks += 1;
            if e.r85_ticks < SUSTAINED_FREE_TICKS {
                keep.push(e);
                continue;
            }
            let n = R85_FREED.fetch_add(1, Ordering::Relaxed);
            if n < 32 {
                crate::debug::taskdump::taskdump_raw_line(b"REAP-R85-FREE #");
                crate::debug::taskdump::taskdump_dec(n as u64);
                crate::debug::taskdump::taskdump_raw_line(b" pid=");
                crate::debug::taskdump::taskdump_dec(e.claim.task().pid() as u64);
                crate::debug::taskdump::taskdump_raw_line(b"\n");
            }
        }
        // The final switch is done: the grace period owns the free.
        e.claim.into_rcu();
    }

    // Put the not-yet-complete survivors back.
    if !keep.is_empty() {
        let mut p = PENDING.lock();
        for e in keep.drain(..) {
            if p.len() < PENDING_CAP {
                p.push(e);
            } else {
                // Re-parked over cap: the loud leak, counted.
                CLAIM_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    DRAIN_ACTIVE.store(false, Ordering::Release);
}

