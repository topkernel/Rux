//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! RCU — read-copy-update for a non-preemptible kernel.
//!
//! A port of the reference's tree RCU (kernel/rcu/tree.c, the
//! non-preemptible flavor of kernel/rcu/tree_plugin.h,
//! kernel/rcu/rcu_segcblist.c and the sequence-number helpers of
//! kernel/rcu/rcu.h), reduced to a single rcu_node: one level covers
//! every cpu the kernel is configured for. Function names follow the
//! reference so the two can be read side by side; the places where Rux
//! has no counterpart (cpu hotplug, nohz_full, NOCB offload, expedited
//! grace periods, callback overload) are left out, not replaced.
//!
//! rcu_read_lock() = preempt_disable()
//! rcu_read_unlock() = preempt_enable()
//!
//! A grace period: rcu_gp_kthread marks every online cpu as owing a
//! quiescent state (rcu_gp_init). Each cpu reports one (rcu_core ->
//! rcu_report_qs_rdp) after it has recorded it with rcu_qs() from a
//! context switch, from a scheduler tick that interrupted user mode,
//! idle or preemptible kernel code, or from a softirq boundary. The
//! kthread credits idle cpus through their dyntick counter
//! (rcu_implicit_dynticks_qs) and nudges the others with a reschedule
//! IPI. Callbacks queued by call_rcu() run on the cpu that queued them
//! (rcu_do_batch, softirq context) once the grace period covering their
//! queueing has ended; synchronize_rcu() is one such callback.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use crate::config::MAX_CPUS;
use crate::process::task::Task;
use crate::process::wait::WaitQueueHead;
use crate::sync::edges;
use crate::sync::spinlock::RawSpinlock;

// ============================================================================
// Constants (kernel/rcu/rcu.h, kernel/rcu/tree.h)
// ============================================================================

pub(crate) const RCU_DONE_TAIL: usize = 0; /* Also RCU_WAIT head. */
pub(crate) const RCU_WAIT_TAIL: usize = 1; /* Also RCU_NEXT_READY head. */
pub(crate) const RCU_NEXT_READY_TAIL: usize = 2; /* Also RCU_NEXT head. */
pub(crate) const RCU_NEXT_TAIL: usize = 3;
pub(crate) const RCU_CBLIST_NSEGS: usize = 4;
pub(crate) const SEGCBLIST_ENABLED: u8 = 1 << 0;

/// #define RCU_SEQ_CTR_SHIFT 2 — a grace-period number is
/// `counter << 2 | state`; state 0 = idle (the period is over), 1 = in
/// progress.
const RCU_SEQ_CTR_SHIFT: u64 = 2;
const RCU_SEQ_STATE_MASK: u64 = (1 << RCU_SEQ_CTR_SHIFT) - 1;

/// Low-order bit definition for polled grace-period APIs.
const RCU_GET_STATE_COMPLETED: u64 = 0x1;

const RCU_GP_FLAG_INIT: u32 = 0x1; /* Need grace-period initialization. */
const RCU_GP_FLAG_FQS: u32 = 0x2; /* Need grace-period quiescent-state forcing. */

const RCU_GP_IDLE: u32 = 0;
const RCU_GP_WAIT_GPS: u32 = 1;
const RCU_GP_DONE_GPS: u32 = 2;
const RCU_GP_INIT: u32 = 4;
const RCU_GP_WAIT_FQS: u32 = 5;
const RCU_GP_DOING_FQS: u32 = 6;
const RCU_GP_CLEANUP: u32 = 7;
const RCU_GP_CLEANED: u32 = 8;

/// #define RCU_DYNTICKS_IDX CONTEXT_MAX (include/linux/context_tracking_state.h):
/// the state bit saying "RCU is watching this cpu" (it executes kernel
/// code that may hold read-side sections). A kernel without nohz_full has
/// no user-mode context bits, so the state word is this bit plus the
/// carry counter above it.
pub(crate) const RCU_DYNTICKS_IDX: u32 = 0x1000;

/// #define RCU_JIFFIES_TILL_FORCE_QS (1 + (HZ > 250) + (HZ > 500)) —
/// jiffies_till_first_fqs and jiffies_till_next_fqs both start here.
const RCU_JIFFIES_TILL_FORCE_QS: u64 = 1
    + (crate::drivers::timer::HZ > 250) as u64
    + (crate::drivers::timer::HZ > 500) as u64;

/// #define DEFAULT_RCU_BLIMIT 10, #define DEFAULT_MAX_RCU_BLIMIT 1000
const DEFAULT_RCU_BLIMIT: i64 = 10;
const DEFAULT_MAX_RCU_BLIMIT: i64 = 1000;
/// qhimark = 10000UL, qlowmark = 100UL: the callback-count hysteresis
/// for forcing a grace period.
const QHIMARK: i64 = 10000;
const QLOWMARK: i64 = 100;

/// jiffies_to_sched_qs = 0 (auto) resolves to (HZ + 7) / 8: the age at
/// which a lagging cpu gets rcu_urgent_qs, and twice that the heavy
/// form.
fn jiffies_to_sched_qs() -> u64 {
    (crate::drivers::timer::HZ + 7) / 8
}

/// rcu_jiffies_till_stall_check(): #define RCU_CPU_STALL_TIMEOUT 21
/// seconds, #define RCU_STALL_RAT_DELAY 2 added once.
fn rcu_jiffies_till_stall_check() -> u64 {
    21 * crate::drivers::timer::HZ + 2
}

/// ULONG_CMP_LT / ULONG_CMP_GE: wrap-safe unsigned comparison.
#[inline]
fn ulong_cmp_lt(a: u64, b: u64) -> bool {
    (a as i64).wrapping_sub(b as i64) < 0
}
#[inline]
fn ulong_cmp_ge(a: u64, b: u64) -> bool {
    !ulong_cmp_lt(a, b)
}

// ============================================================================
// Sequence numbers (kernel/rcu/rcu.h)
// ============================================================================

#[inline]
fn rcu_seq_state(s: u64) -> u64 {
    s & RCU_SEQ_STATE_MASK
}

/// rcu_seq_start(): +1 turns the state bits to 1 (in progress).
#[inline]
fn rcu_seq_start(sp: &AtomicU64) {
    sp.fetch_add(1, Ordering::SeqCst);
}

#[inline]
fn rcu_seq_endval(s: u64) -> u64 {
    (s | RCU_SEQ_STATE_MASK) + 1
}

/// rcu_seq_end(): (s | 3) + 1 clears the state and bumps the counter.
/// The grace-period kthread is the single writer.
#[inline]
fn rcu_seq_end(sp: &AtomicU64) {
    let s = sp.load(Ordering::Relaxed);
    sp.store(rcu_seq_endval(s), Ordering::SeqCst);
}

/// rcu_seq_snap(): "the earliest value of the sequence number that will
/// indicate that a full grace period has elapsed since now".
#[inline]
fn rcu_seq_snap(sp: &AtomicU64) -> u64 {
    let s = (sp.load(Ordering::Relaxed) + 2 * RCU_SEQ_STATE_MASK + 1) & !RCU_SEQ_STATE_MASK;
    // smp_mb(): the access above must not bleed into the critical section.
    core::sync::atomic::fence(Ordering::SeqCst);
    s
}

#[inline]
fn rcu_seq_current(sp: &AtomicU64) -> u64 {
    sp.load(Ordering::Relaxed)
}

#[inline]
fn rcu_seq_started(sp: &AtomicU64, s: u64) -> bool {
    ulong_cmp_lt((s - 1) & !RCU_SEQ_STATE_MASK, rcu_seq_current(sp))
}

/// rcu_seq_done_exact(): no (ULONG_MAX / 2) guard band.
#[inline]
fn rcu_seq_done_exact(sp: &AtomicU64, s: u64) -> bool {
    let cur = rcu_seq_current(sp);
    ulong_cmp_ge(cur, s) || ulong_cmp_lt(cur, s.wrapping_sub(2 * RCU_SEQ_STATE_MASK + 1))
}

/// Has a grace period completed since `old` was collected?
#[inline]
fn rcu_seq_completed_gp(old: u64, new: u64) -> bool {
    ulong_cmp_lt(old, new & !RCU_SEQ_STATE_MASK)
}

/// Has a grace period started since `old` was collected?
///
/// rcu_seq_new_gp(old, new): `ULONG_CMP_LT((old + RCU_SEQ_STATE_MASK) &
/// ~RCU_SEQ_STATE_MASK, new)` — the rounded-up `old` against `new` as
/// it is, state bits included. The earlier form compared `old & ~MASK`
/// with `new & ~MASK`: for a cpu that had noted the COMPLETED value of
/// grace period N (a multiple of four, written by rcu_gp_cleanup) and
/// then saw N+1 start (that value plus one) both sides masked to the
/// same number and the answer was "no new grace period". Such a cpu
/// never set core_needs_qs for the new grace period and never reported
/// its quiescent state, so the grace period could only end through the
/// grace-period kthread's forced scan (2026-12-06, the second park: one
/// cpu owing a quiescent state with core_needs_qs=0 in the stall
/// report, the kthread waiting for a wake that never came).
#[inline]
fn rcu_seq_new_gp(old: u64, new: u64) -> bool {
    ulong_cmp_lt(old.wrapping_add(RCU_SEQ_STATE_MASK) & !RCU_SEQ_STATE_MASK, new)
}

/// The two change predicates of __note_gp_changes, for the unit tests
/// (kernel/src/tests/rcu.rs): the grace-period numbers are compared by
/// exactly these functions, and a wrong answer parks grace periods.
#[cfg(feature = "unit-test")]
pub fn test_seq_completed_gp(old: u64, new: u64) -> bool {
    rcu_seq_completed_gp(old, new)
}

#[cfg(feature = "unit-test")]
pub fn test_seq_new_gp(old: u64, new: u64) -> bool {
    rcu_seq_new_gp(old, new)
}

// ============================================================================
// Types (include/linux/rcutree.h, include/linux/rcu_segcblist.h)
// ============================================================================

/// typedef void (*rcu_callback_t)(struct rcu_head *head)
pub type RcuCallback = fn(*mut RcuHead);

/// struct rcu_head: the two words a callback-carrying object embeds.
/// Place it in a struct and hand its address to [`call_rcu`]; the callback
/// recovers the object with `edges::rcu_container_of` (container_of).
#[repr(C)]
pub struct RcuHead {
    pub(crate) inner: core::cell::UnsafeCell<RcuHeadRaw>,
}

/// The two words of a struct rcu_head.
#[repr(C)]
pub(crate) struct RcuHeadRaw {
    pub(crate) next: *mut RcuHead,
    pub(crate) func: Option<RcuCallback>,
}

impl RcuHead {
    pub const fn new() -> Self {
        Self { inner: core::cell::UnsafeCell::new(RcuHeadRaw { next: core::ptr::null_mut(), func: None }) }
    }
}

/// struct rcu_cblist: the private list rcu_do_batch() extracts into.
#[repr(C)]
pub(crate) struct RcuCblist {
    pub(crate) head: *mut RcuHead,
    pub(crate) tail: *mut *mut RcuHead,
    pub(crate) len: i64,
}

/// struct rcu_segcblist: one singly linked callback chain with four tail
/// cursors dividing it into DONE / WAIT / NEXT_READY / NEXT segments;
/// `gp_seq[i]` is the grace period the WAIT and NEXT_READY segments wait
/// for. The pointer and count words live behind an UnsafeCell: they are
/// the cpu's own, touched only with its interrupts off (INV-SY-7); the
/// total length is an atomic because rcu_barrier()-class readers look at
/// it without that discipline.
#[repr(C)]
pub(crate) struct RcuSegCbList {
    pub(crate) inner: core::cell::UnsafeCell<RcuSegRaw>,
    pub(crate) len: AtomicI64,
}

/// The cpu-private words of a struct rcu_segcblist.
#[repr(C)]
pub(crate) struct RcuSegRaw {
    pub(crate) head: *mut RcuHead,
    pub(crate) tails: [*mut *mut RcuHead; RCU_CBLIST_NSEGS],
    pub(crate) gp_seq: [u64; RCU_CBLIST_NSEGS],
    pub(crate) seglen: [i64; RCU_CBLIST_NSEGS],
    pub(crate) flags: u8,
}

impl RcuSegRaw {
    const fn new() -> Self {
        Self {
            head: core::ptr::null_mut(),
            tails: [core::ptr::null_mut(); RCU_CBLIST_NSEGS],
            gp_seq: [0; RCU_CBLIST_NSEGS],
            seglen: [0; RCU_CBLIST_NSEGS],
            flags: 0,
        }
    }
}

impl RcuSegCbList {
    const fn new() -> Self {
        Self { inner: core::cell::UnsafeCell::new(RcuSegRaw::new()), len: AtomicI64::new(0) }
    }
}

/// struct rcu_data: the per-cpu state. Atomics for the words another cpu
/// reads or writes (the grace-period kthread in rcu_implicit_dynticks_qs
/// and rcu_gpnum_ovf); the callback list follows the own-cpu,
/// interrupts-off discipline of INV-SY-7.
pub(crate) struct RcuData {
    pub cpu: AtomicU32,
    /// rdp->grpmask: this cpu's bit in rcu_node::qsmask.
    pub grpmask: AtomicU64,
    /// rdp->gp_seq: the grace period this cpu last took note of.
    pub gp_seq: AtomicU64,
    pub gp_seq_needed: AtomicU64,
    /// rdp->core_needs_qs: the grace period this cpu knows about still
    /// waits for it.
    pub core_needs_qs: AtomicBool,
    /// rdp->cpu_no_qs.b.norm: this cpu owes a quiescent state.
    pub cpu_no_qs_norm: AtomicBool,
    /// rdp->gpwrap: the grace-period number wrapped past this cpu.
    pub gpwrap: AtomicBool,
    pub cblist: RcuSegCbList,
    /// rdp->dynticks_snap: the kthread's dyntick snapshot of this cpu.
    pub dynticks_snap: AtomicU32,
    pub rcu_urgent_qs: AtomicBool,
    pub rcu_need_heavy_qs: AtomicBool,
    pub blimit: AtomicI64,
    pub qlen_last_fqs_check: AtomicI64,
    pub n_force_qs_snap: AtomicU64,
    pub n_cbs_invoked: AtomicU64,
    pub beenonline: AtomicBool,
}

impl RcuData {
    const fn new() -> Self {
        Self {
            cpu: AtomicU32::new(0),
            grpmask: AtomicU64::new(0),
            gp_seq: AtomicU64::new(0),
            gp_seq_needed: AtomicU64::new(0),
            core_needs_qs: AtomicBool::new(false),
            cpu_no_qs_norm: AtomicBool::new(false),
            gpwrap: AtomicBool::new(false),
            cblist: RcuSegCbList::new(),
            dynticks_snap: AtomicU32::new(0),
            rcu_urgent_qs: AtomicBool::new(false),
            rcu_need_heavy_qs: AtomicBool::new(false),
            blimit: AtomicI64::new(DEFAULT_RCU_BLIMIT),
            qlen_last_fqs_check: AtomicI64::new(0),
            n_force_qs_snap: AtomicU64::new(0),
            n_cbs_invoked: AtomicU64::new(0),
            beenonline: AtomicBool::new(false),
        }
    }
}

/// struct rcu_node: with a single node the tree is the root — the
/// ->qsmask of the cpus that still owe a quiescent state, guarded by
/// ->lock; the grace-period kthread is the only writer of ->gp_seq.
pub(crate) struct RcuNode {
    pub lock: RawSpinlock,
    pub fqslock: RawSpinlock,
    pub qsmask: AtomicU64,
    pub qsmaskinit: AtomicU64,
    pub gp_seq: AtomicU64,
    pub gp_seq_needed: AtomicU64,
    pub completedqs: AtomicU64,
}

/// struct rcu_state.
pub(crate) struct RcuState {
    /// rcu_state.gp_seq: the current grace-period number (state bits in
    /// the low two bits), written only by the grace-period kthread.
    pub gp_seq: AtomicU64,
    /// rcu_state.gp_seq_polled: the sequence number the polled
    /// grace-period APIs (get_state_synchronize_rcu and friends) follow.
    pub gp_seq_polled: AtomicU64,
    pub gp_seq_polled_snap: AtomicU64,
    pub gp_flags: AtomicU32,
    pub gp_state: AtomicU32,
    pub gp_kthread: AtomicPtr<Task>,
    pub gp_wq: WaitQueueHead,
    pub gp_start: AtomicU64,
    pub gp_activity: AtomicU64,
    pub gp_req_activity: AtomicU64,
    pub gp_end: AtomicU64,
    pub gp_max: AtomicU64,
    pub n_force_qs: AtomicU64,
    pub n_qs: AtomicU64,
    pub jiffies_stall: AtomicU64,
    pub jiffies_resched: AtomicU64,
    pub jiffies_force_qs: AtomicU64,
}

impl RcuState {
    const fn new() -> Self {
        Self {
            gp_seq: AtomicU64::new(0),
            gp_seq_polled: AtomicU64::new(0),
            gp_seq_polled_snap: AtomicU64::new(0),
            gp_flags: AtomicU32::new(0),
            gp_state: AtomicU32::new(RCU_GP_IDLE),
            gp_kthread: AtomicPtr::new(core::ptr::null_mut()),
            gp_wq: WaitQueueHead::new(),
            gp_start: AtomicU64::new(0),
            gp_activity: AtomicU64::new(0),
            gp_req_activity: AtomicU64::new(0),
            gp_end: AtomicU64::new(0),
            gp_max: AtomicU64::new(0),
            n_force_qs: AtomicU64::new(0),
            n_qs: AtomicU64::new(0),
            jiffies_stall: AtomicU64::new(0),
            jiffies_resched: AtomicU64::new(0),
            jiffies_force_qs: AtomicU64::new(0),
        }
    }
}

pub(crate) static RCU_DATA: [RcuData; MAX_CPUS] = [const { RcuData::new() }; MAX_CPUS];
pub(crate) static RCU_NODE: RcuNode = RcuNode {
    lock: RawSpinlock::new(),
    fqslock: RawSpinlock::new(),
    qsmask: AtomicU64::new(0),
    qsmaskinit: AtomicU64::new(0),
    gp_seq: AtomicU64::new(0),
    gp_seq_needed: AtomicU64::new(0),
    completedqs: AtomicU64::new(0),
};
static RCU_STATE: RcuState = RcuState::new();

// ============================================================================
// Context tracking (kernel/context_tracking.c): the dyntick counter
// ============================================================================

/// ct->state per cpu: the RCU_DYNTICKS_IDX bit set means RCU is watching
/// the cpu (kernel code runs that may hold read-side sections); clear
/// means an extended quiescent state. Every transition adds
/// RCU_DYNTICKS_IDX, so the carry counter advances and no two states
/// ever compare equal.
///
/// Form-2 word (INV-PCPU-4): rcu_is_watching() is reachable from
/// arbitrary task context (might_sleep paths, NOHZ decisions) AND from
/// NMI — the reference reads it with one this_cpu instruction and so do
/// we: on x86_64 the counter lives in the per-CPU area
/// (PerCpu.rcu_dynticks, +0x68) and every this-CPU access is one
/// `%gs:` instruction. The old form read the CPU number and indexed
/// the array with it in a second instruction; from preemptible task
/// context a tick in that window moved the task and the watching
/// answer described the OLD CPU (a might_sleep check that judged the
/// wrong cpu's quiescent state).
static RCU_DYNTICKS: crate::percpu::CpuWord<{crate::percpu::WORD_RCU_DYNTICKS}, {RCU_DYNTICKS_IDX}> =
    crate::percpu::CpuWord::new();
/// ct->dynticks_nmi_nesting per cpu: 1 = the outermost interrupt hit an
/// extended-quiescent cpu (3, 5, ... nested inside it); 0 = no interrupt
/// from such a cpu is in flight (2, 4, ... = interrupts that hit a
/// watching cpu).
static RCU_DYNTICKS_NMI_NESTING: [AtomicI32; MAX_CPUS] = [const { AtomicI32::new(0) }; MAX_CPUS];

#[inline]
fn this_cpu() -> usize {
    crate::arch::cpu_id() as usize
}

/// The entry points the trap and scheduler code call on every interrupt
/// and switch take this before touching the per-cpu state: a secondary
/// that is not yet accounted for (cpu id beyond the configured maximum)
/// has no rcu_data.
#[inline]
fn this_cpu_ok() -> bool {
    this_cpu() < MAX_CPUS
}

#[inline]
fn rdp_this() -> &'static RcuData {
    edges::rcu_rdp(this_cpu())
}

#[inline]
fn rnp() -> &'static RcuNode {
    edges::rcu_rnp()
}

#[inline]
fn rs() -> &'static RcuState {
    &RCU_STATE
}

#[inline]
fn jiffies() -> u64 {
    crate::drivers::timer::get_jiffies()
}

#[inline]
fn time_after(a: u64, b: u64) -> bool {
    (a as i64).wrapping_sub(b as i64) > 0
}

/// static __always_inline bool ct_rcu_watching(void)
#[inline]
pub fn ct_rcu_watching() -> bool {
    // Form 2 (INV-PCPU-1): one `%gs:` load — the CPU number is never
    // materialized (this function also runs in NMI, where no pin may be
    // taken; the single instruction needs none).
    RCU_DYNTICKS.load() & RCU_DYNTICKS_IDX != 0
}

/// bool rcu_is_watching(void)
#[inline]
pub fn rcu_is_watching() -> bool {
    ct_rcu_watching()
}

/// ct_kernel_enter_state(): RCU is now watching. Form 2: one
/// `lock xadd` against this CPU's word (the reference's
/// this_cpu_add of RCU_DYNTICKS_IDX).
#[inline]
fn ct_kernel_enter_state() {
    RCU_DYNTICKS.fetch_add(RCU_DYNTICKS_IDX);
}

/// ct_kernel_exit_state(): RCU is no longer watching. Form 2: one
/// `lock xadd`.
#[inline]
fn ct_kernel_exit_state() {
    RCU_DYNTICKS.fetch_add(RCU_DYNTICKS_IDX);
}

/// void ct_nmi_enter(void) — every hardware interrupt entry. An interrupt
/// that hits an extended-quiescent cpu makes RCU watch again for its
/// duration; the odd nesting count remembers that it has to stop
/// watching again on exit.
#[inline]
pub fn ct_irq_enter() {
    if this_cpu() >= MAX_CPUS {
        return;
    }
    // Context verdict (INV-PCPU-1 audit): hardirq entry — the trap
    // books HARDIRQ_OFFSET before the C entry runs, so this CPU cannot
    // be left between the reads and the stores; the NMI_NESTING row and
    // the (form-2) dynticks word all name this CPU.
    let cpu = this_cpu();
    let nesting = &RCU_DYNTICKS_NMI_NESTING[cpu];
    if RCU_DYNTICKS.load() & RCU_DYNTICKS_IDX == 0 {
        ct_kernel_enter_state();
        nesting.store(1, Ordering::SeqCst);
    } else {
        nesting.fetch_add(2, Ordering::SeqCst);
    }
}

/// void ct_nmi_exit(void) — the outermost irq_exit() of an interrupt that
/// hit an extended-quiescent cpu restores the quiescent state. The
/// reference runs the softirqs first and this last (irq_exit():
/// __irq_exit_rcu() then ct_irq_exit()), so softirq handlers run while
/// RCU is watching.
#[inline]
pub fn ct_irq_exit() {
    if this_cpu() >= MAX_CPUS {
        return;
    }
    // Context verdict (INV-PCPU-1 audit): hardirq exit — same booking
    // as ct_irq_enter (see there).
    let cpu = this_cpu();
    let nesting = &RCU_DYNTICKS_NMI_NESTING[cpu];
    let n = nesting.load(Ordering::Relaxed);
    if n != 1 {
        nesting.store(n - 2, Ordering::SeqCst);
        return;
    }
    // This interrupt hit an RCU-idle cpu; restore RCU idleness.
    nesting.store(0, Ordering::SeqCst);
    ct_kernel_exit_state();
}

/// void ct_idle_enter(void) — the idle loop is an extended quiescent
/// state. The reference pairs enter/exit strictly inside do_idle(); Rux's
/// idle loop re-enters its idle section on several paths, so the current
/// watching bit decides (idempotent). The invariant either way: a halted
/// cpu is extended-quiescent, a running one is watched.
#[inline]
pub fn ct_idle_enter() {
    // INV-PCPU-1 (form 1): the idle loop runs in task context with the
    // tick able to preempt it into schedule(), so the NMI_NESTING row
    // access (a plain array — this is NOT a form-2 word) needs the pin
    // between the CPU read and the store; a stale number there stranded
    // a nesting count on the wrong CPU's row. The dynticks word itself
    // is form 2 (single instruction, no pin needed).
    let p = crate::percpu::pin();
    if p.cpu() >= MAX_CPUS {
        drop(p);
        return;
    }
    if ct_rcu_watching() {
        ct_kernel_exit_state();
        RCU_DYNTICKS_NMI_NESTING[p.cpu()].store(0, Ordering::SeqCst);
    }
    drop(p);
}

/// void ct_idle_exit(void)
#[inline]
pub fn ct_idle_exit() {
    // INV-PCPU-1 (form 1): see ct_idle_enter (NMI_NESTING row; the
    // dynticks word is form 2).
    let p = crate::percpu::pin();
    if p.cpu() >= MAX_CPUS {
        drop(p);
        return;
    }
    if !ct_rcu_watching() {
        ct_kernel_enter_state();
    }
    drop(p);
}

/// int rcu_dynticks_snap(int cpu)
fn rcu_dynticks_snap(cpu: usize) -> u32 {
    // Fundamental RCU ordering guarantee.
    core::sync::atomic::fence(Ordering::SeqCst);
    // Remote read of the form-2 word (the reference's per_cpu()).
    RCU_DYNTICKS.load_of(cpu)
}

/// static bool rcu_dynticks_in_eqs(int snap)
fn rcu_dynticks_in_eqs(snap: u32) -> bool {
    snap & RCU_DYNTICKS_IDX == 0
}

/// static bool rcu_dynticks_in_eqs_since(struct rcu_data *rdp, int snap):
/// the cpu changed its state since the snapshot, so it crossed an
/// extended-quiescent boundary.
fn rcu_dynticks_in_eqs_since(cpu: usize, snap: u32) -> bool {
    snap != rcu_dynticks_snap(cpu)
}

/// notrace void rcu_momentary_dyntick_idle(void): called from a
/// quiescent point of watching kernel code; flip to extended-quiescent
/// and back so the kthread sees the counter move.
pub fn rcu_momentary_dyntick_idle() {
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    // It is illegal to call this from an extended-quiescent state: there
    // is no watching window to bracket.
    if RCU_DYNTICKS.load() & RCU_DYNTICKS_IDX == 0 {
        return;
    }
    RCU_DYNTICKS.fetch_add(2 * RCU_DYNTICKS_IDX);
}

// ============================================================================
// Public API: read side
// ============================================================================

/// Enter an RCU read-side critical section (preempt_disable).
#[inline]
pub fn rcu_read_lock() {
    crate::interrupt::preempt::preempt_count_add(
        crate::interrupt::preempt::PREEMPT_OFFSET,
    );
}

/// Exit an RCU read-side critical section (preempt_enable).
#[inline]
pub fn rcu_read_unlock() {
    crate::interrupt::preempt::preempt_count_sub(
        crate::interrupt::preempt::PREEMPT_OFFSET,
    );
}

// ============================================================================
// Quiescent-state recording
// ============================================================================

/// void rcu_qs(void): note on this cpu that a quiescent state went by;
/// rcu_core() reports it. No memory barrier: only cpu-local state, which
/// other cpus neither access nor modify while the cpu is online.
#[inline]
pub fn rcu_qs() {
    if !this_cpu_ok() {
        return;
    }
    let rdp = rdp_this();
    if rdp.cpu_no_qs_norm.load(Ordering::Relaxed) && rdp.core_needs_qs.load(Ordering::Relaxed) {
        rdp.cpu_no_qs_norm.store(false, Ordering::Relaxed);
        rs().n_qs.fetch_add(1, Ordering::Relaxed);
    }
}

/// void rcu_softirq_qs(void): between softirq handlers — a handler that
/// ended every read-side section it held is a quiescent point.
#[inline]
pub fn rcu_softirq_qs() {
    rcu_qs();
}

/// static void rcu_note_voluntary_context_switch(struct task_struct *t)
#[inline]
fn rcu_note_voluntary_context_switch() {
    rcu_qs();
    rdp_this().rcu_urgent_qs.store(false, Ordering::Relaxed);
}

/// void rcu_note_context_switch(void) (the PREEMPT_COUNT=n flavor): the
/// scheduler's switch point, called with interrupts disabled.
pub fn rcu_note_context_switch() {
    rcu_qs();
    if !this_cpu_ok() {
        return;
    }
    let rdp = rdp_this();
    // Load rcu_urgent_qs before other flags.
    if !rdp.rcu_urgent_qs.load(Ordering::Acquire) {
        return;
    }
    rdp.rcu_urgent_qs.store(false, Ordering::Relaxed);
    if rdp.rcu_need_heavy_qs.load(Ordering::Relaxed) {
        rcu_momentary_dyntick_idle();
    }
}

/// bool rcu_gp_in_progress(void)
#[inline]
fn rcu_gp_in_progress() -> bool {
    rcu_seq_state(rcu_seq_current(&rs().gp_seq)) != 0
}

/// The rcu_node lock held with interrupts disabled; dropping the guard
/// unlocks and restores the saved interrupt state.
struct NodeLock {
    irqs: bool,
}

impl NodeLock {
    /// raw_spin_lock_irqsave_rcu_node(rnp, flags)
    fn lock_irqsave() -> Self {
        let irqs = crate::arch::cpu::save_and_disable_irq();
        rnp().lock.lock();
        NodeLock { irqs }
    }
}

impl Drop for NodeLock {
    fn drop(&mut self) {
        rnp().lock.unlock();
        crate::arch::cpu::restore_irq(self.irqs);
    }
}

/// static void rcu_disable_urgency_upon_qs(struct rcu_data *rdp)
fn rcu_disable_urgency_upon_qs(rdp: &RcuData) {
    rdp.rcu_urgent_qs.store(false, Ordering::Relaxed);
    rdp.rcu_need_heavy_qs.store(false, Ordering::Relaxed);
}

/// static void zero_cpu_stall_ticks(struct rcu_data *rdp): the stall
/// clock restarts with the grace period.
fn zero_cpu_stall_ticks(_rdp: &RcuData) {}

/// static void rcu_gpnum_ovf(struct rcu_node *rnp, struct rcu_data *rdp):
/// a grace-period number that ran more than a quarter of the counter
/// past this cpu means it lost track.
fn rcu_gpnum_ovf(rnp: &RcuNode, rdp: &RcuData) {
    if ulong_cmp_lt(rdp.gp_seq.load(Ordering::Relaxed).wrapping_add(u64::MAX / 4), rnp.gp_seq.load(Ordering::Relaxed)) {
        rdp.gpwrap.store(true, Ordering::Relaxed);
    }
}

// ============================================================================
// Grace-period bookkeeping on the cpu (rcu_note_gp_changes family)
// ============================================================================

/// static bool __note_gp_changes(struct rcu_node *rnp, struct rcu_data *rdp).
/// Caller holds rnp->lock with interrupts disabled. Returns whether the
/// grace-period kthread needs to be awakened.
fn __note_gp_changes(rnp: &RcuNode, rdp: &RcuData, cpu: usize) -> bool {
    let mut ret = false;
    let rdp_old = rdp.gp_seq.load(Ordering::Relaxed);
    let rnp_seq = rnp.gp_seq.load(Ordering::Relaxed);

    if rdp_old == rnp_seq {
        return false; /* Nothing to do. */
    }

    // Handle the ends of any preceding grace periods first.
    if rcu_seq_completed_gp(rdp_old, rnp_seq) || rdp.gpwrap.load(Ordering::Relaxed) {
        ret = rcu_advance_cbs(rnp, rdp, cpu); /* Advance CBs. */
        rdp.core_needs_qs.store(false, Ordering::Relaxed);
    } else {
        ret = rcu_accelerate_cbs(rnp, rdp, cpu); /* Recent CBs. */
        if rdp.core_needs_qs.load(Ordering::Relaxed) {
            let need = rnp.qsmask.load(Ordering::Relaxed) & rdp.grpmask.load(Ordering::Relaxed) != 0;
            rdp.core_needs_qs.store(need, Ordering::Relaxed);
        }
    }

    // Now handle the beginnings of any new-to-this-CPU grace periods.
    if rcu_seq_new_gp(rdp_old, rnp_seq) || rdp.gpwrap.load(Ordering::Relaxed) {
        // If the current grace period is waiting for this CPU, set up to
        // detect a quiescent state, otherwise don't go looking for one.
        let need_qs = rnp.qsmask.load(Ordering::Relaxed) & rdp.grpmask.load(Ordering::Relaxed) != 0;
        rdp.cpu_no_qs_norm.store(need_qs, Ordering::Relaxed);
        rdp.core_needs_qs.store(need_qs, Ordering::Relaxed);
        zero_cpu_stall_ticks(rdp);
    }
    rdp.gp_seq.store(rnp_seq, Ordering::Relaxed);
    if ulong_cmp_lt(rdp.gp_seq_needed.load(Ordering::Relaxed), rnp.gp_seq_needed.load(Ordering::Relaxed))
        || rdp.gpwrap.load(Ordering::Relaxed)
    {
        rdp.gp_seq_needed.store(rnp.gp_seq_needed.load(Ordering::Relaxed), Ordering::Relaxed);
    }
    rdp.gpwrap.store(false, Ordering::Relaxed);
    rcu_gpnum_ovf(rnp, rdp);
    ret
}

/// static void note_gp_changes(struct rcu_data *rdp): the cpu-local state
/// is synchronized with the node; the node lock is only tried for — a
/// lost race costs one tick (the next rcu_pending()).
fn note_gp_changes(rdp: &RcuData, cpu: usize) {
    let irqs = crate::arch::cpu::save_and_disable_irq();
    let rnp = rnp();
    let unchanged = rdp.gp_seq.load(Ordering::Relaxed) == rcu_seq_current(&rnp.gp_seq)
        && !rdp.gpwrap.load(Ordering::Relaxed);
    if unchanged || !rnp.lock.try_lock() {
        /* w/out lock, or: irqs already off, so later. */
        crate::arch::cpu::restore_irq(irqs);
        return;
    }
    let needwake = __note_gp_changes(rnp, rdp, cpu);
    rnp.lock.unlock();
    crate::arch::cpu::restore_irq(irqs);
    if needwake {
        rcu_gp_kthread_wake();
    }
}

/// static int rcu_report_qs_rdp(struct rcu_data *rdp): report this cpu's
/// recorded quiescent state upwards. Called from this cpu.
fn rcu_report_qs_rdp(rdp: &RcuData, cpu: usize) {
    let _guard = NodeLock::lock_irqsave();
    let rnp = rnp();
    if rdp.cpu_no_qs_norm.load(Ordering::Relaxed)
        || rdp.gp_seq.load(Ordering::Relaxed) != rnp.gp_seq.load(Ordering::Relaxed)
        || rdp.gpwrap.load(Ordering::Relaxed)
    {
        // The grace period in which this quiescent state was recorded has
        // ended, so don't report it upwards. We will instead need a new
        // quiescent state that lies within the current grace period.
        rdp.cpu_no_qs_norm.store(true, Ordering::Relaxed); /* need qs for new gp. */
        return;
    }
    let mask = rdp.grpmask.load(Ordering::Relaxed);
    rdp.core_needs_qs.store(false, Ordering::Relaxed);
    if rnp.qsmask.load(Ordering::Relaxed) & mask == 0 {
        return;
    }
    // This GP can't end until cpu checks in, so all of our callbacks can
    // be processed during the next GP.
    rcu_disable_urgency_upon_qs(rdp);
    rcu_report_qs_rnp(mask, rnp, rnp.gp_seq.load(Ordering::Relaxed), _guard);
}

/// static void rcu_report_qs_rnp(unsigned long mask, struct rcu_node *rnp,
/// unsigned long gps, unsigned long flags). Caller holds rnp->lock with
/// interrupts off; the lock is released before return.
fn rcu_report_qs_rnp(mask: u64, rnp: &RcuNode, gps: u64, guard: NodeLock) {
    // A single-node tree: no walk upwards.
    if (!(rnp.qsmask.load(Ordering::Relaxed) & mask != 0) && mask != 0) || rnp.gp_seq.load(Ordering::Relaxed) != gps {
        // Our bit has already been cleared, or the relevant grace period
        // is already over, so done.
        drop(guard);
        return;
    }
    rnp.qsmask.fetch_and(!mask, Ordering::SeqCst);
    if rnp.qsmask.load(Ordering::SeqCst) != 0 {
        // Other bits still set at this level, so done.
        drop(guard);
        return;
    }
    rnp.completedqs.store(rnp.gp_seq.load(Ordering::Relaxed), Ordering::Relaxed);
    // Get here if we are the last cpu to pass through a quiescent state
    // for this grace period. rcu_report_qs_rsp() cleans up and starts the
    // next grace period if one is needed.
    rcu_report_qs_rsp(guard);
}

/// static void rcu_report_qs_rsp(unsigned long flags): report a full set
/// of quiescent states; wake the grace-period kthread so it ends the
/// grace period.
fn rcu_report_qs_rsp(guard: NodeLock) {
    rs().gp_flags.fetch_or(RCU_GP_FLAG_FQS, Ordering::SeqCst);
    drop(guard);
    rcu_gp_kthread_wake();
}

/// static void rcu_check_quiescent_state(struct rcu_data *rdp)
fn rcu_check_quiescent_state(rdp: &RcuData, cpu: usize) {
    // Check for grace-period ends and beginnings.
    note_gp_changes(rdp, cpu);

    // Does this CPU still need to do its part for current grace period?
    // If no, return and let the other CPUs do their part as well.
    if !rdp.core_needs_qs.load(Ordering::Relaxed) {
        return;
    }

    // Was there a quiescent state since the beginning of the grace
    // period? If no, then exit and wait for the next call.
    if rdp.cpu_no_qs_norm.load(Ordering::Relaxed) {
        return;
    }

    // Tell RCU we are done (but rcu_report_qs_rdp() will be the judge).
    rcu_report_qs_rdp(rdp, cpu);
}

// ============================================================================
// The scheduler tick entry
// ============================================================================

/// static int rcu_pending(int user): is there immediate RCU work for this
/// cpu? Called with interrupts disabled.
fn rcu_pending(user: bool) -> bool {
    let rdp = rdp_this();
    let rnp = rnp();
    let cpu = this_cpu();

    // Check for CPU stalls, if enabled.
    check_cpu_stall(rdp, cpu);

    // Is the RCU core waiting for a quiescent state from this CPU?
    let gp_in_progress = rcu_gp_in_progress();
    if rdp.core_needs_qs.load(Ordering::Relaxed) && !rdp.cpu_no_qs_norm.load(Ordering::Relaxed) && gp_in_progress {
        return true;
    }

    // Does this CPU have callbacks ready to invoke?
    if edges::rcu_seg_ready_cbs(cpu) {
        return true;
    }

    // Has RCU gone idle with this CPU needing another grace period?
    if !gp_in_progress && edges::rcu_seg_enabled(cpu)
        && !edges::rcu_seg_restempty(cpu, RCU_NEXT_READY_TAIL)
    {
        return true;
    }

    // Have RCU grace period completed or started?  (outside lock)
    if rcu_seq_current(&rnp.gp_seq) != rdp.gp_seq.load(Ordering::Relaxed)
        || rdp.gpwrap.load(Ordering::Relaxed)
    {
        return true;
    }

    // nothing to do
    false
}

/// void rcu_sched_clock_irq(int user): invoked from each scheduling-clock
/// interrupt.
pub fn rcu_sched_clock_irq(user: bool) {
    if !this_cpu_ok() {
        return;
    }
    let rdp = rdp_this();
    // The load-acquire pairs with the store-release setting to true.
    if rdp.rcu_urgent_qs.load(Ordering::Acquire) {
        // Idle and userspace execution already are quiescent states.
        if !rcu_is_cpu_rrupt_from_idle() && !user {
            crate::sched::set_need_resched();
        }
        rdp.rcu_urgent_qs.store(false, Ordering::Relaxed);
    }
    rcu_flavor_sched_clock_irq(user);
    if rcu_pending(user) {
        invoke_rcu_core();
    }
    if user || rcu_is_cpu_rrupt_from_idle() {
        rcu_note_voluntary_context_switch();
    }
}

/// static void rcu_flavor_sched_clock_irq(int user): is this cpu in a
/// non-context-switch quiescent state — user mode, the idle loop, or
/// kernel code holding no preempt count?
fn rcu_flavor_sched_clock_irq(user: bool) {
    if user
        || rcu_is_cpu_rrupt_from_idle()
        || crate::interrupt::preempt::preempt_count() == crate::interrupt::preempt::HARDIRQ_OFFSET
    {
        // Get here if this CPU took its interrupt from user mode, from
        // the idle loop without this being a nested interrupt, or while
        // not holding the task preempt count. In this case, the CPU is in
        // a quiescent state, so note it. No memory barrier is required
        // because rcu_qs() references only cpu-local variables.
        rcu_qs();
    }
}

/// int rcu_is_cpu_rrupt_from_idle(void): the outermost interrupt in
/// flight hit the cpu in an extended-quiescent state (ct_irq_enter()
/// took the nesting count to 1). An interrupt that hits the idle task
/// while it is being watched — between tick_nohz_idle_exit() and its
/// schedule() — does not count: that code may hold a read-side section.
#[inline]
fn rcu_is_cpu_rrupt_from_idle() -> bool {
    let cpu = this_cpu();
    cpu < MAX_CPUS && RCU_DYNTICKS_NMI_NESTING[cpu].load(Ordering::Relaxed) == 1
}

/// static void invoke_rcu_core(void)
fn invoke_rcu_core() {
    if !crate::sched::sched::cpu_online(this_cpu()) {
        return;
    }
    crate::interrupt::softirq::raise_softirq(crate::interrupt::softirq::SoftirqIndex::Rcu as usize);
}

// ============================================================================
// Callback queueing and the per-cpu callback list
// ============================================================================

/// void call_rcu(struct rcu_head *head, rcu_callback_t func) — queue a
/// callback to run (in softirq context, on this cpu) once every
/// pre-existing RCU read-side critical section has ended.
///
/// The object embedding `head` must stay alive until its callback has
/// returned; the callback must not sleep. Safe from any context.
pub fn call_rcu(head: *const RcuHead, func: RcuCallback) {
    // __call_rcu_common(): head->func = func; head->next = NULL.
    edges::rcu_head_setup(head, func);

    let flags = crate::arch::cpu::save_and_disable_irq();
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        crate::arch::cpu::restore_irq(flags);
        return;
    }
    // Very early boot, before rcu_init(): initialize if needed and then
    // drop through to queue the callback.
    if !edges::rcu_seg_enabled(cpu) {
        if edges::rcu_seg_empty(cpu) {
            edges::rcu_seg_init(cpu);
        }
    }
    edges::rcu_seg_enqueue(cpu, head.cast_mut());
    __call_rcu_core(cpu, flags);
    crate::arch::cpu::restore_irq(flags);
}

/// static void __call_rcu_core(struct rcu_data *rdp, struct rcu_head *head,
/// unsigned long flags)
fn __call_rcu_core(cpu: usize, flags: bool) {
    let rdp = edges::rcu_rdp(cpu);

    // If called from an extended quiescent state, invoke the RCU core in
    // order to force a re-evaluation of RCU's idleness.
    if !rcu_is_watching() {
        invoke_rcu_core();
    }
    // If interrupts were disabled or the cpu is offline, don't invoke the
    // RCU core (the next tick's rcu_pending() will).
    if !flags || !crate::sched::sched::cpu_online(cpu) {
        return;
    }
    // Force the grace period if too many callbacks or too long waiting.
    // Enforce hysteresis, and don't invoke rcu_force_quiescent_state()
    // if some other CPU has recently done so.
    if edges::rcu_seg_n_cbs(cpu) > rdp.qlen_last_fqs_check.load(Ordering::Relaxed) + QHIMARK {
        // Are we ignoring a completed grace period?
        note_gp_changes(rdp, cpu);
        // Start a new grace period if one not already started.
        if !rcu_gp_in_progress() {
            rcu_accelerate_cbs_unlocked(rnp(), rdp, cpu);
        } else {
            // Give the grace period a kick.
            rdp.blimit.store(DEFAULT_MAX_RCU_BLIMIT, Ordering::Relaxed);
            if rs().n_force_qs.load(Ordering::Relaxed) == rdp.n_force_qs_snap.load(Ordering::Relaxed) {
                rcu_force_quiescent_state();
            }
            rdp.n_force_qs_snap.store(rs().n_force_qs.load(Ordering::Relaxed), Ordering::Relaxed);
            rdp.qlen_last_fqs_check.store(edges::rcu_seg_n_cbs(cpu), Ordering::Relaxed);
        }
    }
}

/// static bool rcu_start_this_gp(struct rcu_node *rnp_start, struct rcu_data *rdp,
/// unsigned long gp_seq_req): request the start of grace period
/// `gp_seq_req`. Caller holds rnp->lock with interrupts off and keeps it
/// (a single-node tree never unlocks the leaf). Returns whether the
/// grace-period kthread must be awakened.
fn rcu_start_this_gp(rnp: &RcuNode, _rdp: &RcuData, gp_seq_req: u64) -> bool {
    // Use funnel locking to either acquire the root rcu_node structure's
    // lock or bail out if the need for this grace period has already been
    // recorded -- or if that grace period has in fact already started.
    if ulong_cmp_ge(rnp.gp_seq_needed.load(Ordering::Relaxed), gp_seq_req)
        || rcu_seq_started(&rnp.gp_seq, gp_seq_req)
    {
        return false; /* Prestarted. */
    }
    rnp.gp_seq_needed.store(gp_seq_req, Ordering::Relaxed);
    if rcu_seq_state(rcu_seq_current(&rnp.gp_seq)) != 0 {
        // We just marked the node, and a grace period is in progress,
        // which means that rcu_gp_cleanup() will see the marking. Bail to
        // reduce contention.
        return false;
    }

    // If GP already in progress, just leave, otherwise start one.
    if rcu_gp_in_progress() {
        return false;
    }
    rs().gp_flags.fetch_or(RCU_GP_FLAG_INIT, Ordering::SeqCst);
    rs().gp_req_activity.store(jiffies(), Ordering::Relaxed);
    if rs().gp_kthread.load(Ordering::Relaxed).is_null() {
        return false;
    }
    true /* Caller must wake GP kthread. */
}


/// static bool rcu_future_gp_cleanup(struct rcu_node *rnp): clean up any
/// old requests for the just-ended grace period; return whether more are
/// pending.
fn rcu_future_gp_cleanup(rnp: &RcuNode) -> bool {
    let needmore = ulong_cmp_lt(rnp.gp_seq.load(Ordering::Relaxed), rnp.gp_seq_needed.load(Ordering::Relaxed));
    if !needmore {
        rnp.gp_seq_needed.store(rnp.gp_seq.load(Ordering::Relaxed), Ordering::Relaxed); /* Avoid counter wrap. */
    }
    needmore
}

/// static void rcu_gp_kthread_wake(void): awaken the grace-period
/// kthread — unless this is the kthread itself outside interrupt context
/// (it is about to sleep on purpose or will re-check), or there is
/// nothing for it to do.
fn rcu_gp_kthread_wake() {
    let t = rs().gp_kthread.load(Ordering::Relaxed);
    let is_self = crate::sched::current().map(|c| c as *const Task as *mut Task == t).unwrap_or(false);
    if (is_self && !crate::interrupt::preempt::in_irq() && !crate::interrupt::preempt::in_softirq())
        || rs().gp_flags.load(Ordering::Relaxed) == 0
        || t.is_null()
    {
        return;
    }
    rs().gp_wq.wake_up_one();
}

/// static bool rcu_accelerate_cbs(struct rcu_node *rnp, struct rcu_data *rdp):
/// if there is room, assign a ->gp_seq number to any callbacks on this
/// cpu that have not already been assigned one, and accelerate any that
/// were assigned one that has since proven too conservative. Caller holds
/// rnp->lock with interrupts disabled. Returns whether the grace-period
/// kthread needs to be awakened.
fn rcu_accelerate_cbs(rnp: &RcuNode, rdp: &RcuData, cpu: usize) -> bool {
    let mut ret = false;

    // If no pending (not yet ready to invoke) callbacks, nothing to do.
    if !edges::rcu_seg_pend_cbs(cpu) {
        return false;
    }

    // Callbacks are often registered with incomplete grace-period
    // information: the exact number needs the global lock, so RCU makes a
    // conservative estimate at queue time and improves it here, which
    // accelerates callback invocation to an earlier grace-period number.
    let gp_seq_req = rcu_seq_snap(&rs().gp_seq);
    if edges::rcu_seg_accelerate(cpu, gp_seq_req) {
        ret = rcu_start_this_gp(rnp, rdp, gp_seq_req);
    }
    ret
}

/// static void rcu_accelerate_cbs_unlocked(struct rcu_node *rnp, struct rcu_data *rdp):
/// the leaf lock is not held; consult the cpu's cached ->gp_seq_needed
/// and only lock when a new request must be made.
fn rcu_accelerate_cbs_unlocked(rnp: &RcuNode, rdp: &RcuData, cpu: usize) {
    let c = rcu_seq_snap(&rs().gp_seq);
    if !rdp.gpwrap.load(Ordering::Relaxed)
        && ulong_cmp_ge(rdp.gp_seq_needed.load(Ordering::Relaxed), c)
    {
        // Old request still live, so mark recent callbacks.
        let irqs = crate::arch::cpu::save_and_disable_irq();
        edges::rcu_seg_accelerate(cpu, c);
        restore_irq(irqs);
        return;
    }
    let guard = NodeLock::lock_irqsave();
    let needwake = rcu_accelerate_cbs(rnp, rdp, cpu);
    drop(guard);
    if needwake {
        rcu_gp_kthread_wake();
    }
}

/// static bool rcu_advance_cbs(struct rcu_node *rnp, struct rcu_data *rdp):
/// move the callbacks whose grace period completed to DONE, then compact
/// and classify the rest. Caller holds rnp->lock, interrupts disabled.
fn rcu_advance_cbs(rnp: &RcuNode, rdp: &RcuData, cpu: usize) -> bool {
    if !edges::rcu_seg_pend_cbs(cpu) {
        return false;
    }
    // Find all callbacks whose ->gp_seq numbers indicate that they are
    // ready to invoke, and put them into the RCU_DONE_TAIL segment.
    edges::rcu_seg_advance(cpu, rnp.gp_seq.load(Ordering::Relaxed));
    // Classify any remaining callbacks.
    rcu_accelerate_cbs(rnp, rdp, cpu)
}

#[inline]
fn restore_irq(irqs: bool) {
    crate::arch::cpu::restore_irq(irqs);
}

// ============================================================================
// Callback invocation: rcu_do_batch
// ============================================================================

/// static void rcu_do_batch(struct rcu_data *rdp): invoke the callbacks
/// that made it to the end of their grace period, throttled by
/// rdp->blimit. Runs in softirq context on the cpu that queued them.
fn rcu_do_batch(cpu: usize) {
    let rdp = edges::rcu_rdp(cpu);
    let mut rcl = RcuCblist { head: core::ptr::null_mut(), tail: core::ptr::null_mut(), len: 0 };
    edges::rcu_cblist_init(&mut rcl);
    let mut count: i64 = 0;

    // If no callbacks are ready, just return.
    if !edges::rcu_seg_ready_cbs(cpu) {
        return;
    }

    // Extract the list of ready callbacks, disabling IRQs to prevent
    // races with call_rcu() from interrupt handlers. Leave the callback
    // counts: rcu_barrier() needs to be conservative.
    let irqs = crate::arch::cpu::save_and_disable_irq();
    let pending = edges::rcu_seg_get_seglen(cpu, RCU_DONE_TAIL);
    let bl = core::cmp::max(rdp.blimit.load(Ordering::Relaxed), pending >> 7);
    edges::rcu_seg_extract_done_cbs(cpu, &mut rcl);
    restore_irq(irqs);

    // Invoke callbacks.
    loop {
        let rhp = edges::rcu_cblist_dequeue(&mut rcl);
        if rhp.is_null() {
            break;
        }
        let f = edges::rcu_cb_invoke(rhp);
        f(rhp);
        count += 1;
        // Stop only if limit reached and CPU has something to do.
        if count >= bl && (crate::sched::sched::need_resched() || !crate::sched::sched::cpu_running_idle(cpu)) {
            break;
        }
    }

    // Update counts and requeue any remaining callbacks.
    let irqs = crate::arch::cpu::save_and_disable_irq();
    edges::rcu_seg_insert_done_cbs(cpu, &mut rcl);
    edges::rcu_seg_add_len(cpu, -count);
    rdp.n_cbs_invoked.fetch_add(count as u64, Ordering::Relaxed);

    // Reinstate batch limit if we have worked down the excess.
    let n = edges::rcu_seg_n_cbs(cpu);
    if rdp.blimit.load(Ordering::Relaxed) >= DEFAULT_MAX_RCU_BLIMIT && n <= QLOWMARK {
        rdp.blimit.store(DEFAULT_RCU_BLIMIT, Ordering::Relaxed);
    }
    // Reset ->qlen_last_fqs_check trigger if enough CBs have drained.
    if n == 0 && rdp.qlen_last_fqs_check.load(Ordering::Relaxed) != 0 {
        rdp.qlen_last_fqs_check.store(0, Ordering::Relaxed);
        rdp.n_force_qs_snap.store(rs().n_force_qs.load(Ordering::Relaxed), Ordering::Relaxed);
    } else if n < rdp.qlen_last_fqs_check.load(Ordering::Relaxed) - QHIMARK {
        rdp.qlen_last_fqs_check.store(n, Ordering::Relaxed);
    }
    restore_irq(irqs);
}

// ============================================================================
// rcu_core — the softirq handler
// ============================================================================

/// static void rcu_core(void): per-cpu RCU core processing, softirq
/// context.
fn rcu_core() {
    let cpu = this_cpu();
    if cpu >= MAX_CPUS {
        return;
    }
    let rdp = edges::rcu_rdp(cpu);
    let rnp = rnp();

    if !crate::sched::sched::cpu_online(cpu) {
        return;
    }

    // Update RCU state based on any recent quiescent states.
    rcu_check_quiescent_state(rdp, cpu);

    // No grace period and unregistered callbacks?
    if !rcu_gp_in_progress() && edges::rcu_seg_enabled(cpu) {
        let need_accel = {
            let irqs = crate::arch::cpu::save_and_disable_irq();
            let need = !edges::rcu_seg_restempty(cpu, RCU_NEXT_READY_TAIL);
            restore_irq(irqs);
            need
        };
        if need_accel {
            rcu_accelerate_cbs_unlocked(rnp, rdp, cpu);
        }
    }

    rcu_check_gp_start_stall(rnp, rdp, cpu);

    // If there are callbacks ready, invoke them.
    if edges::rcu_seg_ready_cbs(cpu) {
        rcu_do_batch(cpu);
        // Re-invoke RCU core processing if there are callbacks remaining.
        if edges::rcu_seg_ready_cbs(cpu) {
            invoke_rcu_core();
        }
    }
}

/// The RCU_SOFTIRQ handler (vector 9).
pub fn rcu_softirq_handler(_nr: usize) {
    rcu_core();
}

/// static void rcu_check_gp_start_stall(struct rcu_node *rnp, struct rcu_data *rdp,
/// unsigned long gp_wait): a requested grace period that has not started
/// within a stall interval means the kthread is not getting cpu time.
fn rcu_check_gp_start_stall(rnp: &RcuNode, _rdp: &RcuData, cpu: usize) {
    if rcu_gp_in_progress() {
        return;
    }
    // Is this cpu holding callbacks that wait for a grace period to start?
    if edges::rcu_seg_restempty(cpu, RCU_NEXT_READY_TAIL) {
        return;
    }
    // No request is pending: the next rcu_core() makes one.
    if rs().gp_flags.load(Ordering::Relaxed) & RCU_GP_FLAG_INIT == 0 {
        return;
    }
    let req = rs().gp_req_activity.load(Ordering::Relaxed);
    if !time_after(jiffies(), req.wrapping_add(rcu_jiffies_till_stall_check())) {
        return;
    }
    if rs().gp_kthread.load(Ordering::Relaxed).is_null() {
        crate::pr_warn!(
            "rcu: INFO: rcu_sched grace-period kthread missing (gp_seq {:#x} requested, jiffies since request {})",
            rnp.gp_seq_needed.load(Ordering::Relaxed),
            jiffies().wrapping_sub(req)
        );
        return;
    }
    let gps = rcu_seq_current(&rnp.gp_seq);
    crate::pr_warn!(
        "rcu: INFO: rcu_sched self-detected grace-period start stall (gp_seq {} needed {}, jiffies since request {})",
        gps,
        rnp.gp_seq_needed.load(Ordering::Relaxed),
        jiffies().wrapping_sub(req)
    );
    dump_cpu_task(cpu);
    // Re-arm so the next report is a full stall interval away.
    rs().gp_req_activity.store(jiffies(), Ordering::Relaxed);
    rcu_gp_kthread_wake();
}

// ============================================================================
// The grace-period kthread
// ============================================================================

/// static void rcu_gp_fqs(bool first_time): do one round of
/// quiescent-state forcing.
fn rcu_gp_fqs(first_time: bool) {
    rs().gp_activity.store(jiffies(), Ordering::Relaxed);
    rs().n_force_qs.fetch_add(1, Ordering::Relaxed);

    if first_time {
        // Collect dyntick-idle snapshots.
        force_qs_rnp(QsProbe::SaveSnapshots);
    } else {
        // Handle dyntick-idle and offline cpus.
        force_qs_rnp(QsProbe::Implicit);
    }
    // Clear flag to prevent immediate re-entry.
    if rs().gp_flags.load(Ordering::Relaxed) & RCU_GP_FLAG_FQS != 0 {
        let _guard = NodeLock::lock_irqsave();
        rs().gp_flags.fetch_and(!RCU_GP_FLAG_FQS, Ordering::SeqCst);
    }
}

/// Which probe force_qs_rnp() applies to the cpus still owing a
/// quiescent state.
#[derive(Clone, Copy)]
enum QsProbe {
    /// dyntick_save_progress_counter: take each cpu's dyntick snapshot;
    /// a cpu found idle right away is quiescent.
    SaveSnapshots,
    /// rcu_implicit_dynticks_qs: a cpu whose dyntick counter moved since
    /// its snapshot crossed an extended-quiescent boundary.
    Implicit,
}

/// static int dyntick_save_progress_counter(struct rcu_data *rdp):
/// snapshot the cpu's dyntick counter so that we can later credit it with
/// an implicit quiescent state. Returns 1 if the cpu is dynticks-idle,
/// which is an extended quiescent state.
fn dyntick_save_progress_counter(rdp: &RcuData, cpu: usize) -> i32 {
    let snap = rcu_dynticks_snap(cpu);
    rdp.dynticks_snap.store(snap, Ordering::Relaxed);
    if rcu_dynticks_in_eqs(snap) {
        rcu_gpnum_ovf(rnp(), rdp);
        return 1;
    }
    0
}

/// static int rcu_implicit_dynticks_qs(struct rcu_data *rdp). Returns
/// positive if the cpu passed through a quiescent state by virtue of its
/// dyntick counter, negative if it needs a forced reschedule, zero
/// otherwise. Caller holds rnp->lock with interrupts off.
fn rcu_implicit_dynticks_qs(rdp: &RcuData, cpu: usize) -> i32 {
    let mut ret = 0;

    // If the CPU passed through or entered a dyntick-idle phase, then we
    // can safely pretend that the CPU already acknowledged the request to
    // pass through a quiescent state: that CPU cannot possibly be in an
    // RCU read-side critical section that started before the beginning of
    // the current grace period.
    if rcu_dynticks_in_eqs_since(cpu, rdp.dynticks_snap.load(Ordering::Relaxed)) {
        rcu_gpnum_ovf(rnp(), rdp);
        return 1;
    }

    // A CPU running for an extended time within the kernel can delay RCU
    // grace periods: at age jiffies_to_sched_qs set rcu_urgent_qs, at
    // twice that age set both rcu_need_heavy_qs and rcu_urgent_qs. The
    // unsynchronized per-cpu stores are safe because they are repeated if
    // this cpu failed to pass through a quiescent state.
    let jtsq = jiffies_to_sched_qs();
    let gp_start = rs().gp_start.load(Ordering::Relaxed);
    if !rdp.rcu_need_heavy_qs.load(Ordering::Relaxed) && time_after(jiffies(), gp_start.wrapping_add(jtsq * 2)) {
        rdp.rcu_need_heavy_qs.store(true, Ordering::Relaxed);
        // Store rcu_need_heavy_qs before rcu_urgent_qs.
        rdp.rcu_urgent_qs.store(true, Ordering::Release);
    } else if time_after(jiffies(), gp_start.wrapping_add(jtsq)) {
        rdp.rcu_urgent_qs.store(true, Ordering::Relaxed);
    }

    // If more than halfway to RCU CPU stall-warning time, invoke
    // resched_cpu() more frequently to try to loosen things up a bit.
    if time_after(jiffies(), rs().jiffies_resched.load(Ordering::Relaxed)) {
        rs().jiffies_resched.store(jiffies().wrapping_add(jtsq), Ordering::Relaxed);
        ret = -1;
    }

    ret
}

/// static void force_qs_rnp(int (*f)(struct rcu_data *rdp)): apply the
/// probe to every cpu that has not reported a quiescent state; report the
/// ones the probe credits and force a reschedule on the ones it flags.
fn force_qs_rnp(f: QsProbe) {
    let rnp = rnp();
    let _guard = NodeLock::lock_irqsave();
    let qsmask = rnp.qsmask.load(Ordering::Relaxed);
    if qsmask == 0 {
        return;
    }
    let mut mask: u64 = 0;
    let mut rsmask: u64 = 0;
    for cpu in 0..MAX_CPUS {
        let bit = 1u64 << cpu;
        if qsmask & bit == 0 {
            continue;
        }
        let rdp = edges::rcu_rdp(cpu);
        let ret = match f {
            QsProbe::SaveSnapshots => dyntick_save_progress_counter(rdp, cpu),
            QsProbe::Implicit => rcu_implicit_dynticks_qs(rdp, cpu),
        };
        if ret > 0 {
            mask |= bit;
        }
        if ret < 0 {
            rsmask |= bit;
        }
    }
    if mask != 0 {
        // Idle/offline cpus: report (releases rnp->lock).
        rcu_report_qs_rnp(mask, rnp, rnp.gp_seq.load(Ordering::Relaxed), _guard);
    } else {
        drop(_guard);
    }
    for cpu in 0..MAX_CPUS {
        if rsmask & (1u64 << cpu) != 0 {
            crate::sched::sched::resched_cpu(cpu);
        }
    }
}

/// void rcu_force_quiescent_state(void): ask the kthread for a
/// force-quiescent-state scan.
pub fn rcu_force_quiescent_state() {
    // Funnel through the hierarchy (a single node here): the fqslock
    // admits one requester at a time.
    rnp().fqslock.lock();
    let guard = NodeLock::lock_irqsave();
    rnp().fqslock.unlock();
    if rs().gp_flags.load(Ordering::Relaxed) & RCU_GP_FLAG_FQS != 0 {
        drop(guard);
        return; /* Someone beat us to it. */
    }
    rs().gp_flags.fetch_or(RCU_GP_FLAG_FQS, Ordering::SeqCst);
    drop(guard);
    rcu_gp_kthread_wake();
}

// ============================================================================
// Waiting primitives of the kthread (swait_event_idle_timeout_exclusive
// on rcu_state.gp_wq)
// ============================================================================

/// Sleep on the kthread's wait queue until `cond` holds or `timeout`
/// jiffies pass (None = forever) — the reference's
/// swait_event_idle_timeout_exclusive(). The condition is re-checked
/// after the waiter is on the queue, so a wake that lands between the
/// first check and the sleep is never lost.
fn gp_wait(timeout: Option<u64>, cond: &dyn Fn() -> bool) {
    let Some(current) = crate::sched::current() else {
        // No task context (early boot): poll.
        while !cond() {
            core::hint::spin_loop();
        }
        return;
    };
    let task = current as *mut Task;
    let pid = current.pid();
    let deadline = timeout.map(|t| jiffies().wrapping_add(t));
    // The one-shot that ends a timed wait. Rux has no schedule_timeout();
    // a jiffy wake timer aimed at the sleeping kthread is the kernel's
    // standing idiom for timed sleeps (nanosleep, khungtaskd). It is
    // armed INSIDE the loop, after prepare_to_wait has written the
    // sleeping state and queued the entry — schedule_timeout()'s ordering:
    // a timer that fires at once then still wakes this kthread, because
    // it is already asleep as far as the wake path is concerned.
    //
    // The old form armed the timer once at entry and re-armed it only
    // after a wake, both while the kthread was still running: a timer
    // that fired in that stretch (an already-due re-arm is collected by
    // the next sweep on any cpu) had its wake dropped as a state
    // mismatch, nothing re-armed it, and the bounded wait parked with no
    // wake source at all (2026-12-06, the second park: the grace-period
    // kthread asleep in the forced-quiescent-state wait with no timer).
    let mut timer = 0u64;
    // Set when the wake-timer pool is full: the wait below is polled
    // instead, so it stays bounded.
    let mut untimed = false;
    loop {
        rs().gp_wq.prepare_to_wait(task, true, true);
        let mut done = cond();
        if !done {
            if let Some(d) = deadline {
                done = time_after(jiffies(), d);
            }
        }
        if done {
            rs().gp_wq.finish_wait(task);
            // A racing wake between prepare_to_wait and here may have
            // enqueued this kthread while it never slept — take it back
            // off (no-op when nothing did).
            crate::sched::dequeue_task(&*current);
            break;
        }
        if let Some(d) = deadline {
            // Arm, or re-arm a timer an earlier wake has consumed.
            if timer == 0 || !crate::timer::timer_pending(timer) {
                timer = crate::timer::add_timer_wakeup(d, pid);
                if timer == 0 {
                    // The wake-timer pool is full. A bounded wait must
                    // not turn into an unbounded park: leave the wait
                    // queue and poll to the deadline instead.
                    untimed = true;
                    rs().gp_wq.finish_wait(task);
                    break;
                }
            }
        }
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
        // Woken (or a stray wake): off the queue, loop and re-check.
        rs().gp_wq.finish_wait(task);
        if cond() {
            break;
        }
        if let Some(d) = deadline {
            if time_after(jiffies(), d) {
                break;
            }
        }
    }
    if timer != 0 {
        crate::timer::del_timer(timer);
    }
    if untimed {
        // No wake timer could be armed: yield until the condition or the
        // deadline. Bounded by the timeout (one to three jiffies per
        // wait), and only reached when the pool is exhausted.
        while !cond() {
            if let Some(d) = deadline {
                if time_after(jiffies(), d) {
                    break;
                }
            }
            crate::arch::cpu::restore_irq(true);
            crate::sched::yield_cpu();
        }
    }
}

/// static bool rcu_gp_fqs_check_wake(int *gfp): is it time for a
/// force-quiescent-state round?
fn rcu_gp_fqs_check_wake(gfp: &mut u32) -> bool {
    // Someone like call_rcu() requested a force-quiescent-state scan.
    *gfp = rs().gp_flags.load(Ordering::Relaxed);
    if *gfp & RCU_GP_FLAG_FQS != 0 {
        return true;
    }
    // The current grace period has completed.
    rnp().qsmask.load(Ordering::Relaxed) == 0
}

/// static noinline_for_stack void rcu_gp_fqs_loop(void): repeated
/// quiescent-state forcing until the grace period ends.
fn rcu_gp_fqs_loop() {
    let mut first_gp_fqs = true;
    let mut gf: u32 = 0;
    let mut ret = 0;
    let mut j = RCU_JIFFIES_TILL_FORCE_QS;

    loop {
        if ret == 0 || time_after(jiffies().wrapping_add(j), rs().jiffies_force_qs.load(Ordering::Relaxed)) {
            rs().jiffies_force_qs.store(jiffies().wrapping_add(j), Ordering::Relaxed);
        }
        rs().gp_state.store(RCU_GP_WAIT_FQS, Ordering::Relaxed);
        // The condition is evaluated before sleeping and on every wake;
        // each evaluation refreshes the flag snapshot in `gf`.
        {
            let gf_cell = core::cell::Cell::new(gf);
            let check = || {
                let mut g = gf_cell.get();
                let hit = rcu_gp_fqs_check_wake(&mut g);
                gf_cell.set(g);
                hit
            };
            gp_wait(Some(j), &check);
            gf = gf_cell.get();
        }
        rs().gp_state.store(RCU_GP_DOING_FQS, Ordering::Relaxed);
        // Locking provides needed memory barriers.
        //
        // Exit the loop if the rcu_node structure indicates that the
        // grace period has ended. (A single-node tree has no blocked
        // readers to test for.)
        if rnp().qsmask.load(Ordering::Relaxed) == 0 {
            break;
        }
        // If time for quiescent-state forcing, do it.
        if !time_after(rs().jiffies_force_qs.load(Ordering::Relaxed), jiffies()) || (gf & RCU_GP_FLAG_FQS != 0) {
            rcu_gp_fqs(first_gp_fqs);
            gf = 0;
            if first_gp_fqs {
                first_gp_fqs = false;
            }
            rs().gp_activity.store(jiffies(), Ordering::Relaxed);
            ret = 0; /* Force full wait till next FQS. */
            j = RCU_JIFFIES_TILL_FORCE_QS;
        } else {
            // Deal with stray wake.
            rs().gp_activity.store(jiffies(), Ordering::Relaxed);
            ret = 1; /* Keep old FQS timing. */
            let jfqs = rs().jiffies_force_qs.load(Ordering::Relaxed);
            j = if time_after(jiffies(), jfqs) { 1 } else { jfqs - jiffies() };
            gf = 0;
        }
    }
}

// ============================================================================
// Grace-period start and end (the kthread's two halves)
// ============================================================================

/// static void record_gp_stall_check_time(void)
fn record_gp_stall_check_time() {
    let dur = rcu_jiffies_till_stall_check();
    rs().jiffies_stall.store(jiffies().wrapping_add(dur), Ordering::Relaxed);
    rs().jiffies_resched.store(jiffies().wrapping_add(dur / 2), Ordering::Relaxed);
}

/// static void rcu_poll_gp_seq_start(unsigned long *snap): make the
/// polled API aware of the beginning of a grace period.
fn rcu_poll_gp_seq_start() {
    // If RCU was idle, note beginning of GP.
    if rcu_seq_state(rs().gp_seq_polled.load(Ordering::Relaxed)) == 0 {
        rcu_seq_start(&rs().gp_seq_polled);
    }
    // Either way, record current state.
    let cur = rs().gp_seq_polled.load(Ordering::Relaxed);
    rs().gp_seq_polled_snap.store(cur, Ordering::Relaxed);
}

/// static void rcu_poll_gp_seq_end(unsigned long *snap): make the polled
/// API aware of the end of a grace period.
fn rcu_poll_gp_seq_end() {
    // If the previously noted GP is still in effect, record the end of
    // that GP. Either way, zero the snapshot to avoid counter-wrap
    // problems.
    let snap = rs().gp_seq_polled_snap.load(Ordering::Relaxed);
    if snap != 0 && snap == rs().gp_seq_polled.load(Ordering::Relaxed) {
        rcu_seq_end(&rs().gp_seq_polled);
        rs().gp_seq_polled_snap.store(0, Ordering::Relaxed);
    } else {
        rs().gp_seq_polled_snap.store(0, Ordering::Relaxed);
    }
}

/// static noinline_for_stack bool rcu_gp_init(void): begin a grace
/// period; false when none was requested. Runs in the kthread.
fn rcu_gp_init() -> bool {
    let rnp = rnp();
    {
        let _guard = NodeLock::lock_irqsave();
        if rs().gp_flags.load(Ordering::Relaxed) == 0 {
            return false;
        }
        rs().gp_flags.store(0, Ordering::Relaxed); /* Clear all flags: New GP. */
    }

    // Advance to a new grace period and initialize state.
    record_gp_stall_check_time();
    // Record GP times before starting GP, hence rcu_seq_start().
    rcu_seq_start(&rs().gp_seq);
    rcu_poll_gp_seq_start();
    rs().gp_start.store(jiffies(), Ordering::Relaxed);

    // The reference's cpu-hotplug pass (qsmaskinitnext, blocked tasks)
    // has no Rux counterpart: cpus are online for good once up.

    // Set the quiescent-state-needed bits for all currently online cpus.
    // Other cpus access only the leaf, so they see no grace period in
    // progress at least until its initialization is over — and the grace
    // period cannot complete until then because this kthread handles both.
    rs().gp_state.store(RCU_GP_INIT, Ordering::Relaxed);
    {
        let guard = NodeLock::lock_irqsave();
        let cpu = this_cpu();
        let rdp = edges::rcu_rdp(cpu);
        rnp.qsmask.store(rnp.qsmaskinit.load(Ordering::Relaxed), Ordering::SeqCst);
        rnp.gp_seq.store(rcu_seq_current(&rs().gp_seq), Ordering::SeqCst);
        let _ = __note_gp_changes(rnp, rdp, cpu);
        // Quiescent states for tasks on any now-offline cpus.
        let mask = rnp.qsmask.load(Ordering::Relaxed) & !rnp.qsmaskinit.load(Ordering::Relaxed);
        if mask != 0 {
            rcu_report_qs_rnp(mask, rnp, rnp.gp_seq.load(Ordering::Relaxed), guard);
        }
    }
    rs().gp_activity.store(jiffies(), Ordering::Relaxed);
    true
}

/// static noinline void rcu_gp_cleanup(void): clean up after the old
/// grace period.
fn rcu_gp_cleanup() {
    let rnp = rnp();
    let mut needgp = false;

    rs().gp_activity.store(jiffies(), Ordering::Relaxed);
    {
        let _guard = NodeLock::lock_irqsave();
        rs().gp_end.store(jiffies(), Ordering::Relaxed);
        let gp_duration = rs().gp_end.load(Ordering::Relaxed).wrapping_sub(rs().gp_start.load(Ordering::Relaxed));
        if gp_duration > rs().gp_max.load(Ordering::Relaxed) {
            rs().gp_max.store(gp_duration, Ordering::Relaxed);
        }
        // We know the grace period is complete, but to everyone else it
        // appears to still be ongoing. It is safe to drop the lock in
        // order to mark the grace period as completed in the rcu_node.
        rcu_poll_gp_seq_end();
    }

    // Propagate the new ->gp_seq value to the rcu_node so that other cpus
    // don't have to wait until the start of the next grace period to
    // process their callbacks.
    let new_gp_seq = rcu_seq_endval(rcu_seq_current(&rs().gp_seq));
    {
        let guard = NodeLock::lock_irqsave();
        rnp.gp_seq.store(new_gp_seq, Ordering::SeqCst);
        // __note_gp_changes for the kthread's own cpu: advances its
        // callbacks to DONE.
        let cpu = this_cpu();
        let rdp = edges::rcu_rdp(cpu);
        needgp = __note_gp_changes(rnp, rdp, cpu) || needgp;
        // smp_mb() provided by prior unlock-lock pair.
        needgp = rcu_future_gp_cleanup(rnp) || needgp;
        drop(guard);
    }

    // Declare grace period done.
    {
        let guard = NodeLock::lock_irqsave();
        rcu_seq_end(&rs().gp_seq);
        rs().gp_state.store(RCU_GP_IDLE, Ordering::Relaxed);
        // Check for GP requests since above loop.
        let cpu = this_cpu();
        let rdp = edges::rcu_rdp(cpu);
        if !needgp && ulong_cmp_lt(rnp.gp_seq.load(Ordering::Relaxed), rnp.gp_seq_needed.load(Ordering::Relaxed)) {
            needgp = true;
        }
        // Advance CBs to reduce false positives below.
        let accelerated = rcu_accelerate_cbs(rnp, rdp, cpu);
        if !accelerated && needgp {
            // We get here if a grace period was needed ("needgp") and the
            // call to rcu_accelerate_cbs() did not set RCU_GP_FLAG_INIT.
            rs().gp_flags.store(RCU_GP_FLAG_INIT, Ordering::Relaxed);
            rs().gp_req_activity.store(jiffies(), Ordering::Relaxed);
        } else {
            // No need for an additional grace period, or
            // rcu_accelerate_cbs() already set RCU_GP_FLAG_INIT. Clear all
            // the other ->gp_flags bits.
            let f = rs().gp_flags.load(Ordering::Relaxed);
            rs().gp_flags.store(f & RCU_GP_FLAG_INIT, Ordering::Relaxed);
        }
        drop(guard);
    }
}

/// static int __noreturn rcu_gp_kthread(void *unused): the body of the
/// kthread that handles grace periods.
extern "C" fn rcu_gp_kthread(_unused: *mut core::ffi::c_void) -> i32 {
    loop {
        // Handle grace-period start.
        loop {
            rs().gp_state.store(RCU_GP_WAIT_GPS, Ordering::Relaxed);
            gp_wait(None, &|| rs().gp_flags.load(Ordering::Relaxed) & RCU_GP_FLAG_INIT != 0);
            rs().gp_state.store(RCU_GP_DONE_GPS, Ordering::Relaxed);
            // Locking provides needed memory barrier.
            if rcu_gp_init() {
                break;
            }
            rs().gp_activity.store(jiffies(), Ordering::Relaxed);
        }

        // Handle quiescent-state forcing.
        rcu_gp_fqs_loop();

        // Handle grace-period end.
        rs().gp_state.store(RCU_GP_CLEANUP, Ordering::Relaxed);
        rcu_gp_cleanup();
        rs().gp_state.store(RCU_GP_CLEANED, Ordering::Relaxed);
    }
}

// ============================================================================
// CPU stall warnings (print_cpu_stall / print_other_cpu_stall)
// ============================================================================

/// One line per lagging cpu: where it is in the grace period and what it
/// is running (sched_show_task() in the reference's stall report).
fn dump_cpu_task(cpu: usize) {
    let rdp = edges::rcu_rdp(cpu);
    let rnp = rnp();
    let cur = crate::sched::sched::cpu_state(cpu).current;
    let (pid, name) = if cur.is_null() {
        (0u32, "-")
    } else {
        let tk = crate::sched::edges::task_shared(cur);
        let cb = tk.comm();
        let cl = cb.iter().position(|&b| b == 0).unwrap_or(cb.len());
        (tk.pid(), core::str::from_utf8(&cb[..cl]).unwrap_or("?"))
    };
    let preempt = crate::interrupt::preempt::cpu_preempt_count(cpu);
    crate::pr_warn!(
        "rcu: cpu={} gp_seq={:#x} this_cpu_gp_seq={:#x} core_needs_qs={} cpu_no_qs={} dynticks={:#x} preempt={:#x} pid={}({})",
        cpu,
        rnp.gp_seq.load(Ordering::Relaxed),
        rdp.gp_seq.load(Ordering::Relaxed),
        rdp.core_needs_qs.load(Ordering::Relaxed) as u8,
        rdp.cpu_no_qs_norm.load(Ordering::Relaxed) as u8,
        // Remote read of the form-2 word (the reference's per_cpu()).
        RCU_DYNTICKS.load_of(cpu),
        preempt,
        pid,
        name
    );
}

/// static void print_cpu_stall(struct rcu_data *rdp): this cpu owes a
/// quiescent state to a grace period that has run past the stall limit.
fn print_cpu_stall(rdp: &RcuData, cpu: usize, gps: u64) {
    crate::pr_warn!(
        "rcu: INFO: rcu_sched self-detected stall on CPU (jiffies since grace-period start {})",
        jiffies().wrapping_sub(rs().gp_start.load(Ordering::Relaxed))
    );
    let _ = (rdp, cpu, gps);
    dump_cpu_task(this_cpu());
    crate::debug::backtrace::dump_stack();
    rs().jiffies_stall.store(jiffies().wrapping_add(rcu_jiffies_till_stall_check()), Ordering::Relaxed);
}

/// static void print_other_cpu_stall(struct rcu_data *rdp): this cpu is
/// done with the grace period, others are not.
fn print_other_cpu_stall(_rdp: &RcuData, cpu: usize, gps: u64) {
    // Re-check under the node lock: the grace period may have ended since
    // the caller's snapshot.
    let rnp = rnp();
    let lagging = {
        let _guard = NodeLock::lock_irqsave();
        if rnp.gp_seq.load(Ordering::Relaxed) != gps {
            return;
        }
        rnp.qsmask.load(Ordering::Relaxed)
    };
    if lagging == 0 {
        return;
    }
    crate::pr_warn!(
        "rcu: INFO: rcu_sched detected stalls on CPUs/tasks: (detected by cpu {}, jiffies since grace-period start {})",
        cpu,
        jiffies().wrapping_sub(rs().gp_start.load(Ordering::Relaxed))
    );
    for c in 0..MAX_CPUS {
        if lagging & (1u64 << c) != 0 {
            dump_cpu_task(c);
        }
    }
    rs().jiffies_stall.store(jiffies().wrapping_add(rcu_jiffies_till_stall_check()), Ordering::Relaxed);
}

/// static void check_cpu_stall(struct rcu_data *rdp): called from every
/// rcu_pending(); a grace period past its stall limit gets a report, this
/// cpu's own lag first.
fn check_cpu_stall(rdp: &RcuData, cpu: usize) {
    let gps = rcu_seq_current(&rs().gp_seq);
    if !rcu_gp_in_progress() {
        // Grace-period start stalls are reported by rcu_check_gp_start_stall.
        return;
    }
    if !time_after(jiffies(), rs().jiffies_stall.load(Ordering::Relaxed)) {
        return;
    }
    // An extended-quiescent cpu has nothing to report (and its tick should
    // not be running at all).
    if rcu_dynticks_in_eqs(RCU_DYNTICKS.load_of(cpu)) {
        return;
    }
    let in_mask = rnp().qsmask.load(Ordering::Relaxed) & rdp.grpmask.load(Ordering::Relaxed) != 0;
    if in_mask {
        print_cpu_stall(rdp, cpu, gps);
    } else {
        print_other_cpu_stall(rdp, cpu, gps);
    }
}

// ============================================================================
// synchronize_rcu and the polled grace-period APIs
// ============================================================================

/// struct rcu_synchronize: the on-stack callback synchronize_rcu() waits on.
#[repr(C)]
pub(crate) struct RcuSynchronize {
    pub(crate) head: RcuHead,
    pub(crate) completion: AtomicBool,
    pub(crate) task: AtomicPtr<Task>,
}

/// void wakeme_after_rcu(struct rcu_head *head): awaken the corresponding
/// task now that a grace period has elapsed.
fn wakeme_after_rcu(head: *mut RcuHead) {
    edges::rcu_synchronize_complete(head);
}

/// void __wait_rcu_gp(bool checktiny, int n, call_rcu_func_t *crcu_array,
/// struct rcu_synchronize *rs_array): one callback, then wait for it.
fn wait_rcu_gp() {
    let mut rsyn = RcuSynchronize {
        head: RcuHead::new(),
        completion: AtomicBool::new(false),
        task: AtomicPtr::new(core::ptr::null_mut()),
    };
    rsyn.task.store(
        crate::sched::current().map(|c| c as *mut Task).unwrap_or(core::ptr::null_mut()),
        Ordering::Relaxed,
    );
    call_rcu(&raw const rsyn.head, wakeme_after_rcu);
    loop {
        if edges::rcu_synchronize_done(&rsyn) {
            // Ensure GP ends before subsequent accesses.
            core::sync::atomic::fence(Ordering::SeqCst);
            return;
        }
        let Some(cur) = crate::sched::current() else {
            // No task to park: poll.
            core::hint::spin_loop();
            continue;
        };
        // wait_for_completion(): sleep uninterruptibly until wakeme_after_rcu.
        cur.set_state(crate::process::task::TaskState::new(
            crate::process::task::TaskState::UNINTERRUPTIBLE,
        ));
        // Re-check after marking sleeping: the callback may have run
        // between the check at the loop top and here.
        if edges::rcu_synchronize_done(&rsyn) {
            cur.set_state(crate::process::task::TaskState::new(
                crate::process::task::TaskState::RUNNING,
            ));
            // A racing wake may have enqueued this task while it never
            // slept — take it back off (no-op when nothing did).
            crate::sched::dequeue_task(&*cur);
            continue;
        }
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
    }
}

/// void synchronize_rcu(void): wait for a full grace period. Must be
/// called from process context, outside any RCU read-side critical
/// section.
pub fn synchronize_rcu() {
    crate::interrupt::preempt::might_sleep_check("synchronize_rcu");
    wait_rcu_gp();
}

/// unsigned long get_state_synchronize_rcu(void): snapshot the current
/// grace-period state for a later poll_state_synchronize_rcu(). Does not
/// start a grace period.
pub fn get_state_synchronize_rcu() -> u64 {
    // Any prior manipulation of RCU-protected data must happen before the
    // load from ->gp_seq.
    core::sync::atomic::fence(Ordering::SeqCst);
    rcu_seq_snap(&rs().gp_seq_polled)
}

/// unsigned long start_poll_synchronize_rcu(void): snapshot the state and
/// make sure a grace period is on its way.
pub fn start_poll_synchronize_rcu() -> u64 {
    let gp_seq = get_state_synchronize_rcu();
    // start_poll_synchronize_rcu_common(): interrupts are enabled so the
    // kthread can be awakened.
    let irqs = crate::arch::cpu::save_and_disable_irq();
    let cpu = this_cpu();
    let rdp = edges::rcu_rdp(cpu);
    let guard = NodeLock::lock_irqsave();
    let needwake = rcu_start_this_gp(rnp(), rdp, rcu_seq_snap(&rs().gp_seq));
    drop(guard);
    crate::arch::cpu::restore_irq(irqs);
    if needwake {
        rcu_gp_kthread_wake();
    }
    gp_seq
}

/// bool poll_state_synchronize_rcu(unsigned long oldstate): has a full
/// grace period elapsed since the snapshot?
pub fn poll_state_synchronize_rcu(oldstate: u64) -> bool {
    if oldstate == RCU_GET_STATE_COMPLETED || rcu_seq_done_exact(&rs().gp_seq_polled, oldstate) {
        // Ensure GP ends before subsequent accesses.
        core::sync::atomic::fence(Ordering::SeqCst);
        return true;
    }
    false
}

/// void cond_synchronize_rcu(unsigned long oldstate)
pub fn cond_synchronize_rcu(oldstate: u64) {
    if !poll_state_synchronize_rcu(oldstate) {
        synchronize_rcu();
    }
}

// ============================================================================
// Initialization
// ============================================================================

/// void __init rcu_init(void): called once during boot, before interrupts
/// are enabled.
pub fn init() {
    for cpu in 0..MAX_CPUS {
        edges::rcu_seg_init(cpu);
        let rdp = edges::rcu_rdp(cpu);
        rdp.cpu.store(cpu as u32, Ordering::Relaxed);
        rdp.grpmask.store(1u64 << cpu, Ordering::Relaxed);
    }
    crate::interrupt::softirq::open_softirq(
        crate::interrupt::softirq::SoftirqIndex::Rcu as usize,
        rcu_softirq_handler,
    );
}

/// void rcu_cpu_starting(unsigned int cpu): the cpu is now a grace-period
/// participant. A newly online cpu holds no read-side section that began
/// before the current grace period, so it reports a quiescent state at
/// once.
pub fn rcu_cpu_starting(cpu: usize) {
    let rdp = edges::rcu_rdp(cpu);
    // Exactly once per cpu: rcu_spawn_gp_kthread() enrolls the cpus that
    // are online when the kthread is created, and a secondary that comes
    // up later enrolls itself on its way out of the boot-complete park.
    if rdp.beenonline.swap(true, Ordering::AcqRel) {
        return;
    }
    let mask = rdp.grpmask.load(Ordering::Relaxed);
    let rnp = rnp();
    let guard = NodeLock::lock_irqsave();
    rnp.qsmaskinit.fetch_or(mask, Ordering::SeqCst);
    rdp.gp_seq.store(rnp.gp_seq.load(Ordering::Relaxed), Ordering::Relaxed);
    rcu_report_qs_rnp(mask, rnp, rnp.gp_seq.load(Ordering::Relaxed), guard);
}

/// static int __init rcu_spawn_gp_kthread(void): every cpu that is online
/// at this point joins the node, then the kthread is created.
pub fn rcu_spawn_gp_kthread() -> bool {
    for cpu in 0..MAX_CPUS {
        if crate::sched::sched::cpu_online(cpu) {
            rcu_cpu_starting(cpu);
        }
    }
    // kthread_create(), publish, then wake_up_process(): a kthread that
    // could run before rcu_state.gp_kthread is published would miss the
    // first rcu_gp_kthread_wake() (it sees a null kthread and returns).
    match crate::process::kthread::kernel_thread_create(rcu_gp_kthread, core::ptr::null_mut(), "rcu_sched") {
        Some(t) => {
            let task = t as *mut Task;
            rs().gp_kthread.store(task, Ordering::Release);
            crate::process::kthread::kthread_enqueue(t).is_some()
        }
        None => false,
    }
}

// ============================================================================
// The pre-port call sites (fs/fdreap, sched/reapdrain, the exit paths)
// still use these names. Each is now the reference primitive it always
// meant: a full grace period, waited for or polled. The bounded forms have
// no counterpart in the reference — a grace period ends when every cpu has
// passed a quiescent state, and a lagging cpu is a stall to report, not a
// timeout to shrug off.
// ============================================================================

/// Wait for a full grace period (was: a bounded wait).
pub fn synchronize_rcu_bounded(_max_ms: u64, _site: &'static str) {
    synchronize_rcu();
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_bounded_checked(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_bounded_sleepy(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_bounded_pollfirst(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_forced(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_forced_sleepy(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// Wait for a full grace period; true once it has elapsed.
pub fn synchronize_rcu_forced_polled(_max_ms: u64, _site: &'static str) -> bool {
    synchronize_rcu();
    true
}

/// start_poll_synchronize_rcu(): the grace period a polled batch waits for.
pub fn shared_grace_target_pub() -> u64 {
    start_poll_synchronize_rcu()
}

/// Nothing left to release: a polled grace period completes by itself.
pub fn shared_grace_done_pub() {}

/// The kthread does not need a waiter count to keep reporting quiescent
/// states.
pub fn grace_waiter_hold() {}

/// See grace_waiter_hold().
pub fn grace_waiter_release() {}

/// poll_state_synchronize_rcu(): has the polled grace period completed?
pub fn all_online_cpus_reported_pub(target: u64) -> bool {
    poll_state_synchronize_rcu(target)
}

/// No cpus to nudge. The old reap drainer poked the cpus whose report was
/// behind its target with a reschedule IPI; under the reference's
/// protocol a cpu that owes a quiescent state is the grace-period
/// kthread's business (rcu_implicit_dynticks_qs() sets rcu_urgent_qs and
/// calls resched_cpu() on its own schedule), and every cpu is in
/// rcu_node::qsmask for the first ticks of every grace period — a list
/// of them is not a list of stragglers.
pub fn grace_lagging_cpus(_target: u64) -> alloc::vec::Vec<usize> {
    alloc::vec::Vec::new()
}

/// rcu_qs(): the caller (the reap drainer's tick context) is a quiescent
/// point of this cpu.
pub fn report_self_quiescent() {
    rcu_qs();
}

