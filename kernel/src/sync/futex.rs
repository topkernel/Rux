//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Futex Implementation - Fast Userspace Mutex
//!
//! # Design
//! - Static waiter pool (spinlock-protected slots) for zero-allocation futex
//! - Static hash table mapping FutexKey → waiter chain (singly-linked list)
//! - All locks use `lock_irqsave()` for interrupt safety
//! - Wake uses `Task::wake_up()` (enqueue + resched) for correct scheduling
//! - Wait inserts into chain then sets INTERRUPTIBLE under lock to prevent lost wakeup
//!
//! # Futex key semantics (Linux parity — get_futex_key, FWK round)
//! - PRIVATE futexes key on (mm identity, uaddr): the second key component is
//!   the address of the task's `AddressSpace` Arc allocation. All CLONE_VM
//!   threads share one Arc → one key; a forked child COWs a NEW AddressSpace
//!   → different key (exactly Linux's `&mm->mm` key). Kernel threads (no mm)
//!   key on 0.
//! - SHARED-SEMANTIC ops on an ANON word (a PRIVATE VMA — .data, heap,
//!   thread stacks) key on (mm identity, uaddr) as well: reference
//!   `get_futex_key` keys PageAnon words on (current->mm, address)
//!   (FUT_OFF_MMSHARED), never on the physical frame. A frame-keyed anon
//!   word LOSES wakes to fork-COW: fork marks the parent PTE RO+COW, the
//!   next store COW-breaks the page to a fresh frame, and a waiter parked
//!   keyed on the old frame sits in a bucket the waker (resolving the new
//!   frame) never scans — the lostwake.c group-strand (FWK: same-mm
//!   wake-miss, waiter phys 0x7ffc7xxx vs waker phys changing every kill
//!   cycle, 8/8 parkers stuck with a live re-waking waker and zero
//!   scheduler diagnostics).
//! - SHARED-SEMANTIC ops on a SHARED VMA word (MAP_SHARED — the genuine
//!   cross-process case) key on the PHYSICAL word identity
//!   (frame << 12 | offset). Those frames are stable: fork's COW walk
//!   exempts SHARED VMAs (mm_ops.rs cow_exempt), so the frame IS the
//!   shared object (reference: inode/page-index key; Rux's MAP_SHARED
//!   pages are single cache frames aliased in every mapper).
#![forbid(unsafe_code)]

use crate::sync::edges::read_bytes_via_task;
use crate::sync::spinlock::Spinlock;
use core::sync::atomic::AtomicU32;
use crate::process::Task;
use crate::process::task::TaskState;
use crate::errno::constants::{EINVAL, EFAULT, EAGAIN, ENOSYS, ETIMEDOUT};

/// FUTEX opcodes
pub const FUTEX_WAIT: i32 = 0;
pub const FUTEX_WAKE: i32 = 1;
pub const FUTEX_FD: i32 = 2;
pub const FUTEX_REQUEUE: i32 = 3;
pub const FUTEX_CMP_REQUEUE: i32 = 4;
pub const FUTEX_WAKE_OP: i32 = 5;
pub const FUTEX_LOCK_PI: i32 = 6;
pub const FUTEX_UNLOCK_PI: i32 = 7;
pub const FUTEX_TRYLOCK_PI: i32 = 8;
pub const FUTEX_WAIT_BITSET: i32 = 9;
pub const FUTEX_WAKE_BITSET: i32 = 10;
pub const FUTEX_WAIT_REQUEUE_PI: i32 = 11;
pub const FUTEX_CMP_REQUEUE_PI: i32 = 12;
pub const FUTEX_LOCK_PI2: i32 = 13;

pub const FUTEX_PRIVATE_FLAG: i32 = 128;
pub const FUTEX_CLOCK_REALTIME: i32 = 256;
pub const FUTEX_CMD_MASK: i32 = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);

// sc184 (session R, screen gate): devmgr frozen-rwlock birth tracer state
// (see the FXDV block in do_futex). Latched from the binder SAREG tracer
// when hdf_devmgr's AddSystemAbility(SA 5100) is seen.
pub static FXDV_PID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static FXDV_N: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
const FXDV_RINGSZ: usize = 24;
static FXDV_ADDR: [core::sync::atomic::AtomicUsize; FXDV_RINGSZ] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; FXDV_RINGSZ];
static FXDV_CNT: [core::sync::atomic::AtomicUsize; FXDV_RINGSZ] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; FXDV_RINGSZ];

/// Latch the hdf_devmgr pid for the FXDV tracer (idempotent; first caller
/// wins — binder.rs calls this when the SA 5100 registration is seen).
pub fn fxdv_latch_devmgr(pid: u32) {
    let prev = FXDV_PID.swap(pid, core::sync::atomic::Ordering::Relaxed);
    if prev != pid {
        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
        crate::pr_warn!("FXDV latch devmgr pid={}", pid);
    }
}

// sc209 (leg 14): render_service futex lifecycle tracer. sc208 closed the
// SA-10 question to the publisher side: render_service main runs through
// composer/HGM init, logs "HgmTaskHandleThread init" (hgm_context.cpp:60),
// then parks in a futex forever — the very next source statement is
// InitHgmTaskHandleThread's PostSyncTask (an FFRT queue->wait(handle)),
// and AddSystemAbility(10) never runs (no "insert SA:10" all boot). The
// census sleepsnap shows its FFRT workers (OS_FFRT_5_0/_1) alive but
// asleep. This tracer latches the render_service tgid at exec and prints
// EVERY futex WAIT/WAKE/REQUEUE from that process (entry + return): a
// WAKE issued to the parked main's uaddr that it never consumes = kernel
// wake loss; silence = the FFRT worker never ran the task (userspace
// chain — the next hop is the worker's own wait lines).
static FXRS_TGID: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static FXRS_N: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
/// 51st session: census-fed word watch list. When the FUX census prints a
/// stuck group, its uaddr lands here and the FXRS tracer follows every
/// futex op on that word from ANY process — the WAIT/WAKE lifecycle of
/// the frozen lock decides "holder never releases" (no WAKE ever) from
/// "kernel lost the wake" (WAKEs seen, waiter still parked).
pub static FXRS_WORDS: [core::sync::atomic::AtomicUsize; 16] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; 16];

pub fn fxrs_word_add(uaddr: usize) {
    if uaddr == 0 {
        return;
    }
    for w in FXRS_WORDS.iter() {
        let cur = w.load(core::sync::atomic::Ordering::Relaxed);
        if cur == uaddr {
            return;
        }
        if cur == 0
            && w.compare_exchange(
                0,
                uaddr,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return;
        }
    }
}

#[inline]
pub fn fxrs_word_watched(uaddr: usize) -> bool {
    for w in FXRS_WORDS.iter() {
        if w.load(core::sync::atomic::Ordering::Relaxed) == uaddr {
            return true;
        }
    }
    false
}

// sc58 (58th session): the wake-side verdict ring. Every wedge census so
// far shows the same shape on the stuck words — anywoken=0 and (FXRS)
// total futex-syscall silence AFTER the word went stuck — but FXRS only
// arms once the census prints a word (park age >= 3 s), so the decisive
// moment, the park's BIRTH, is unobserved: the wake that was lost (or
// never sent) happened in that gap. This ring records every WAKE-class
// futex syscall (WAKE / WAKE_BITSET / WAKE_OP / CMP_REQUEUE) system-wide
// from t=0 with its return value; the stuck census then dumps the window
// around the OLDEST stuck parks' birth (park_j-2s .. park_j+5s):
//   - a WAKE on the word with ret>=1 while the waiter never returned
//     names a kernel wake drop (delivery bug);
//   - a WAKE with ret==0 while the waiter WAS linked at that jiffy
//     names a wake-scan miss;
//   - no WAKE near the birth at all names the never-sent branch
//     (userspace ordering — reference-diff territory).
// rux:fuxstuck (retired dfx=fuxstuck)-gated push (one lock+copy per wake op); zero cost off.
#[derive(Clone, Copy)]
pub struct FuxWakeOp {
    pub j: u64,
    pub tid: u32,
    pub tgid: u32,
    pub uaddr: u64,
    pub op: u8, // raw FUTEX cmd byte (FUTEX_WAKE=1 etc.)
    pub ret: i32,
}
const FUXW_RING_SZ: usize = 16384; // per CPU: ~6 s of coverage at the OH boot's ~10k wake syscalls/s
const FUXW_NRINGS: usize = 4; // cpu_id % 4 — collision-free on <= 4-CPU boots
const FUXW_ZERO: FuxWakeOp = FuxWakeOp {
    j: 0,
    tid: 0,
    tgid: 0,
    uaddr: 0,
    op: 0,
    ret: 0,
};
pub static FUXW_RINGS: [Spinlock<(usize, [FuxWakeOp; FUXW_RING_SZ])>; FUXW_NRINGS] = [
    Spinlock::new((0, [FUXW_ZERO; FUXW_RING_SZ])),
    Spinlock::new((0, [FUXW_ZERO; FUXW_RING_SZ])),
    Spinlock::new((0, [FUXW_ZERO; FUXW_RING_SZ])),
    Spinlock::new((0, [FUXW_ZERO; FUXW_RING_SZ])),
];

/// Record one completed WAKE-class futex syscall (sc58). Called from
/// do_futex after the op returned. Per-CPU ring: the push must not
/// serialize wake syscalls across CPUs — the wedge it measures is
/// timing-sensitive, and a global lock here changed the boot's shape
/// (ohc74 booted past appfwk.ready with it, the only such boot in the
/// campaign).
// sc58: waiter-pool occupancy maintained at alloc/free (the census reads
// it O(1) — a census-time sweep of 8192 irqsave locks ran in the timer
// tick and was its own timing pollution); jiffies of the last pool
// exhaustion (alloc_waiter None).
pub static FUX_POOL_USED: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);
pub static FUX_POOL_FULL_J: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
// sc209 postmortem: 600 ops died inside RS's own init (EGL/composer
// setup is hundreds of condvar broadcasts), two dozen ops short of the
// HGM window. 4000 ops (~8000 short lines, ~1 min of UART across a
// 45 min boot) covers init + the PostSyncTask park window + any later
// render-loop ops of interest.
const FXRS_BUDGET: usize = 4000;

/// Latch the render_service tgid for the FXRS tracer (idempotent; called
/// from the exec path when /system/bin/render_service loads).
pub fn fxrs_latch(tgid: u32) {
    let prev = FXRS_TGID.swap(tgid, core::sync::atomic::Ordering::Relaxed);
    if prev != tgid {
        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
        crate::pr_warn!("FXRS latch render_service tgid={}", tgid);
    }
}

/// rwlock-livelock: tgid whose THREAD EXITS are traced (the exit-path
/// forensics in do_exit read this). Latched at the FIRST plain-mutex
/// contention WAIT (expected val 1/2) from a process whose TGID LEADER
/// comm starts with "udisksd" — early enough to cover exits that happen
/// BEFORE the freeze census adopts the frozen word (the wedge's holder
/// must have died or stalled before the waiter parked).

/// The exit-path forensics tgid (0 = off).

// FXDV2: param-arena futex tracer budget (see the FXDV2 block in
// do_futex — traces every futex op on the fixed-address /dev/__parameters__
// window from any process).
static FXDV2_N: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);


pub const FUTEX_BITSET_MATCH_ANY: u32 = 0xffffffff;

// Internal flags
pub const FLAGS_SHARED: u32 = 0x0010;
pub const FLAGS_CLOCKRT: u32 = 0x0020;

/// FUTEX_WAKE_OP encoding (Linux include/uapi/linux/futex.h)
pub const FUTEX_OP_SET: u32 = 0;
pub const FUTEX_OP_ADD: u32 = 1;
pub const FUTEX_OP_OR: u32 = 2;
pub const FUTEX_OP_ANDN: u32 = 3;
pub const FUTEX_OP_XOR: u32 = 4;
pub const FUTEX_OP_CMP_EQ: u32 = 0;
pub const FUTEX_OP_CMP_NE: u32 = 1;
pub const FUTEX_OP_CMP_LT: u32 = 2;
pub const FUTEX_OP_CMP_LE: u32 = 3;
pub const FUTEX_OP_CMP_GT: u32 = 4;
pub const FUTEX_OP_CMP_GE: u32 = 5;

/// Futex key - uniquely identifies a futex
#[derive(Clone, Copy, Debug)]
pub struct FutexKey {
    /// Userspace address
    pub uaddr: usize,
    /// Address-space identity for private futexes (Linux: mm pointer).
    ///
    /// This is the Arc allocation address of the task's AddressSpace —
    /// shared by all CLONE_VM threads of one process, distinct across
    /// processes and across fork(). 0 for kernel threads / mm-less tasks.
    pub mm: usize,
    /// Flags
    pub flags: u32,
    /// PHYSICAL word identity — (page frame << 12) | byte offset —
    /// resolved from the caller's page tables at key construction.
    /// 0 when unresolved (kernel threads, torn-down exit paths, unit
    /// tests). Shared-futex equality is physical, not virtual: the
    /// reference kernel keys shared futexes on (inode, page, offset),
    /// so a wake from ANY mapping of the same word — including a fresh
    /// mmap at a DIFFERENT virtual address after fork+exec (LTP's
    /// tst_checkpoint protocol: parent waits on the MAP_SHARED results
    /// page, the exec'd child re-opens + re-mmaps and wakes) — reaches
    /// the waiter. Rux's MAP_SHARED file pages are single cache frames
    /// aliased in every mapper, so the frame number IS the identity.
    pub phys: usize,
    /// Object identity (FWK, reference FUT_OFF_MMSHARED parity): true
    /// only for SHARED-VMA words with a resolved phys — those key (and
    /// bucket) on `phys`, the stable shared object. Every anon word
    /// (PRIVATE VMA, any op flags) carries object=false and keys on
    /// (mm, uaddr): the word's frame is a COW transient (fork re-marks
    /// the PTE RO; the next store swaps the frame), so the frame can
    /// never be the identity of an anon futex.
    pub object: bool,
}

/// Resolve the physical word identity of `uaddr` in the CURRENT task's
/// page tables: (frame << 12) | (uaddr & 0xfff). Returns 0 when the walk
/// finds no present user leaf AND a read fault cannot materialize one
/// (callers fall back to uaddr keying — the pre-fix behavior, never
/// worse).
///
/// Fault-in parity with the reference get_futex_key: its
/// get_user_pages_fast FAULTS THE PAGE IN when the PTE is absent. That
/// matters on the WAKE side: FUTEX_WAKE never touches the word in
/// userspace, so a lazy mapping (e.g. the exec'd tst_reinit child that
/// only WAKEs — LTP setpgid03) has NO PTE at syscall entry. Without the
/// fault-in the waker resolves phys=0, hashes the uaddr bucket, and
/// never sees the phys-bucketed waiter (FXK hunt r23: parent
/// phys=0x7ffaa01c vs child phys=0, 10s of 1ms retry wakes, all lost).
fn resolve_futex_phys(uaddr: usize) -> usize {
    let Some(task) = crate::sched::current() else {
        return 0;
    };

    let walk = |u: usize| -> usize {
        // SAFETY: read-only AddressSpace accessor on the current task.
        let root = match crate::sched::edges::task_shared(task).address_space() {
            Some(mm) => mm.root_ppn(),
            None => return 0,
        };
        // SAFETY: read-only page-table walk of the current address space.
        match crate::sync::edges::pt_walk(root, u as u64) {
            Some((ppn, bits)) => {
                // Present + user leaf only (device-window leaves and kernel
                // mappings are not futex words).
                if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 {
                    ((ppn as usize) << 12) | (u & 0xfff)
                } else {
                    0
                }
            }
            None => 0,
        }
    };

    let phys = walk(uaddr);
    if phys != 0 {
        return phys;
    }

    // No present user leaf: fault the page in (read access) like the
    // reference's get_user_pages_fast, then re-walk. resolve_futex_phys
    // runs at do_futex entry — BEFORE any futex bucket lock is held and
    // in the caller's own syscall context, so a sleeping fault (file I/O)
    // is legal here. Any fault outcome is fine: the re-walk decides
    // (a still-absent leaf just falls back to uaddr keying).
    // AddressSpace accessor; handle_mm_fault operates on the current
    // task's address space, same as the trap path (INV-SCE-2).
    {
        if let Some(mm) = crate::sched::edges::task_shared(task).address_space() {
            let page = uaddr & !0xfff;
            let _ = crate::arch::mm::handle_mm_fault(
                &mm,
                crate::arch::mm::VirtAddr::new(page as u64),
                crate::arch::mm::FaultFlags::READ,
            );
        }
    }
    walk(uaddr)
}

impl FutexKey {
    pub fn new(uaddr: usize, mm: usize, flags: u32) -> Self {
        Self { uaddr, mm, flags, phys: 0, object: false }
    }

    /// Does the VMA covering `uaddr` in the CURRENT task's address space
    /// carry MAP_SHARED? FWK: only SHARED-VMA words may key on the
    /// physical frame — their frames are exempt from fork's COW marking
    /// and are therefore a stable object identity. Anon words (PRIVATE
    /// VMA) key on (mm, uaddr) whatever their frame currently is (the
    /// reference's PageAnon → FUT_OFF_MMSHARED rule). false on any
    /// lookup failure — the fallback keys (mm, uaddr), which is
    /// self-consistent on both sides of a wake.
    fn vma_is_shared(uaddr: usize) -> bool {
        let task = match crate::sched::current() {
            Some(t) => t,
            None => return false,
        };
        // SAFETY: read-only AddressSpace accessor on the current task.
        let mm = match crate::sched::edges::task_shared(task).address_space() {
            Some(m) => m,
            None => return false,
        };
        let vma = match mm.find_vma(crate::mm::page::VirtAddr::new(uaddr)) {
            Some(v) => v,
            None => return false,
        };
        vma.flags().is_shared()
    }

    /// Production constructor (FWK keying, reference get_futex_key parity):
    /// - PRIVATE op: (mm, uaddr), no page walk, no VMA lookup (the
    ///   reference returns before any GUP) — the hot path gets cheaper.
    /// - SHARED-semantic op: object identity only when the word's VMA is
    ///   MAP_SHARED and the physical word resolved (frame-stable words);
    ///   every anon word keys (mm, uaddr), immune to COW frame swaps.
    pub fn new_user(uaddr: usize, mm: usize, flags: u32) -> Self {
        let k = if flags & FLAGS_SHARED == 0 {
            Self { uaddr, mm, flags, phys: 0, object: false }
        } else {
            let shared_vma = Self::vma_is_shared(uaddr);
            let phys = if shared_vma { resolve_futex_phys(uaddr) } else { 0 };
            Self { uaddr, mm, flags, phys, object: shared_vma && phys != 0 }
        };
        k
    }

    /// Check if two keys match
    pub fn matches(&self, other: &FutexKey) -> bool {
        if self.object && other.object {
            // Two object-keyed (SHARED-VMA) keys: physical-word identity
            // (any mapping of the same word matches — cross-address after
            // exec/fresh mmap, the tst_checkpoint protocol).
            self.phys == other.phys
        } else if !self.object && !other.object {
            // Anon/private identity: (mm, uaddr). Covers the musl
            // cleartid interop (shared-semantics waiter vs private
            // waker on the same word of one process) by construction —
            // both key (mm, uaddr) — and is immune to COW frame swaps.
            self.uaddr == other.uaddr && self.mm == other.mm
        } else {
            // Object identity vs (mm, uaddr) identity: different words
            // (reference: inode key never matches a private key).
            false
        }
    }
}

/// Derive the private-futex key identity for a task: the Arc allocation
/// address of its AddressSpace (CLONE_VM threads share it; fork does not).
/// Kernel threads without an mm key on 0.
pub fn task_futex_mm_id(task: *const Task) -> usize {
    if task.is_null() {
        return 0;
    }
    // Caller guarantees a valid Task (INV-SCE-2); address_space_arc()
    // clones the Arc (bumping the refcount) and we drop it after taking
    // the pointer.
    {
        match crate::sched::edges::task_shared(task).address_space_arc() {
            Some(arc) => {
                let id = alloc::sync::Arc::as_ptr(&arc) as usize;
                drop(arc);
                id
            }
            None => 0,
        }
    }
}

fn current_futex_mm_id() -> usize {
    match crate::sched::current() {
        // SAFETY: sched::current() returns the current task's raw pointer,
        // valid for the duration of this syscall.
        Some(t) => task_futex_mm_id(t),
        None => 0,
    }
}

/// DFX futex protocol tracer (feature `dfx-futex-trace`).
#[cfg(feature = "dfx-futex-trace")]
fn ftx_trace(tag: &[u8], uaddr: usize, a: u64, b: u64) {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
    let pid = crate::sched::current().map(|t| crate::sched::edges::task_shared(t).pid() as u64).unwrap_or(0);
    taskdump_raw_line(b"FTX ");
    taskdump_raw_line(tag);
    taskdump_raw_line(b" pid=");
    taskdump_dec(pid);
    taskdump_raw_line(b" u=");
    taskdump_dec(uaddr as u64);
    taskdump_raw_line(b" a=");
    taskdump_dec(a);
    taskdump_raw_line(b" b=");
    taskdump_dec(b);
    taskdump_raw_line(b"\n");
}

#[cfg(feature = "dfx-futex-trace")]
fn ftx_opname(op: i32) -> &'static [u8] {
    match op & FUTEX_CMD_MASK {
        FUTEX_WAIT => b"WAIT",
        FUTEX_WAKE => b"WAKE",
        FUTEX_WAIT_BITSET => b"WAITBS",
        FUTEX_WAKE_BITSET => b"WAKEBS",
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => b"REQUEUE",
        FUTEX_WAKE_OP => b"WAKEOP",
        _ => b"OTHER",
    }
}

/// Waiter information
pub(crate) struct Waiter {
    /// Futex key
    key: FutexKey,
    /// Waiting task
    task: *mut Task,
    /// bitset
    bitset: u32,
    /// Whether already woken
    woken: bool,
    /// Jiffies when this waiter was linked into its bucket chain (the
    /// park stamp for the rux:fuxstuck (retired dfx=fuxstuck) census; 0 on the alloc_waiter
    /// placeholder, overwritten at real insertion). NOT reset on requeue —
    /// the park episode continues, so the original stamp stays truthful.
    park_j: u64,
    /// Hash bucket this waiter is currently linked in. Tracked per-waiter
    /// because FUTEX_REQUEUE can move it to uaddr2's bucket while it sleeps;
    /// a stale bucket at removal time silently leaked the slot (review 6.1).
    bucket: usize,
    /// Next waiter in hash chain
    next: Option<usize>,
}


/// Waiter pool size - from config
const WAITER_POOL_SIZE: usize = crate::config::FUTEX_WAITER_POOL_SIZE;

/// Waiter pool. D-11 keyed (WaiterSlotKey, slice 3): slot locks taken
/// under a bucket guard go through `lock_nested(&bucket.proof())` (the
/// wake chain walk and the diagnostic scan do); the top-level
/// allocator and free paths stay plain. The requeue relink window's
/// same-class double-slot holds stay plain by design.
static WAITER_POOL: [crate::sync::lockkey::KeyedSpinlock<
    crate::sync::lockkey::WaiterSlotKey,
    Option<Waiter>,
>; WAITER_POOL_SIZE] = {
    const INIT: crate::sync::lockkey::KeyedSpinlock<
        crate::sync::lockkey::WaiterSlotKey,
        Option<Waiter>,
    > = crate::sync::lockkey::KeyedSpinlock::new(None);
    [INIT; WAITER_POOL_SIZE]
};

/// Hash bucket count - from config
const HASH_SIZE: usize = crate::config::FUTEX_HASH_SIZE;

/// Waiter list head for each bucket. D-11 keyed (FutexBucketKey): the
/// guard's `proof()` is what the nested GRQ acquire in the wake path
/// requires — the bucket->GRQ nesting of INV-LOCK-5 (R12-2) is a
/// compile fact. NOTE: FUTEX_REQUEUE holds TWO buckets (lo/hi, index
/// ordered) via plain lock_irqsave — a same-class ordered double
/// acquire, deliberately outside the keyed-nesting API (which exists
/// to fence ACROSS classes).
///
/// 62nd (ohw27/ohw28): the chain is FIFO (tail append) — reference
/// plist parity. Linux's futex queues equal-priority waiters FIFO
/// (lib/plist.c plist_add walks FORWARD past equal priorities and
/// list_add_tails before the first higher-prio node), so the OLDEST
/// waiter receives the first wake of every burst. Our head-insert made
/// the chain LIFO: on a word with constant transient re-parkers (the
/// samgr FFRT worker family's contended inner mutex), every FUTEX_WAKE
/// served the newest transient and the one long-parked waiter — the
/// thread holding samgr's listenerMapLock_ inside its IPC handler —
/// starved for the whole contention window (ohw27: 33 ret=1 wakes by
/// four other threads, the parked owner's record woken=false to the
/// end). The map lock never released, the M2 waiter pandemic followed,
/// and the boot wedged at the appfwk gate 20+ boots in a row. With
/// FIFO, the parked holder gets the first wake and the wedge cannot
/// form. The tail pointer keeps append O(1) (no hot-path regression;
/// the requeue splice below becomes O(1) too).
#[derive(Clone, Copy)]
pub struct FutexChain {
    pub head: Option<usize>,
    pub tail: Option<usize>,
}

static HASH_HEADS: [crate::sync::lockkey::KeyedSpinlock<
    crate::sync::lockkey::FutexBucketKey,
    FutexChain,
>; HASH_SIZE] = {
    const INIT: crate::sync::lockkey::KeyedSpinlock<
        crate::sync::lockkey::FutexBucketKey,
        FutexChain,
    > = crate::sync::lockkey::KeyedSpinlock::new(FutexChain {
        head: None,
        tail: None,
    });
    [INIT; HASH_SIZE]
};

/// Diagnostic (b133/b134 stall hunt): find the live futex-waiter entry of
/// `task`, if any. Returns (uaddr, key.mm, woken). The binder stall report
/// calls this for txn-holder threads parked in futex_wait: a `woken=true`
/// waiter that never resumed indicts the wake→run path, while `woken=false`
/// after minutes indicts the key match (compare key.mm with the task's own
/// current identity) or the userspace releaser.
pub fn waiter_of(task: *mut Task) -> Option<(usize, usize, bool)> {
    for b in HASH_HEADS.iter() {
        let h = b.lock_irqsave();
        let mut idx = h.head;
        while let Some(i) = idx {
            // SAFETY: slot indices come from chain links under the bucket
            // lock; slots are freed only under both locks, so the entry we
            // copy out stays live for the duration of the read.
            let (entry, next) = {
                let slot = WAITER_POOL[i].lock_nested(&h.proof());
                match *slot {
                    Some(ref w) => (
                        Some((w.key.uaddr, w.key.mm, w.woken, core::ptr::eq(w.task, task))),
                        w.next,
                    ),
                    None => (None, None),
                }
            };
            match entry {
                Some((uaddr, mm, woken, true)) => {
                    drop(h);
                    return Some((uaddr, mm, woken));
                }
                Some(_) => {
                    idx = next;
                }
                None => break,
            }
        }
        drop(h);
    }
    None
}

/// Diagnostic (sc75 launcher IPC death loop): every live futex waiter that
/// belongs to `tgid` — the intra-process contention graph. Returns
/// (task_pid, uaddr, woken) triples; the binder stall dump prints them so a
/// handler blocked on a per-call condvar/mutex names the whole wait set and
/// each one's woken state. Entries whose task is no longer in the pid hash
/// are skipped (exit-race guard for the raw task deref).
pub fn waiters_of_tgid(tgid: u32) -> alloc::vec::Vec<(u32, usize, bool)> {
    let mut out = alloc::vec::Vec::new();
    for b in HASH_HEADS.iter() {
        let h = b.lock_irqsave();
        let mut idx = h.head;
        while let Some(i) = idx {
            // SAFETY: slot indices come from chain links under the bucket
            // lock; the tuple is copied out under the slot lock.
            let (entry, next) = {
                let slot = WAITER_POOL[i].lock_irqsave();
                match *slot {
                    Some(ref w) if !w.task.is_null() => {
                        // SAFETY: liveness verified via the pid hash before
                        // the tgid read; the derefs touch only pid fields.
                        let t = crate::sched::edges::task_shared(w.task).pid();
                        let live = core::ptr::eq(
                            // SAFETY: diagnostic pid-hash lookup.
                            crate::sched::find_task_by_pid(t),
                            w.task,
                        );
                        let hit = live && (crate::sched::edges::task_shared(w.task).tgid() as u32 == tgid);
                        (Some((hit, t, w.key.uaddr, w.woken)), w.next)
                    }
                    Some(ref w2) => (None, w2.next),
                    None => (None, None),
                }
            };
            match entry {
                Some((true, pid, uaddr, woken)) => out.push((pid, uaddr, woken)),
                Some((false, ..)) => {}
                None => break,
            }
            idx = next;
        }
        drop(h);
    }
    out
}

/// sc57 (57th session): FFRT waiter-chain walk for an arbitrary parked
/// task — the export the binder TXN-HANG-BWR report calls (the futex
/// census has its own inline copy; the waiter-pool census cannot see
/// waiters parked after the pool filled). Layout rationale in the
/// census (d) block comment: scan the parked task's entry-sp window
/// for heap-class pointers, test each as a WaitUntilEntry.cv /
/// wn.wl spill with node offsets {0x60,0x70,0x88,0x98}, verify the
/// intrusive LinkedList ring by back-links, walk it to the head (a
/// member of the contested mutexPrivate / SharedMutexPrivate), and
/// window the head. Returns a printable summary, or None when the
/// park does not decode. dfx-gated by the caller; walker-only reads
/// of the pinned waiter's frozen mm.
pub fn ffrt_chain_walk(
    task: *mut crate::process::Task,
    uaddr: usize,
) -> Option<(alloc::string::String, Option<u64>)> {
    use core::fmt::Write as _;
    if task.is_null() {
        return None;
    }
    // SAFETY: diagnostic reads of the parked task under the
    // for_each/try contract; the task is pinned by the caller's pid
    // lookup and parked in the futex this walk decodes.
    let tk = crate::sched::edges::task_shared(task);
    let top = tk.kernel_stack_top_checked()?;
    #[cfg(feature = "x86_64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).rsp as u64;
    #[cfg(feature = "riscv64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
    #[cfg(feature = "aarch64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
    if usp == 0 {
        return None;
    }
    let aspace = tk.address_space_arc()?;
    let root = aspace.root_ppn();
    let mgr = aspace.vma_try_read()?;
    let rd = |va: u64| -> Option<u64> {
        // SAFETY: read-only page-table walk of the parked task's mm.
        match crate::sync::edges::pt_walk(root, va) {
            Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                let kv = crate::arch::mm::memory_layout::phys_to_virt(
                    crate::arch::mm::memory_layout::PhysAddr::new((ppn << 12) | (va & 0xfff)),
                );
                // SAFETY: linear-mapped RAM word.
                Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
            }
            _ => None,
        }
    };
    let heapish = |va: u64| -> bool {
        if va <= 0x10000 || (va >> 47) != 0 {
            return false;
        }
        match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
            Some(vma) => {
                !vma.flags().is_executable()
                    && !vma.flags().contains(crate::mm::vma::VmaFlags::GROWSDOWN)
            }
            None => false,
        }
    };
    let _ = uaddr; // the park word itself is a stack word (musl node);
                   // the scan starts from the frame spills instead
    for wi in 0..96u64 {
        let Some(w) = rd(usp + 8 * wi) else {
            continue;
        };
        if !heapish(w) {
            continue;
        }
        for &xoff in &[0x60u64, 0x70, 0x88, 0x98] {
            let node = w.wrapping_sub(xoff);
            if !heapish(node) {
                continue;
            }
            let (Some(prev), Some(next)) = (rd(node), rd(node + 8)) else {
                continue;
            };
            if prev == 0
                || next == 0
                || prev == node
                || next == node
                || !heapish(next)
                || !heapish(prev)
            {
                continue;
            }
            let ok_next = rd(next) == Some(node);
            let ok_prev = rd(prev + 8) == Some(node);
            if !ok_next && !ok_prev {
                continue;
            }
            let mut out = alloc::string::String::new();
            let _ = write!(out, "node={:#x} nwin:", node);
            for hw in 0..6u64 {
                if let Some(x) = rd(node.wrapping_sub(0x18) + 8 * hw) {
                    let _ = write!(out, " {:#x}", x);
                }
            }
            // mutex-shape test: the ring member that IS the lock's
            // list head has (head-0x8) low32 == 2 (sync_detail::WAIT)
            // and (head-0x10) a file-backed non-exec pointer (the
            // mutexPrivate vtable in some .so's data).
            let filebacked = |va: u64| -> bool {
                match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
                    Some(vma) => {
                        !vma.flags().is_executable()
                            && matches!(
                                vma.vma_type(),
                                crate::mm::vma::VmaType::FileBacked
                            )
                    }
                    None => false,
                }
            };
            // 61st (LOCKHEAD vtable-vs-data disambiguation): a REAL C++
            // object's +0 slot points at a VTABLE whose first slot is a
            // FUNCTION pointer into an exec mapping; a VersionCtx-class
            // false positive (+0 = a file-backed DATA pointer) fails the
            // deref test. ohw8/9's auto-arm fired on the data-pointer
            // class and the walk then "decoded" version-chain churn as
            // mutex traffic; require the deref hit here.
            let exec_ptr = |va: u64| -> bool {
                match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
                    Some(vma) => vma.flags().is_executable(),
                    None => false,
                }
            };
            let vtable_like = |v: u64| -> bool {
                filebacked(v) && rd(v).map_or(false, exec_ptr)
            };
            let lock_shape = |hop: u64| -> bool {
                match (rd(hop.wrapping_sub(0x10)), rd(hop.wrapping_sub(0x8))) {
                    (Some(v), Some(l)) => {
                        // l low32: 1 = LOCK (held, no waiters flagged yet),
                        // 2 = WAIT (held with waiters); 0 = free.
                        vtable_like(v)
                            && ((l & 0xffff_ffff) == 1 || (l & 0xffff_ffff) == 2)
                    }
                    _ => false,
                }
            };
            let _ = write!(out, " hops:");
            let mut cur = node;
            for h in 0..16 {
                let Some(nxt) = rd(cur + 8) else { break };
                if nxt == node {
                    break;
                }
                if nxt == 0 || (nxt >> 47) != 0 || !heapish(nxt) {
                    break;
                }
                let _ = write!(out, " {:#x}{}", nxt, if rd(nxt) == Some(cur) { "*" } else { "?" });
                let is_lock = lock_shape(nxt);
                // window every hop (8 words at hop-0x28)
                if rd(nxt.wrapping_sub(0x28))
                    .map_or(false, |x| x == 0 || (x >> 47) == 0)
                {
                    let mut win = alloc::string::String::new();
                    let mut nz = 0;
                    for hw in 0..8u64 {
                        if let Some(x) = rd(nxt.wrapping_sub(0x28) + 8 * hw) {
                            if x != 0 {
                                nz += 1;
                            }
                            let _ = write!(win, " {:#x}", x);
                        }
                    }
                    if nz > 0 {
                        let _ = write!(out, " w[{}:{}]", nxt, win);
                    }
                }
                if is_lock {
                    // sc57b: auto-arm a watch on the DETECTED lock's `l`
                    return Some((out, Some(nxt)));
                }
                cur = nxt;
            }
            // no closure within budget: report the hops anyway plus
            // the prev direction
            let _ = write!(out, " prev:");
            let mut cur = node;
            for _ in 0..3 {
                let Some(prv) = rd(cur) else { break };
                if prv == 0 || prv == node || (prv >> 47) != 0 || !heapish(prv) {
                    break;
                }
                let _ = write!(out, " {:#x}", prv);
                cur = prv;
            }
            return Some((out, None));
        }
    }
    None
}

/// 61st (ohw12): OWNER-directed mutex scan — the ffrt_chain_walk starts
/// from a WAITER's ring and finds the contested lock; this scan starts
/// from the OWNER's own frame spills and names the locks the owner
/// touches: the suspended critical-section task still holds `this` of
/// the NEXT mutex it tried (mutexPrivate::wait's frame spills rdi=M2)
/// or of the mutex it holds. Scans the parked task's entry-sp window
/// (256 words) for heap pointers that shape-test as mutexPrivate
/// objects (vtable-deref + l∈{1,2} at +0x8), walks each hit's waiter
/// ring, and prints the mutex VA + l + ring so the M2→M3 chain can be
/// assembled across threads. Walker-only reads of the pinned task's
/// frozen mm; dfx-gated by the caller. Returns None when nothing in
/// the window shape-tests (plain cond/mutex parks).
/// 77th: the most recent CONTENDED (l==2) mutexPrivate lock word seen
/// by any ffrt_mutex_scan
/// slot 2 on it (the samgr load-wedge's live word, which shifts per
/// boot: 0x7ff0004b5ec8 on ohw108-110 vs 0x7ff000499a48 on ohw112).
pub static FRMTX_LIVE_WORD: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

pub fn ffrt_mutex_scan(task: *mut crate::process::Task) -> Option<alloc::string::String> {
    use core::fmt::Write as _;
    if task.is_null() {
        return None;
    }
    // SAFETY: diagnostic reads of the parked task under the
    // for_each/try contract; the task is pinned by the caller's pid
    // lookup and parked in the futex this scan decodes.
    let tk = crate::sched::edges::task_shared(task);
    let top = tk.kernel_stack_top_checked()?;
    #[cfg(feature = "x86_64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).rsp as u64;
    #[cfg(feature = "riscv64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
    #[cfg(feature = "aarch64")]
    let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
    if usp == 0 {
        return None;
    }
    let aspace = tk.address_space_arc()?;
    let root = aspace.root_ppn();
    let mgr = aspace.vma_try_read()?;
    let rd = |va: u64| -> Option<u64> {
        // SAFETY: read-only page-table walk of the parked task's mm.
        match crate::sync::edges::pt_walk(root, va) {
            Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                let kv = crate::arch::mm::memory_layout::phys_to_virt(
                    crate::arch::mm::memory_layout::PhysAddr::new((ppn << 12) | (va & 0xfff)),
                );
                // SAFETY: linear-mapped RAM word.
                Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
            }
            _ => None,
        }
    };
    let heapish = |va: u64| -> bool {
        if va <= 0x10000 || (va >> 47) != 0 {
            return false;
        }
        match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
            Some(vma) => {
                !vma.flags().is_executable()
                    && !vma.flags().contains(crate::mm::vma::VmaFlags::GROWSDOWN)
            }
            None => false,
        }
    };
    let exec_ptr = |va: u64| -> bool {
        match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
            Some(vma) => vma.flags().is_executable(),
            None => false,
        }
    };
    // mutexPrivate shape at base B (DWARF-verified): +0 = vtable ptr
    // (file-backed, derefs to exec), +0x8 = l word in {1,2}, +0x10/+0x18
    // = waiter LinkedList {prev,next} — self-linked when idle, otherwise
    // a closed ring whose first node's prev points back at B+0x10.
    // 61st (ohw14): ExecuteCtx ALSO has a vtable (virtual dtor) and its
    // +0x8 QoS (value 1 or 2) mimics the l word — the first cut matched
    // every parked thread's own ctx (m1=...l2 with an empty ring). The
    // ctx's +0x10 is the task ptr and +0x18 the 8-byte-hole garbage —
    // both fail the ring-head test below.
    let mutex_at = |b: u64| -> bool {
        match (rd(b), rd(b + 0x8), rd(b + 0x10), rd(b + 0x18)) {
            (Some(v), Some(l), Some(p), Some(n)) => {
                ((l & 0xffff_ffff) == 1 || (l & 0xffff_ffff) == 2)
                    && heapish(v)
                    && rd(v).map_or(false, exec_ptr)
                    && ((p == b + 0x10 && n == b + 0x10)
                        || (heapish(n) && rd(n) == Some(b + 0x10)))
            }
            _ => false,
        }
    };
    let mut out = alloc::string::String::new();
    let mut nhit = 0usize;
    let mut seen_locks: [u64; 4] = [0; 4];
    for wi in 0..256u64 {
        if nhit >= 4 {
            break;
        }
        let Some(w) = rd(usp + 8 * wi) else {
            continue;
        };
        if !heapish(w) {
            continue;
        }
        // The frame may spill &m (mutexPrivate*) or &m->l — test both.
        for &b in &[w, w.wrapping_sub(0x8)] {
            if seen_locks.contains(&b) || !heapish(b) {
                continue;
            }
            if !mutex_at(b) {
                continue;
            }
            seen_locks[nhit % 4] = b;
            nhit += 1;
            let l = rd(b + 0x8).unwrap_or(0) & 0xffff_ffff;
            // 77th: publish the first CONTENDED (l==2) mutex's lock word
            // — the wedge's live word shifts per boot, so the chain scan
            // re-publishes the real word every burst.
            if l == 2 {
                FRMTX_LIVE_WORD.store(b + 0x8, core::sync::atomic::Ordering::Relaxed);
            }
            let _ = write!(out, " m{nhit}={:#x}l{l}(", b);
            // Waiter ring: head node at b+0x10 (next at +0x0, prev +0x8).
            let head = b + 0x10;
            let mut cur = head;
            let mut hops = 0;
            for _ in 0..12 {
                let Some(nxt) = rd(cur) else { break };
                if nxt == head {
                    break;
                }
                if nxt == 0 || !heapish(nxt) || hops >= 8 {
                    break;
                }
                let _ = write!(out, "{}{:#x}", if hops == 0 { "" } else { "," }, nxt);
                cur = nxt;
                hops += 1;
            }
            let _ = write!(out, ") ");
            break;
        }
    }
    if nhit == 0 {
        return None;
    }
    Some(out)
}

// 81st (ohw126 frontier): the sync-holder futex park latch. The 80th's
// verdict needs the live word, but the tid-852 class park word SHIFTS per boot
// (and even mid-park: ohw126 0x7ff082348a84 -> ...fb4 within one page)
// so no fixed cmdline arm can target it. The TXN-HANG-BWR census is the
// first kernel component that SEES the word (a thread parked in FUTEX
// while holding a sync txn — exactly the AMS-looper shape); it latches
// the word here. The latch (a) feeds the immediate wake verdict, (b)
// arms a watch slot for the write side, (c) names the oh68 decode tgid
// (the holder's process — foundation on ohw126, not samgr, so the
// OH67_M2 gate would never decode it).
pub static FUXPARK_WORD: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
pub static FUXPARK_TID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub static FUXPARK_TGID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// Jiffies of the first latch (park age reference for the verdict line).
pub static FUXPARK_J: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// Census-side latch for a sync-holder futex park word (see the
/// FUXPARK statics). Called every audit burst; stores unconditionally so
/// a mid-park word SHIFT is tracked (the verdict fields follow the
/// newest row). rux:fuxstuck-gated by the caller.
pub fn fuxpark_latch(word: u64, tid: u32, tgid: u32) {
    use core::sync::atomic::Ordering::Relaxed;
    if word == 0 || word < 0x1000 {
        return;
    }
    let prev = FUXPARK_WORD.swap(word, Relaxed);
    FUXPARK_TID.store(tid, Relaxed);
    FUXPARK_TGID.store(tgid, Relaxed);
    if prev == 0 {
        FUXPARK_J.store(crate::drivers::timer::get_jiffies() as u32, Relaxed);
    }
}

/// 62nd: deep user frame chain for a parked task — the rbp chain up to
/// 24 frames (raw rips for offline symbolization) plus a 24-word raw
/// scan above the entry rsp (the spill window the rbp chain skips).
/// Walker-only reads of the pinned task's mm (the ffrt_chain_walk
/// contract); None when the entry frame is unavailable.
pub fn deep_ufw(task: *mut crate::process::Task) -> Option<alloc::string::String> {
    use core::fmt::Write as _;
    if task.is_null() {
        return None;
    }
    // SAFETY: diagnostic reads of the parked task under the caller's
    // pid-lookup pin; the derefs touch only the stack-top check.
    let tk = crate::sched::edges::task_shared(task);
    let top = tk.kernel_stack_top_checked()?;
    #[cfg(feature = "x86_64")]
    let (urbp, ursp) = {
        // INV-SCE-9: the entry frame at the stack top.
        let regs = crate::sched::edges::pt_regs_at_top(top);
        (regs.rbp as u64, regs.rsp as u64)
    };
    #[cfg(feature = "riscv64")]
    let (urbp, ursp) = {
        // INV-SCE-9: the entry frame at the stack top.
        let regs = crate::sched::edges::pt_regs_at_top(top);
        (regs.s0 as u64, regs.sp as u64)
    };
    #[cfg(feature = "aarch64")]
    let (urbp, ursp) = {
        // INV-SCE-9: the entry frame at the stack top.
        let regs = crate::sched::edges::pt_regs_at_top(top);
        (regs.regs[29] as u64, regs.sp as u64)
    };
    if ursp == 0 {
        return None;
    }
    let aspace = tk.address_space_arc()?;
    let root = aspace.root_ppn();
    let rd = |va: u64| -> Option<u64> {
        // SAFETY: read-only page-table walk of the parked task's mm.
        match crate::sync::edges::pt_walk(root, va) {
            Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                let kv = crate::arch::mm::memory_layout::phys_to_virt(
                    crate::arch::mm::memory_layout::PhysAddr::new((ppn << 12) | (va & 0xfff)),
                );
                // SAFETY: linear-mapped RAM word.
                Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
            }
            _ => None,
        }
    };
    let mut out = alloc::string::String::new();
    let mut rbp = urbp;
    let _ = write!(out, "rbp={:#x} rsp={:#x} chain:", rbp, ursp);
    for _ in 0..24 {
        if rbp < 0x1000 || rbp > 0x8000_0000_0000 || rbp & 7 != 0 {
            break;
        }
        let (Some(ret), Some(next)) = (rd(rbp + 8), rd(rbp)) else {
            break;
        };
        if ret >= 0x1000 {
            let _ = write!(out, " {:#x}", ret);
        }
        if next <= rbp || next.wrapping_sub(rbp) > 0x20_0000 {
            break;
        }
        rbp = next;
    }
    let _ = write!(out, " spill:");
    for i in 0..24u64 {
        if let Some(w) = rd(ursp + 8 * i) {
            let _ = write!(out, " {:#x}", w);
        }
    }
    Some(out)
}


/// sc57 (57th): one-shot region scan — a SUSPENDED FFRT coroutine's
/// stack lives in an 8MB stack-pool region (same class as the worker
/// pthread stacks the chain walk already sees); its frames hold the
/// contested lock pointer mid-stack while no thread does. Sweep the
/// top of every large anonymous region of the tgid's mm for the lock
/// range once per boot per lock; print region+offset hits.
/// 61st: single-word read through a task's page tables (walker-only,
/// diagnostic). Shared by the region scan's M3 shape test.
fn rd_word(root: u64, va: u64) -> Option<u64> {
    match crate::sync::edges::pt_walk(root, va) {
        Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
            let kv = crate::arch::mm::memory_layout::phys_to_virt(
                crate::arch::mm::memory_layout::PhysAddr::new((ppn << 12) | (va & 0xfff)),
            );
            // SAFETY: linear-mapped RAM word.
            Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
        }
        _ => None,
    }
}

/// 61st: heap-class pointer test against a task's VMA map (non-exec,
/// non-growdown, canonical userspace). Same rule as the chain walks.
/// `M` is the guard type returned by `vma_try_read` (derefs to the
/// VmaManager).
fn heap_class<M>(va: u64, mgr: &M) -> bool
where
    M: core::ops::Deref<Target = crate::mm::vma::VmaManager>,
{
    if va <= 0x10000 || (va >> 47) != 0 {
        return false;
    }
    match mgr.find(crate::mm::vma::VirtAddr::new(va as usize)) {
        Some(vma) => {
            !vma.flags().is_executable()
                && !vma.flags().contains(crate::mm::vma::VmaFlags::GROWSDOWN)
        }
        None => false,
    }
}

pub fn ffrt_lock_region_scan(tgid: u32, lock: u64) -> alloc::string::String {
    use core::fmt::Write as _;
    use core::sync::atomic::Ordering::Relaxed;
    static DONE: [core::sync::atomic::AtomicU64; 4] =
        [const { core::sync::atomic::AtomicU64::new(0) }; 4];
    let mut slot = DONE[0].load(Relaxed);
    let mut free = false;
    for d in DONE.iter() {
        let v = d.load(Relaxed);
        if v == lock {
            return alloc::string::String::new();
        }
        if v == 0 {
            free = true;
        }
    }
    if !free && slot != 0 {
        return alloc::string::String::new();
    }
    for d in DONE.iter() {
        if d
            .compare_exchange(0, lock, Relaxed, Relaxed)
            .is_ok()
        {
            slot = lock;
            break;
        }
    }
    if slot != lock {
        return alloc::string::String::new();
    }
    let lo = lock.saturating_sub(0x180);
    let hi = lock + 0x28;
    let mut out = alloc::string::String::new();
    let mut scanned_regions = 0usize;
    crate::sched::for_each_task_try(|task| {
        if scanned_regions > 0 {
            return;
        }
        // SAFETY: diagnostic reads under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        let Some(aspace) = tk.address_space_arc() else {
            return;
        };
        let Some(mgr) = aspace.vma_try_read() else {
            return;
        };
        let root = aspace.root_ppn();
        for vma in mgr.iter() {
            if scanned_regions >= 160 {
                break;
            }
            let start = vma.start().as_usize() as u64;
            let end = vma.end().as_usize() as u64;
            let size = end - start;
            // stack-pool class: large anonymous regions.
            // 61st: the floor drops to 0xF0000 — the FFRT coroutine
            // stacks are 1 MB (FFRT_STACK_SIZE 1<<20) mmap'd chunks;
            // the old 4 MB floor swept ONLY the 8 MB OS_IPC thread
            // stacks (whose waiters are the A1 BLOCK_THREAD class) and
            // NEVER the coroutine pool where the M2 HOLDER (A2)
            // suspends.
            if !matches!(vma.vma_type(), crate::mm::vma::VmaType::Anonymous)
                || size < 0xF_0000
                || size > 0x20_0_0000
            {
                continue;
            }
            scanned_regions += 1;
            // 61st: sweep EVERY 1MB chunk top (32 KB each) — the FFRT
            // coroutine stack pool packs 1 MB stacks back to back, and
            // a suspended coroutine's active window sits within a few
            // KB BELOW ITS OWN chunk top. The old region-top-only
            // window (last 0x40000) saw only the HIGHEST chunk's
            // coroutine (ohw13-17: always the A1 waiter class) and
            // never the holder's (A2) stack deeper in the pool.
            let mut hits = 0;
            let chunk: u64 = 0x10_0000;
            let win: u64 = 0x8000;
            let mut chunk_top = end;
            while chunk_top > start && hits < 12 {
                let wlo = chunk_top.saturating_sub(win).max(start);
                let mut va = wlo;
                while va < chunk_top && hits < 12 {
                // SAFETY: walker read of the frozen user region.
                let Some(w) = (|| {
                    match crate::sync::edges::pt_walk(root, va) {
                        Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                            let kv = crate::arch::mm::memory_layout::phys_to_virt(
                                crate::arch::mm::memory_layout::PhysAddr::new(
                                    (ppn << 12) | (va & 0xfff),
                                ),
                            );
                            // SAFETY: linear-mapped RAM word.
                            Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
                        }
                        _ => None,
                    }
                })() else {
                    va += 8;
                    continue;
                };
                if w >= lo && w < hi {
                    // sc57: dump return-address candidates around the
                    // hit (words in executable VMAs) — a waiter's frames
                    // show mutexPrivate::wait/libc++/futex; a suspended
                    // coroutine holding the lock shows its mid-section
                    // call chain (IPC/binder/queue frames).
                    // 61st: ALSO shape-test the window words as
                    // mutexPrivate objects — the suspended critical
                    // section's INNERMOST lock attempt (M3: the
                    // PostTask/handler-queue lock A waits on while
                    // holding THIS lock) spills its pointer in the same
                    // frames. Naming M3 here closes the M2→M3 hop
                    // without another boot.
                    let mut fr = alloc::string::String::new();
                    let mut m3: Option<u64> = None;
                    // window biased ABOVE the hit (older frames — the
                    // guard's callers: the code12/beget path)
                    // 61st: the window covers BOTH directions now — the
                    // frames ABOVE the hit are the outer callers, and the
                    // frames BELOW it (newer, deeper) hold the suspension
                    // site: when the task holds THIS lock and waits on an
                    // INNER mutex (M3 = the PostTask/queue lock), M3's
                    // pointer spill sits below the outer lock()'s rdi
                    // spill. 0x400 down covers the wait/lock frames.
                    for k in -128i64..72 {
                        let fa = (va as i64 + 8 * k - 0x40) as u64;
                        let Some(x) = (|| {
                            match crate::sync::edges::pt_walk(root, fa) {
                                Some((ppn2, bits2))
                                    if bits2 & 1 != 0 && bits2 & 0x4 != 0 && ppn2 != 0 =>
                                {
                                    let kv2 = crate::arch::mm::memory_layout::phys_to_virt(
                                        crate::arch::mm::memory_layout::PhysAddr::new(
                                            (ppn2 << 12) | (fa & 0xfff),
                                        ),
                                    );
                                    // SAFETY: linear-mapped RAM word.
                                    Some(crate::sync::edges::read_volatile_u64(kv2.as_usize()))
                                }
                                _ => None,
                            }
                        })() else {
                            continue;
                        };
                        if matches!(
                            mgr.find(crate::mm::vma::VirtAddr::new(x as usize)),
                            Some(v2) if v2.flags().is_executable()
                        ) {
                            let _ = write!(fr, " {:#x}", x);
                            continue;
                        }
                        // mutexPrivate shape at x or x-8 (DWARF layout:
                        // vtable +0, l +8, ring head +0x10/+0x18;
                        // ExecuteCtx excluded by the ring-head test).
                        for &b in &[x, x.wrapping_sub(0x8)] {
                            if b == lock || !heap_class(b, &mgr) {
                                continue;
                            }
                            let (Some(vt), Some(lw), Some(pv), Some(nx)) = (
                                rd_word(root, b),
                                rd_word(root, b + 0x8),
                                rd_word(root, b + 0x10),
                                rd_word(root, b + 0x18),
                            ) else {
                                continue;
                            };
                            let l = lw & 0xffff_ffff;
                            if !(l == 1 || l == 2) {
                                continue;
                            }
                            let vt_ok = heap_class(vt, &mgr)
                                && rd_word(root, vt)
                                    .map_or(false, |f| {
                                        matches!(
                                            mgr.find(crate::mm::vma::VirtAddr::new(f as usize)),
                                            Some(v3) if v3.flags().is_executable()
                                        )
                                    });
                            let ring_ok = (pv == b + 0x10 && nx == b + 0x10)
                                || (heap_class(nx, &mgr) && rd_word(root, nx) == Some(b + 0x10));
                            if vt_ok && ring_ok && m3.is_none() {
                                m3 = Some(b);
                            }
                        }
                    }
                    let _ = write!(
                        out,
                        " r[{:#x}]+{:#x}(={:#x}) fr:{}",
                        start,
                        va - start,
                        w,
                        fr
                    );
                    if let Some(mb) = m3 {
                        let ml = rd_word(root, mb + 0x8).unwrap_or(0) & 0xffff_ffff;
                        let _ = write!(out, " M3={:#x}l{}", mb, ml);
                        // One holder scan per M3 per boot (the same
                        // stack/region sweep the walk uses for M2).
                        let hs = ffrt_lock_holder_scan(tgid, mb);
                        if !hs.is_empty() {
                            let _ = write!(out, " M3h[{}]", hs);
                        }
                    }
                    hits += 1;
                }
                va += 8;
                }
                chunk_top = chunk_top.saturating_sub(chunk);
            }
        }
    });
    out
}

/// sc57 (57th): holder scan — for a named lock-object address (the
/// waiter ring's closing head), scan every same-tgid thread's
/// entry-sp window for the lock pointer (the holder's active
/// lock_guard keeps `&lock` spilled in its frame). Walker-only reads
/// of each parked task's frozen mm; dfx-gated by the caller. Returns
/// "tid+off, ..." candidate list (empty string when none).
/// 61st (ohw19 handoff): ONE-SHOT heap census of every ffrt::mutex
/// object in the tgid's address space. Signature: the mutexPrivate
/// vtable pointer at +0 — a SINGLE runtime VA per boot (read from the
/// KNOWN wedge lock), so every hit is a real ffrt::mutex (ExecuteCtx's
/// vtable differs; the QoS false-positive class is structurally
/// excluded). For each object: l value + waiter ring (up to 6 hops) +
/// the ring members' containing-ctx hint. The lock that is stuck
/// held-with-waiters and is NOT the watched one = L3 (the FFRT-internal
/// lock the M2 holder suspended on) — the cycle bottom the region scan
/// could not reach (the holder's guard lives in a coroutine chunk the
/// chunk-top sweep missed). Once per boot per tgid; the walk over the
/// anon VMAs is the cost (bounded by the same 160-region cap).
/// 61st: the heap-map arm flag — the chain closure stores the known
/// lock's OBJECT base here; the censusd KTHREAD consumes it ONCE and
/// runs the scan in sleepable context. The first cut called the map
/// straight from the TXN-HANG print path (timer/softirq): a full-heap
/// walk with IRQs off — ohw20's console died at 35 s mid-scan.
pub static HEAPMAP_ARM: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

/// oh67 (67th session): the chain-closed M2 lock object base + the
/// tgid whose chain closed on it — armed once alongside HEAPMAP_ARM;
/// consumed by oh67_m2_decode for the definitive per-round decode.
pub static OH67_M2: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
pub static OH67_M2_TGID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// oh67: definitive M2 decode. samgr's SystemAbilityManager singleton
/// pointer lives in the executable's BSS (ELF vaddr 0xc7048, symbol
/// _ZN4OHOS20SystemAbilityManager8instanceE); the executable RX
/// segment maps file offset 0x42000 — bias = vma_start - 0x42000.
/// With the singleton base, which MEMBER M2 is resolves by offset
/// against the DWARF member table of this exact image
/// (dBinderServiceLock_@432 shared, abilityMapLock_@524 shared,
/// listenerMapLock_@616, onDemandLock_@728, systemProcessMapLock_@840,
/// startingProcessMapLock_@928, saProfileMapLock_@1104,
/// loadRemoteLock_@1168, saFrequencyLock_@1256 — samgr::mutex ==
/// ffrt::mutexPrivate). Then print l/wlock and walk the waiter ring
/// with the TRUE WaitUntilEntry layout: node{prev@0,next@8}
/// WaitEntry{prev@16,next@24,task@32,wtType@40} WaitUntilEntry
/// {status@44,hasWaitTime@48,tp@56 steady ns,cb@64,wl@112,cv@152}.
/// A non-null task field = a suspended-coroutine waiter (its wake
/// must come from the FFRT scheduler; gid names the dependency);
/// task==null = thread-mode (the looper pool).
/// oh67: pollfd decode for census rows whose (last) syscall is poll —
/// reads the caller's pollfd array through its own page tables (fd:i32,
/// events:i16, revents:i16) and resolves each fd through the task's
/// fdtable to a file path. For the infinite-timeout single-fd parks
/// (hdf_devmgr/audio_server class) this names the fd whose readiness
/// never arrives; for the wide catches (tid345 class) it shows the
/// array's head. Bounded to 6 entries + 6 path lookups.
pub fn oh67_poll_decode(
    task: *mut crate::process::Task,
    fds: u64,
    nfds: u64,
    timeout: u64,
) -> alloc::string::String {
    use core::fmt::Write as _;
    if task.is_null() || fds == 0 || nfds == 0 {
        return alloc::string::String::new();
    }
    // SAFETY: diagnostic reads of the audited task under the census
    // contract (the task is pinned by the caller's iteration).
    let tk = crate::sched::edges::task_shared(task);
    let Some(aspace) = tk.address_space_arc() else {
        return alloc::string::String::new();
    };
    let root = aspace.root_ppn();
    let rd = |va: u64| -> Option<u64> {
        // SAFETY: read-only page-table walk of the task's mm.
        match crate::sync::edges::pt_walk(root, va) {
            Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                let kv = crate::arch::mm::memory_layout::phys_to_virt(
                    crate::arch::mm::memory_layout::PhysAddr::new((ppn << 12) | (va & 0xfff)),
                );
                // SAFETY: linear-mapped RAM word.
                Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
            }
            _ => None,
        }
    };
    let mut out = alloc::string::String::new();
    let to = timeout as i64;
    let _ = write!(out, " PFD[to={} n={}", to, nfds);
    let n = nfds.min(6) as u64;
    for i in 0..n {
        let Some(w64) = rd(fds + 8 * i) else {
            let _ = write!(out, " unfetched");
            break;
        };
        let fd = w64 as u32 as i32;
        let events = ((w64 >> 32) & 0xffff) as u16;
        let revents = ((w64 >> 48) & 0xffff) as u16;
        if fd < 0 {
            let _ = write!(out, " fd=-");
            continue;
        }
        let file = tk
            .try_fdtable()
            .and_then(|fdt| fdt.get_file(fd as usize));
        let path = file
            .as_ref()
            .map(|f| f.path())
            .unwrap_or_else(|| alloc::string::String::from("closed"));
        let ready = file
            .as_ref()
            .and_then(|f| crate::syscall::misc::oh67_fd_ready(f))
            .unwrap_or_default();
        let ops = file
            .as_ref()
            .and_then(|f| f.get_ops().map(|o| o as *const _ as usize))
            .unwrap_or(0);
        let _ = write!(out, " fd={}(0x{:x}/0x{:x}:{})", fd, events, revents, path);
        if !ready.is_empty() {
            let _ = write!(out, " {}", ready);
        }
        let _ = write!(out, " ops={:#x}", ops);
    }
    out.push(']');
    out
}

pub fn oh67_m2_decode() -> alloc::string::String {
    use core::fmt::Write as _;
    use core::sync::atomic::Ordering::Relaxed;
    let m2 = OH67_M2.load(Relaxed);
    let tgid = OH67_M2_TGID.load(Relaxed);
    if m2 == 0 || tgid == 0 {
        return alloc::string::String::new();
    }
    let mut out = alloc::string::String::new();
    let mut done = false;
    crate::sched::for_each_task_try(|task| {
        // SAFETY: diagnostic read-only walk under the for_each contract.
        let tk = crate::sched::edges::task_shared(task);
        if done || tk.tgid() as u32 != tgid {
            return;
        }
        let Some(aspace) = tk.address_space_arc() else {
            return;
        };
        let root = aspace.root_ppn();
        let rd = |va: u64| -> Option<u64> {
            // SAFETY: read-only page-table walk of this task's mm.
            match crate::sync::edges::pt_walk(root, va) {
                Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                    let kv = crate::arch::mm::memory_layout::phys_to_virt(
                        crate::arch::mm::memory_layout::PhysAddr::new(
                            (ppn << 12) | (va & 0xfff),
                        ),
                    );
                    // SAFETY: linear-mapped RAM word.
                    Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
                }
                _ => None,
            }
        };
        let rd32 = |va: u64| -> Option<u32> {
            rd(va & !7).map(|w| (w >> ((va & 4) * 8)) as u32)
        };
        // 1. executable bias: collect EVERY exec VMA with file offset
        //    0x42000 and length 0x77000 (another lib can coincide); the
        //    right one is the bias whose BSS instance word reads a
        //    canonical user pointer.
        let mut biases: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        if let Some(mgr) = aspace.vma_try_read() {
            for vma in mgr.iter() {
                if vma.offset() == 0x42000
                    && vma.flags().is_executable()
                    && (vma.end().as_usize() - vma.start().as_usize()) == 0x77000
                {
                    // The RX LOAD is p_offset 0x42000 at p_vaddr
                    // 0x43000 (segments not congruent mod page): the
                    // vma START maps p_vaddr 0x43000, so bias = start -
                    // 0x43000.
                    biases.push(vma.start().as_usize() as u64 - 0x43000);
                }
            }
        }
        let mut bias = 0u64;
        let mut inst = 0u64;
        for b in biases.iter() {
            match rd(b + 0xc7048) {
                Some(v) if v > 0x10000 && (v >> 47) == 0 => {
                    bias = *b;
                    inst = v;
                    break;
                }
                _ => continue,
            }
        }
        if bias == 0 {
            let _ = write!(
                out,
                " OH67[tgid={} biases={:?} inst0={:#x} ilock0={:#x} text0={:#x}]",
                tgid,
                biases,
                biases.first().map(|b| rd(b + 0xc7048).unwrap_or(0)).unwrap_or(0),
                biases
                    .first()
                    .map(|b| rd(b + 0xc7008).unwrap_or(0))
                    .unwrap_or(0),
                biases
                    .first()
                    .map(|b| rd(b + 0x43000).unwrap_or(0))
                    .unwrap_or(0)
            );
        } else {
            let off = m2.wrapping_sub(inst);
        let name = match off {
            432 => "dBinderServiceLock_(shared)",
            524 => "abilityMapLock_(shared)",
            616 => "listenerMapLock_",
            728 => "onDemandLock_",
            840 => "systemProcessMapLock_",
            928 => "startingProcessMapLock_",
            1104 => "saProfileMapLock_",
            1168 => "loadRemoteLock_",
            1256 => "saFrequencyLock_",
            _ => "NOT-A-MEMBER(external-object?)",
        };
        let l = rd32(m2 + 0x8).unwrap_or(0xffff_ffff);
        let wl = rd32(m2 + 0xc).unwrap_or(0xffff_ffff);
        let _ = write!(
            out,
            " OH67[bias={:#x} inst={:#x} m2-inst=+{}({}) l={} wlock={}",
            bias, inst, off, name, l, wl
        );
        }
        // 3. waiter ring walk (true layout): head = m2+0x10,
        //    first = *(m2+0x18), entries link node.next@+8.
        let head = m2 + 0x10;
        let mut cur = rd(m2 + 0x18).unwrap_or(0);
        let mut n = 0u32;
        let mut cotasks: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        while cur != 0 && cur != head && n < 40 {
            if (cur >> 47) != 0 || cur < 0x1000 {
                let _ = write!(out, " w{}={:#x}BAD", n, cur);
                break;
            }
            let taskp = rd(cur + 0x20).unwrap_or(0);
            let st = rd32(cur + 0x2c).unwrap_or(0xffff);
            let tp = rd(cur + 0x38).unwrap_or(0);
            if taskp != 0 && (taskp >> 47) == 0 && taskp > 0x1000 {
                cotasks.push(taskp);
                let _ = write!(
                    out,
                    " w{}={:#x}TASK(gid={:#x})",
                    n,
                    cur,
                    rd(taskp + 0x20).unwrap_or(0)
                );
            } else {
                let _ = write!(out, " w{}={:#x}thr(st={} tp={})", n, cur, st, tp);
            }
            let nx = rd(cur + 0x8);
            match nx {
                Some(v) if v != 0 && (v == head || ((v >> 47) == 0 && v > 0x1000)) => cur = v,
                _ => {
                    let _ = write!(out, " ring-break@{:#x}", cur);
                    break;
                }
            }
            n += 1;
        }
        let _ = write!(out, " waiters={}", n);
        // 4. suspended-coroutine waiter decode (task != null): TaskBase
        //    {type@24 gid@32 status@48 createTime@96 executeTime@104
        //     fromTid@112} — gid + executeTime stamp the dependency the
        //    M2 waiter graph is stuck on.
        for (i, &ctp) in cotasks.iter().take(4).enumerate() {
            let _ = write!(
                out,
                " ct{}[gid={:#x} type={} st={} cr={} ex={} ftid={}]",
                i,
                rd(ctp + 0x20).unwrap_or(0),
                rd32(ctp + 0x18).unwrap_or(0xffff),
                rd(ctp + 0x30).unwrap_or(0) & 0xff,
                rd(ctp + 0x60).unwrap_or(0),
                rd(ctp + 0x68).unwrap_or(0),
                rd32(ctp + 0x70).unwrap_or(0xffff)
            );
        }
        // First task of the tgid answers the decode once.
        done = true;
    });
    out
}

// === oh68 (68th session): the holder's block primitive ===
//
// The 67th closed the M2 cycle shape but could not name the primitive the
// holder waits on INSIDE the listenerMapLock_ critical section. This
// instrument walks the FFRT TLS chain and the suspended coroutine's saved
// stack. Every offset below is BuildID-verified (libffrt.so bb6920ed,
// gdb DWARF; musl ld-musl-x86_64.so.1 99627cfd, disasm):
//
//   writer thread fs_base (kernel-tracked) -> musl struct pthread
//   tsd pointer @ fs+0x88 (pthread_getspecific: mov 0x88(%fsbase),%rax)
//   -> tsd[g_executeCtxTlsKey] — the key slot is FOUND BY VALIDATION
//   (scan 1..64; the ExecuteCtx's own tid@248 must equal the reading
//   thread's tid), so no libffrt load-bias discovery is needed (the
//   first cut matched libffrt's RX VMA shape and failed — segment skews
//   differ per build).
//   -> ExecuteCtx {vptr@0 qos@8 task@16 wn@32 lastGid_@240 tid@248
//      threadType_@252}; wn (WaitUntilEntry) cv @ ctx+216, so a
//      WaitQueue::ThreadWait park futexes on ctx+224 (musl cond seq
//      word = cv+8 — cond_timedwait lea 0x8(%cond)).
//
//   ctx->task STAYS set while a thread-mode task parks inside Execute()
//   (ThreadWait under wn.cv); a COROUTINE task's ctx->task is cleared the
//   moment it yields (ExecuteTask epilogue), so the holder coroutine is
//   captured at the acquire WRITE itself
//   — the only instant the writer provably executes the holder.
//
//   CoTask (432B): TaskBase{type@24 gid@32 status@48 createTime@96
//   executeTime@104 fromTid@112}, func_storage@116, label@216 (libc++
//   string: short = size in byte0>>1, chars at +1; long = size@+8,
//   ptr@+16), we@256{task@280}, wue@296, coRoutine@304, threadMode_@425.
//   CoRoutine (128B): status@0 thEnv@8 task@16 fiber ctx@24 {RBX@+0 RBP@+8
//   R12..R15@+0x10..0x28 RSP@+0x30 RIP@+0x38 -> co+72/co+80}, stkMem@104
//   {size@104 magic@112 stk@120}; the coroutine stack is [co+120,
//   co+120+size) with the saved RSP inside it, growing down.
//
// All reads are page-table walks of frozen wedged memory; rux:fuxstuck (retired dfx=fuxstuck)
// gates the print sites (the audit burst and the FW write path).
// x86_64-only (the OH image and the fs/TLS offsets are x86_64).

/// g_executeCtxTlsKey VALUE (cached per boot; 0 = unknown).
static OH68_KEY: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// ExecuteCtx of the latched acquire writer (0 = none).
pub static OH68_OWNER_CTX: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// ctx->task at the acquire write (the holder coroutine/thread task).
pub static OH68_OWNER_TASK: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static OH68_ROOT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// tgid the cached root belongs to (81st: the park-row decode targets a
/// DIFFERENT process than the OH67-M2 samgr slot — a stale cross-tgid
/// root would read the wrong address space).
static OH68_ROOT_TGID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// A live CoTask pointer seen by the worker sweep (thread-mode or
/// queued) — the anchor for the slab sweep's derived window (81st).
static OH68_SWEEP_TASK: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);

#[cfg(target_arch = "x86_64")]
fn oh68_fs_base(tk: &crate::process::Task) -> u64 {
    tk.thread().fs_base
}
#[cfg(not(target_arch = "x86_64"))]
fn oh68_fs_base(_tk: &crate::process::Task) -> u64 {
    0
}

/// Resolve a thread's ExecuteCtx from its tsd array: the cached key, or a
/// validated scan of slots 1..64 (ctx->tid == the reading thread's tid).
/// Returns the ctx pointer (0 = not found); caches the key on first hit.
#[cfg(target_arch = "x86_64")]
fn oh68_ctx_of(root: u64, fs: u64, tid: u32) -> u64 {
    use core::sync::atomic::Ordering::Relaxed;
    if fs == 0 {
        return 0;
    }
    let Some(tsd) = rd_word(root, fs + 0x88) else {
        return 0;
    };
    if (tsd >> 47) != 0 || tsd < 0x1000 {
        return 0;
    }
    let try_ctx = |c: u64| -> bool {
        c != 0 && (c >> 47) == 0 && c > 0x1000 && matches!(rd_word(root, c + 248), Some(v) if (v & 0xffff_ffff) as u32 == tid)
    };
    let cached = OH68_KEY.load(Relaxed) as u64;
    if cached != 0 {
        if let Some(c) = rd_word(root, tsd + cached * 8) {
            if try_ctx(c) {
                return c;
            }
        }
    }
    for k in 1u64..64 {
        let Some(c) = rd_word(root, tsd + k * 8) else {
            continue;
        };
        if try_ctx(c) {
            OH68_KEY.compare_exchange(
                0,
                k as u32,
                Relaxed,
                Relaxed,
            )
            .ok();
            return c;
        }
    }
    0
}
#[cfg(not(target_arch = "x86_64"))]
fn oh68_ctx_of(_root: u64, _fs: u64, _tid: u32) -> u64 {
    0
}

/// Called from the FW write path on an exact acquire-class write
/// (old==0): the faulting thread is executing the lock acquirer at this
/// instant. Reads its TLS chain and latches ctx->task (the holder) plus

/// oh68: audit-time decode. Walks EVERY samgr thread's TLS chain (worker
/// sweep — a thread-mode holder keeps ctx->task set while parked inside
/// Execute()), decodes the latched acquire-time holder task (coroutine
/// case), and for each CoTask in the M2 waiter ring prints label +
/// coRoutine saved RSP/RIP (the notify tasks' identities). The owner's
/// saved coroutine stack is walked and every word landing in an exec VMA
/// is printed as a FILE OFFSET — offline addr2line against the identical
/// image .so names the exact cv/future frames.
pub fn oh68_holder_decode() -> alloc::string::String {
    use core::sync::atomic::Ordering::Relaxed;
    // 81st: when no OH67-M2 samgr web exists, decode the latched
    // sync-holder park's process instead (ohw126: foundation tid 852 —
    // the AMS looper parked in FFRT while owing accountmgr's txn; the
    // suspended task and its block primitive live in THAT process).
    let mut tgid = OH67_M2_TGID.load(Relaxed);
    if tgid == 0 {
        tgid = FUXPARK_TGID.load(Relaxed);
    }
    oh68_holder_decode_tgid(tgid)
}

/// 81st: explicit-tgid variant — the census park row decodes ITS OWN
/// process (ohw130: accountmgr tid 1188's park; the OH67_M2 samgr slot
/// would otherwise win the tgid choice on web-forming boots).
pub fn oh68_holder_decode_tgid(tgid: u32) -> alloc::string::String {
    use core::fmt::Write as _;
    use core::sync::atomic::Ordering::Relaxed;
    if tgid == 0 {
        return alloc::string::String::new();
    }
    let mut out = alloc::string::String::new();
    // Pass 1: any thread's aspace root (shared across the tgid). The
    // cache is tgid-scoped: a root latched for another process must not
    // leak into this decode (81st).
    if OH68_ROOT_TGID.load(Relaxed) != tgid {
        OH68_ROOT.store(0, Relaxed);
        OH68_ROOT_TGID.store(tgid, Relaxed);
    }
    crate::sched::for_each_task_try(|task| {
        if OH68_ROOT.load(Relaxed) != 0 {
            return;
        }
        // SAFETY: diagnostic read under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        if let Some(aspace) = tk.address_space_arc() {
            OH68_ROOT.store(aspace.root_ppn(), Relaxed);
        }
    });
    let root = OH68_ROOT.load(Relaxed);
    if root == 0 {
        return alloc::string::String::new();
    }
    let key = OH68_KEY.load(Relaxed);
    let rd = |va: u64| -> Option<u64> { rd_word(root, va) };
    let rd32 = |va: u64| -> Option<u32> { rd(va & !7).map(|w| (w >> ((va & 4) * 8)) as u32) };
    let _ = write!(out, " OH68[tgid={} key={}", tgid, key);

    // Exec-VMA table for module-classification of stack words:
    // (start, end, file_off_at_start, name). ONE task's aspace (all
    // threads of the tgid share it — walking every thread duplicated the
    // table and burned the cap on dupes before reaching libffrt). Cap 48
    // (libipc_single/libdbinder sit past the old 24 cap and their frames
    // are the divergence evidence); prints once per decode.
    let mut exec_vmas: alloc::vec::Vec<(u64, u64, u64, alloc::string::String)> =
        alloc::vec::Vec::new();
    if root != 0 {
        crate::sched::for_each_task_try(|task| {
            if !exec_vmas.is_empty() || exec_vmas.len() >= 48 {
                return;
            }
            // SAFETY: diagnostic read under the for_each_task contract.
            let tk = crate::sched::edges::task_shared(task);
            if tk.tgid() as u32 != tgid {
                return;
            }
            if let Some(aspace) = tk.address_space_arc() {
                if let Some(mgr) = aspace.vma_try_read() {
                    for vma in mgr.iter() {
                        if vma.flags().is_executable() && exec_vmas.len() < 48 {
                            let name = aspace
                                .try_get_vma_file(vma.start().as_usize())
                                .map(|f| f.path())
                                .unwrap_or_default();
                            // Keep only the basename (bounded).
                            let base: alloc::string::String = name
                                .rsplit('/')
                                .next()
                                .unwrap_or("-")
                                .chars()
                                .take(24)
                                .collect();
                            exec_vmas.push((
                                vma.start().as_usize() as u64,
                                vma.end().as_usize() as u64,
                                vma.offset() as u64,
                                base,
                            ));
                        }
                    }
                }
            }
        });
    }
    for (i, &(s, e, f, ref n)) in exec_vmas.iter().enumerate() {
        let _ = write!(out, " v{}={:#x}-{:#x}/{:#x}/{}", i, s, e, f, n);
    }
    let word_off = |w: u64| -> Option<(usize, u64)> {
        for (i, &(s, e, f, _)) in exec_vmas.iter().enumerate() {
            if w >= s && w < e {
                return Some((i, w - s + f));
            }
        }
        None
    };

    // Worker sweep: every thread's ctx->task. Thread-mode holders show
    // task != 0; the park word for a ThreadWait is ctx+224 (wn.cv+8).
    let mut swept = 0u32;
    crate::sched::for_each_task_try(|task| {
        if swept >= 24 {
            return;
        }
        // SAFETY: diagnostic read under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        swept += 1;
        let tid = tk.pid() as u32;
        let fs = oh68_fs_base(tk);
        let ctx = oh68_ctx_of(root, fs, tid);
        if ctx == 0 {
            return;
        }
        let taskp = rd(ctx + 16).unwrap_or(0);
        let _ = write!(
            out,
            " w{}[ctx={:#x} task={:#x} gid={:#x} ty={} st={} ft={}",
            tid,
            ctx,
            taskp,
            if taskp > 0x1000 {
                rd(taskp + 0x20).unwrap_or(0)
            } else {
                0
            },
            if taskp > 0x1000 {
                rd32(taskp + 0x18).unwrap_or(0xffff)
            } else {
                0xffff
            },
            if taskp > 0x1000 {
                rd(taskp + 0x30).unwrap_or(0) & 0xff
            } else {
                0xff
            },
            if taskp > 0x1000 {
                rd32(taskp + 0x70).unwrap_or(0xffff)
            } else {
                0xffff
            }
        );
        // 81st: for thread-mode entries (task set — the thread parks
        // inside Execute()) also print the task LABEL (same SSO decode
        // as the cotask helper, long form included) and the ThreadWait
        // park word ctx+224, so a standing park row's uaddr correlates
        // with its FFRT task by construction instead of needing the
        // acquire latch.
        if taskp > 0x1000 && (taskp >> 47) == 0 {
            OH68_SWEEP_TASK.store(taskp, Relaxed);
            let w0 = rd(taskp + 0xd8).unwrap_or(0);
            let mut lbl: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
            if w0 & 1 == 0 {
                let n = ((w0 & 0xff) >> 1) as usize;
                if n > 0 && n <= 22 {
                    let w1 = rd(taskp + 0xd8 + 8).unwrap_or(0);
                    let w2 = rd(taskp + 0xd8 + 16).unwrap_or(0);
                    let buf = [w0, w1, w2];
                    for i in 1..=n {
                        let b = ((buf[i / 8] >> (8 * (i % 8))) & 0xff) as u8;
                        lbl.push(b);
                    }
                }
            } else {
                let size = rd(taskp + 0xd8 + 8).unwrap_or(0);
                let ptr = rd(taskp + 0xd8 + 16).unwrap_or(0);
                if size <= 64 && (ptr >> 47) == 0 && ptr > 0x1000 {
                    for i in 0..size as u64 {
                        let b = rd(ptr + i).map(|w| (w & 0xff) as u8).unwrap_or(0);
                        lbl.push(b);
                    }
                }
            }
            let _ = write!(
                out,
                " lbl=\"{}\" parkw={:#x}",
                core::str::from_utf8(&lbl).unwrap_or("?"),
                rd(ctx + 224).unwrap_or(0)
            );
        }
        let _ = write!(out, "]");
    });
    let _ = write!(out, " swept={}", swept);

    // Deep decode of one CoTask: base fields + label + wue/coRoutine/
    // threadMode + saved fiber RIP/RSP with their module file offsets.
    let cotask = |tp: u64,
                  tag: &str,
                  deep: bool,
                  out: &mut alloc::string::String| {
        if tp == 0 || (tp >> 47) != 0 || tp < 0x1000 {
            return;
        }
        let _ = write!(
            out,
            " {}[tp={:#x} gid={:#x} ty={} st={} ct={} ex={} ft={} wue={:#x} thrM={}",
            tag,
            tp,
            rd(tp + 0x20).unwrap_or(0),
            rd32(tp + 0x18).unwrap_or(0xffff),
            rd(tp + 0x30).unwrap_or(0) & 0xff,
            rd(tp + 0x60).unwrap_or(0),
            rd(tp + 0x68).unwrap_or(0),
            rd32(tp + 0x70).unwrap_or(0xffff),
            rd(tp + 0x128).unwrap_or(0),
            rd(tp + 0x1a9).map(|v| v & 0xff).unwrap_or(0xff)
        );
        // label (libc++ string @+216 = 0xd8; 24-byte SSO buffer spans
        // three words; long form: size@+8, ptr@+16).
        let w0 = rd(tp + 0xd8).unwrap_or(0);
        let mut lbl: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        if w0 & 1 == 0 {
            let n = ((w0 & 0xff) >> 1) as usize;
            if n > 0 && n <= 22 {
                let w1 = rd(tp + 0xd8 + 8).unwrap_or(0);
                let w2 = rd(tp + 0xd8 + 16).unwrap_or(0);
                let buf = [w0, w1, w2];
                for i in 1..=n {
                    let b = ((buf[i / 8] >> (8 * (i % 8))) & 0xff) as u8;
                    lbl.push(b);
                }
            }
        } else {
            let size = rd(tp + 0xd8 + 8).unwrap_or(0);
            let ptr = rd(tp + 0xd8 + 16).unwrap_or(0);
            if size <= 64 && (ptr >> 47) == 0 && ptr > 0x1000 {
                for i in 0..size as u64 {
                    let b = rd(ptr + i).map(|w| (w & 0xff) as u8).unwrap_or(0);
                    lbl.push(b);
                }
            }
        }
        let _ = write!(out, " lbl=\"{}\"", core::str::from_utf8(&lbl).unwrap_or("?"));
        // saved coroutine context (coRoutine@304 = 0x130)
        let co = rd(tp + 0x130).unwrap_or(0);
        if co != 0 && (co >> 47) == 0 && co > 0x1000 {
            let rsp = rd(co + 24 + 48).unwrap_or(0);
            let rip = rd(co + 24 + 56).unwrap_or(0);
            let stk_sz = rd(co + 0x68).unwrap_or(0);
            let ripoff = match word_off(rip) {
                Some((m, o)) => alloc::format!("v{}+{:#x}", m, o),
                None => alloc::string::String::from("?"),
            };
            let _ = write!(
                out,
                " co={:#x}(st={} rsp={:#x} rip={:#x}@{} sz={:#x})",
                co,
                rd32(co).unwrap_or(0xffff),
                rsp,
                rip,
                ripoff,
                stk_sz
            );
            let lo = co + 120;
            let hi = co + 120 + stk_sz.min(0x100000);
            if rsp >= lo && rsp < hi && (rsp & 7) == 0 {
                // Walk the suspended coroutine stack upward (older
                // frames); every word inside an exec VMA is a candidate
                // return address — print MODULE INDEX + FILE OFFSET for
                // offline addr2line. Deep: 6 KB / 40 prints; ring rows:
                // 12 / 2 KB.
                let (cap, win) = if deep { (40, 6144) } else { (12, 2048) };
                let mut found = 0u32;
                let mut va = rsp;
                let top = (rsp + win).min(hi);
                let _ = write!(out, " stk[");
                while va < top && found < cap {
                    if let Some(w) = rd(va) {
                        if let Some((m, off)) = word_off(w) {
                            let _ = write!(out, " v{}:{:#x}", m, off);
                            found += 1;
                        }
                    }
                    va += 8;
                }
                let _ = write!(out, "]");
            }
        }
    };

    // The latched acquire-time holder (coroutine case) — deep walk.
    let otask = OH68_OWNER_TASK.load(Relaxed);
    let octx = OH68_OWNER_CTX.load(Relaxed);
    let parkw = if octx != 0 { octx + 224 } else { 0 };
    let _ = write!(out, " owner[task={:#x} ctx={:#x} parkw={:#x}]", otask, octx, parkw);
    // oh68b probe: if the latched holder's saved RIP is not covered by
    // any EXEC vma, name the containing vma's recorded flags (an
    // exec-bit bookkeeping loss shows here; the 24-entry tables of
    // ohw71/72 lacked the rip's module entirely).
    if otask != 0 {
        if let Some(co) = rd(otask + 0x130) {
            if co > 0x1000 && (co >> 47) == 0 {
                if let Some(rip) = rd(co + 24 + 56) {
                    if word_off(rip).is_none() {
                        let mut named = false;
                        crate::sched::for_each_task_try(|task| {
                            if named {
                                return;
                            }
                            // SAFETY: diagnostic read under for_each.
                            let tk = crate::sched::edges::task_shared(task);
                            if tk.tgid() as u32 != tgid {
                                return;
                            }
                            if let Some(aspace) = tk.address_space_arc() {
                                if let Some(mgr) = aspace.vma_try_read() {
                                    if let Some(v) = mgr.find(crate::mm::vma::VirtAddr::new(
                                        rip as usize,
                                    )) {
                                        let name = aspace
                                            .try_get_vma_file(v.start().as_usize())
                                            .map(|f| f.path())
                                            .unwrap_or_default();
                                        let _ = write!(
                                            out,
                                            " RIPVMA[{}-{} off={:#x} flags={:#x} {}]",
                                            v.start().as_usize(),
                                            v.end().as_usize(),
                                            v.offset(),
                                            v.flags().bits(),
                                            name
                                        );
                                        named = true;
                                    }
                                }
                            }
                        });
                        if !named {
                            let _ = write!(out, " RIPVMA[none]");
                        }
                    }
                }
            }
        }
    }
    if otask != 0 {
        cotask(otask, "own", true, &mut out);
    }

    // The M2 ring's CoTask waiters (the notify tasks queued behind M2):
    // label + saved RIP names them without a full walk. Entry == the
    // task's own wue (heap WaitUntilEntry) marks the coroutine waiters;
    // thread parks (entry == some ctx+32) are covered by the sweep.
    let m2 = OH67_M2.load(Relaxed);
    if m2 != 0 {
        let head = m2 + 0x10;
        let mut cur = rd(m2 + 0x18).unwrap_or(0);
        let mut n = 0u32;
        let mut ct_n = 0u32;
        while cur != 0 && cur != head && n < 40 && ct_n < 4 {
            if (cur >> 47) != 0 || cur < 0x1000 {
                break;
            }
            let taskp = rd(cur + 0x20).unwrap_or(0);
            if taskp != 0 && (taskp >> 47) == 0 && taskp > 0x1000 {
                // Coroutine waiter on this mutex: the ring entry IS the
                // task's own we (CoTask+256 = +0x100). CV waiters sit at
                // task->wue (+0x128). Thread parks (entry == some ctx+32)
                // are covered by the sweep.
                if rd(taskp + 0x100) == Some(cur) || rd(taskp + 0x128) == Some(cur) {
                    cotask(taskp, "rw", false, &mut out);
                    ct_n += 1;
                }
            }
            match rd(cur + 0x8) {
                Some(v) if v != 0 && (v == head || ((v >> 47) == 0 && v > 0x1000)) => cur = v,
                _ => break,
            }
            n += 1;
        }
    }

    // 78th: CoTask slab sweep. The wedge's HOLDER (the suspended
    // mid-run task that acquired the processLock and CoWait'ed inside
    // the critical section) is invisible to everything above: it is
    // not in the mutex waiter ring (holders are not waiters), its
    // worker's ctx->task was cleared at the yield (the worker sweep
    // only sees thread-mode or queued tasks), and an acquire-time owner
    // latch needs the write observed BEFORE the acquire — the chain arms
    // at the first stuck print, which is AFTER the founder acquired
    // (ohw115: holder acquired pre-81.5 s, watch armed 84 s). A CoTask
    // whose saved coroutine RIP sits inside libffrt's CoWait internals
    // (vaddr class 0x87xxx-0x8axxx file-offset window — NOT
    // context_entry, the fresh-queue state) is a suspended mid-run
    // task; its saved stack names the critical-section site directly.
    // Sweep the CoTask heap neighborhood (observed 0x7ff0004cxx-
    // 0x7ff0005xxxx, 432-byte CoTask stride with neighbors at any
    // 8-byte offset), shape-test each candidate, print up to 24 with
    // label + saved rip/stack. Only runs when the M2 latch is set
    // (wedge live) and at most once per 30 s.
    {
        static SLAB_LAST_J: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        let nowj = crate::drivers::timer::get_jiffies() as u32;
        let lj = SLAB_LAST_J.load(Relaxed);
        if nowj.wrapping_sub(lj) >= 3000 {
            SLAB_LAST_J.store(nowj, Relaxed);
            let _ = write!(out, " SLAB[");
            let mut printed = 0u32;
            let mut scanned = 0u64;
            // 81st: the window is DERIVED, not fixed — ohw131's wedged
            // process (accountmgr-class) holds CoTasks at 0x7ff085xxxxxx,
            // far outside the samgr-era 0x7ff0004c-0x7ff00060 window the
            // 78th hardcoded (its SLAB printed empty, scanned=163840).
            // Anchor: any task pointer this decode already knows (a
            // sweep thread-mode task, the acquire latch, or the M2 ring
            // waiters); fall back to the old fixed window.
            let mut anchor = OH68_SWEEP_TASK.load(Relaxed);
            if anchor == 0 {
                anchor = OH68_OWNER_TASK.load(Relaxed);
            }
            if anchor == 0 {
                // The parked word itself lives in the wedged process's
                // heap — CoTasks from the same arena are often within
                // the window.
                anchor = FUXPARK_WORD.load(Relaxed) & !0xfff;
            }
            if anchor == 0 {
                anchor = OH67_M2.load(Relaxed);
            }
            // 81st fix: scan BOTH the derived anchor window AND the
            // legacy fixed window — when the anchor is the park word but
            // the CoTasks live in the samgr-era region (ohw136: word
            // 0x7ff000bcd5b4 vs CoTasks at 0x7ff0004c-0x7ff00060), the
            // derived-only window missed them exactly as the fixed-only
            // window missed the accountmgr class.
            let (win_lo, win_hi) = if anchor > 0x1000 && (anchor >> 47) == 0 {
                ((anchor - 0x100000).max(0x7ff000000000), anchor + 0x100000)
            } else {
                (0x7ff0004c0000u64, 0x7ff000600000u64)
            };
            let legacy = (0x7ff0004c0000u64, 0x7ff000600000u64);
            let mut wins = [(win_lo, win_hi), legacy];
            if (win_lo, win_hi) == legacy {
                wins = [legacy, (0, 0)];
            }
            // libffrt's RX segment covers the CoWait internals; the
            // context_entry trampoline (fresh, never-started coroutine)
            // is at file offset 0x86a24 on this image — a saved rip AT
            // it means queued, not suspended.
            'outer: for &(lo, hi) in wins.iter() {
            if lo == 0 {
                break;
            }
            for base in (lo..hi).step_by(8) {
                scanned += 1;
                if scanned > 400_000 {
                    break;
                }
                let w0 = match rd(base + 0xd8) {
                    Some(v) => v,
                    None => continue,
                };
                // SSO libc++ string at +0xd8 with a plausible length and
                // printable ASCII in the first 8 bytes (labels observed:
                // "sq_collect_6_PostTask_488" class).
                if w0 & 1 != 0 {
                    continue; // long-form label: rare; skip (ptr deref cost)
                }
                let n = ((w0 & 0xff) >> 1) as usize;
                if !(6..=22).contains(&n) {
                    continue;
                }
                let b0 = (w0 >> 8) & 0xff;
                let b1 = (w0 >> 16) & 0xff;
                let b2 = (w0 >> 24) & 0xff;
                // 81st: sq_ (serial-queue) OR any printable 6..22-char
                // label — the accountmgr/foundation classes name their
                // tasks differently; the shape tests below do the real
                // filtering.
                if !(0x20..0x7f).contains(&b0)
                    || !(0x20..0x7f).contains(&b1)
                    || !(0x20..0x7f).contains(&b2)
                {
                    continue;
                }
                // gid/ty/st plausibility (fields observed: gid<=0x1000,
                // ty in {2,3,4}, st in 1..=8).
                let gid = match rd(base + 0x20) {
                    Some(g) if (1..0x10000).contains(&g) => g,
                    _ => continue,
                };
                let ty = rd32(base + 0x18).unwrap_or(0xffff);
                if ty > 4 {
                    continue;
                }
                let st = rd(base + 0x30).unwrap_or(0) & 0xff;
                if !(1..=8).contains(&st) {
                    continue;
                }
                // coRoutine: a live fiber with a saved rip inside an exec
                // VMA.
                let co = match rd(base + 0x130) {
                    Some(c) if c > 0x1000 && (c >> 47) == 0 => c,
                    _ => continue,
                };
                let rsp = match rd(co + 24 + 48) {
                    Some(v) if v > 0x1000 && (v >> 47) == 0 => v,
                    _ => continue,
                };
                let rip = match rd(co + 24 + 56) {
                    Some(v) => v,
                    None => continue,
                };
                let ripoff = match word_off(rip) {
                    Some((m, o)) => alloc::format!("v{}+{:#x}", m, o),
                    None => continue,
                };
                // Label body (bytes 4..n of the SSO window span w0/w1/w2).
                let w1 = rd(base + 0xd8 + 8).unwrap_or(0);
                let w2 = rd(base + 0xd8 + 16).unwrap_or(0);
                let buf = [w0, w1, w2];
                let mut lbl: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
                for i in 1..=n {
                    let b = ((buf[i / 8] >> (8 * (i % 8))) & 0xff) as u8;
                    if !(0x20..0x7f).contains(&b) {
                        lbl.clear();
                        break;
                    }
                    lbl.push(b);
                }
                if lbl.is_empty() {
                    continue;
                }
                // Deep stack walk for the first few SUSPENDED mid-run
                // tasks (rip NOT at context_entry): the frames above the
                // CoWait name the in-critical-section site.
                let _ = write!(
                    out,
                    " {}[tp={:#x} g{} ty{} st{} rip={} \"{}\"]",
                    if printed == 0 { "" } else { "," },
                    base,
                    gid,
                    ty,
                    st,
                    ripoff,
                    core::str::from_utf8(&lbl).unwrap_or("?")
                );
                printed += 1;
                if printed <= 2 {
                    // Stack walk for the FIRST TWO matches (any module —
                    // the libffrt index shifts per boot; ohw119 had it
                    // at v47 and the hardcoded v19 gate suppressed every
                    // walk): saved rsp upward, exec-VMA words only. The
                    // frames above the CoWait name the samgr function
                    // that holds/waits the lock.
                    let stk_sz = rd(co + 0x68).unwrap_or(0).min(0x1800);
                    let hi = co + 120 + stk_sz;
                    if rsp >= co + 120 && rsp < hi && (rsp & 7) == 0 {
                        let _ = write!(out, " stk[");
                        let mut found = 0u32;
                        let mut va = rsp;
                        while va < hi && found < 16 {
                            if let Some(w) = rd(va) {
                                if let Some((m, o)) = word_off(w) {
                                    let _ = write!(out, " v{}:{:#x}", m, o);
                                    found += 1;
                                }
                            }
                            va += 8;
                        }
                        let _ = write!(out, "]");
                    }
                }
                if printed >= 24 {
                    break 'outer;
                }
            }
            }
            let _ = write!(out, " ] scanned={}", scanned);
        }
    }
    out
}

// ==== 82nd: SQWALK — the SerialQueue/QueueTask walk ====
//
// Why: musl rwlock readers are ANONYMOUS (count only, no list), so the
// 16 read-holders freezing every writer cannot be named from the lock.
// They are FFRT coroutines that yielded inside the read section; their
// stacks live in the heap and are reachable only through the task
// graph. The 81st's slab sweep printed empty on ohw127-139 because its
// shape test REQUIRED a short-form SSO label at +0xd8 — QueueTask
// labels are queue-name[_attr-name]_gid and routinely exceed the
// 22-char SSO window (long form, heap pointer). The sqwalk shape test
// is STRUCTURAL instead:
//   type@24 == ffrt_queue_task(3), gid@32 small, curStatus@49 valid,
//   handler_@440 -> queue_@8 -> BaseQueue validated by dequeFunc_@128
//   (a code pointer inside libffrt's EXEC vma) + printable name_@200.
// For every validated QueueTask AND every task referenced by its queue
// (whenMap_ tree, headTaskVec_ batch, nextTask_ chain, handler
// curTaskVec_), decode identity + saved coroutine context, walk the
// saved stack, and MATCH IT AGAINST THE FROZEN LOCK WORD: a reader
// suspended inside its critical section keeps the rwlock pointer in
// its saved stack.
//
// Layouts (libffrt bb6920ed; image copy and the unstripped out-tree
// twin verified same BuildID — ptype /o, 82nd):
//   BaseQueue(224)/SerialQueue(232): vptr@0, mutex_@8(64),
//     queueId_@72(u32), delayStatus_@76, isExit_@77,
//     isActiveState_@78, whenMap_@80 (libc++ __tree: begin_node@80,
//     root@88, size@96; node: left@0 right@8 parent@16 color@24,
//     value key@32 task@40), headTaskVec_@104 (begin@104 end@112
//     cap@120), dequeFunc_@128, cond_@136(64), name_@200(24).
//   QueueTask(496) = CoTask(432) + uptime_@432, handler_@440,
//     insertHead_@448, delay_@456, schedTimeout_@464, nextTask_@472,
//     isFinished_@480, onWait_@481, isWeStart_@482, prio_@484,
//     monitorWe_@488.
//   QueueHandler(320): qos_@0, queue_@8, isUsed_@16, execTaskId_@24,
//     maxConcurrency_@32, curTaskVec_@40 (begin@40 end@48), ...,
//     we_@264, threadMode_@316.

static SQW_TGID: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static SQW_WORD: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static SQW_CURSOR: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static SQW_HI: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static SQW_DONE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static SQW_LAST_J: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// root_ppn of the pass's mm (83rd: drained-word abandonment reads the
/// OPEN word through it — a transient reader pile must not lock the
/// wedge's own word out for the whole boot, ohw148's trap).
static SQW_ROOT: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
/// 83rd: RAW phase cursor + done latch — after the shape pass, a second
/// full-window scan looks for the lock word VALUE itself. ohw149's
/// foundation pass validated ZERO tasks (no shape hit anywhere in
/// 146 MB) while the lock sits frozen at 16 readers: if a holder keeps
/// the pointer in a register-save area or a stack buffer whose owning
/// task fails the shape test, only the raw value scan finds it — and
/// if the value appears NOWHERE in userspace, the reader COUNT is
/// leaked (abandoned coroutines), not held.
static SQW_RAWCUR: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static SQW_RAWDONE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// RAW-phase hits printed (cap across the whole phase).
static SQW_RAWHITS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// 83rd: set when the region table hits its cap (truncation visibility).
static SQW_TRUNC: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// 83rd: the open pass was armed from a deep CLUSTER (non-rwlock word);
/// such a pass never drains on value shape.
static SQW_DEEP: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
/// Mapped non-exec RW regions (the scan window): starts/ends pairs,
/// count in SQW_RN. Rebuilt per (tgid, word) burst pass.
static SQW_RSTARTS: [core::sync::atomic::AtomicU64; 512] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 512];
static SQW_RENDS: [core::sync::atomic::AtomicU64; 512] =
    [const { core::sync::atomic::AtomicU64::new(0) }; 512];
static SQW_RN: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// One sqwalk burst: scans up to SQW_BUDGET words from the cursor,
/// validating QueueTask candidates structurally and printing every
/// hit (task decode + queue summary + saved-stack lock-word match).
/// 83rd: split into ARM (cheap, callable from ANY context — softirq,
/// kthread: gates + sticky-word arbitration + pass OPEN, one page walk
/// worst case) and SLICE (the actual 1M-word burst — kthread ONLY:
/// ohw151 deadlocked both CPUs when a 594 MB window's bursts ran in
/// the timer softirq: the softirq-context locks stayed held across
/// seconds of page walks and every other CPU spun on them forever).
/// Sliced across bursts until the window is covered, then the RAW
/// phase, then latched. Prints through ConsoleWriter.
/// `deep`: armed from a >=12-thread futex cluster on a NON-rwlock word
/// (ohw152: 16 samgr threads never-woken on a cond-class ...194 word,
/// the same never-sent stall without any 0x80000010 face forming). The
/// raw phase then maps that word's holder graph in the host tgid.
/// The slice half of the walk: runs at most ONE burst (shape or raw
/// phase) of the OPEN pass. kthread context ONLY (censusd) — the
/// seconds-class page-walk loop must never run under softirq locks.
/// 83rd: self-driving pass resume — advance the OPEN sqwalk pass from
/// the censusd kthread (250 ms rounds; the slice self-gates to one
/// burst per 500 ms). The 82nd's trigger sites (census park rows,
/// freeze_scan clusters) only OPEN passes now (sqwalk_step = arm);
/// the pass must run to completion on its own clock, and NEVER in the
/// timer softirq (ohw151's both-CPU deadlock).
/// True once the heap map COMPLETED (successfully or having burned its
/// one successful-signature pass) — the consumer stops re-arming.
pub fn ffrt_mutex_heap_map_done() -> bool {
    HEAPMAP_DONE.load(core::sync::atomic::Ordering::Relaxed) != 0
}

/// 61st: retry path — clear the burn gates so the next kthread rounds
/// re-run the (sliced) scan against the deeper-wedged heap.
pub fn ffrt_mutex_heap_map_rearm() {
    HEAPMAP_DONE.store(0, core::sync::atomic::Ordering::Relaxed);
    HM_BURNED.store(0, core::sync::atomic::Ordering::Relaxed);
    HM_CUR.store(0, core::sync::atomic::Ordering::Relaxed);
}

static HEAPMAP_DONE: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
static HM_BURNED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);
pub(crate) static HM_CUR: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(0);
static HM_FOUND: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

pub fn ffrt_mutex_heap_map(tgid: u32, known_lock: u64) -> alloc::string::String {
    use core::fmt::Write as _;
    use core::sync::atomic::Ordering::Relaxed;
    if HM_BURNED.load(Relaxed) > 0 {
        return alloc::string::String::new();
    }
    if known_lock < 0x10000 {
        return alloc::string::String::new();
    }
    // Signature: the vtable VA of the known lock (same per boot for
    // every mutexPrivate of that .so).
    let mut sig: u64 = 0;
    let mut root: u64 = 0;
    crate::sched::for_each_task_try(|task| {
        // SAFETY: diagnostic read under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid || sig != 0 {
            return;
        }
        if let Some(aspace) = tk.address_space_arc() {
            root = aspace.root_ppn();
            sig = rd_word(root, known_lock).unwrap_or(0);
        }
    });
    if sig == 0 || root == 0 {
        return alloc::string::String::new();
    }
    // Signature + root are good: burn the one shot only now (a failed
    // signature pass must be retryable on the next kthread round —
    // ohw21 burned it on a transient address_space failure and the map
    // never printed).
    if HM_BURNED.fetch_add(1, Relaxed) > 0 {
        return alloc::string::String::new();
    }
    HEAPMAP_DONE.store(1, Relaxed);

    // 61st: the scan is SLICED — a persistent cursor resumes across
    // kthread rounds (300k words = ~0.3 s of page-table walks per
    // round). The unsliced first cut monopolized a CPU for the whole
    // scan and stalled the timer softirq (ohw23: TIMER-SOFTIRQ-STALL
    // cpu=0 age=5000ms pid=301). VMAs above 32 MB are skipped: the
    // mutexes live in the malloc arenas, not the 1-8 MB stack/pool
    // chunks that dominate samgr's large-anon volume.
    let budget: u64 = 300_000;
    let mut out = alloc::string::String::new();
    let mut found = HM_FOUND.load(Relaxed) as usize;
    let mut scanned: u64 = 0;
    let mut finished = true;
    crate::sched::for_each_task_try(|task| {
        // SAFETY: walker-only reads of the tgid's frozen mm.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        let Some(aspace) = tk.address_space_arc() else {
            return;
        };
        if aspace.root_ppn() != root {
            return;
        }
        let Some(m) = aspace.vma_try_read() else {
            return;
        };
        let mut cursor = HM_CUR.load(Relaxed);
        'vmas: for vma in m.iter() {
            let vt = vma.vma_type();
            // The heap class: anonymous arenas AND ashmem-backed
            // (FileBacked writable) — OH's malloc arenas may be
            // ashmem-typed; the vtable-signature match itself rejects
            // everything but mutexPrivate objects, so accept both.
            if !matches!(vt, crate::mm::vma::VmaType::Anonymous)
                && !matches!(vt, crate::mm::vma::VmaType::FileBacked)
            {
                continue;
            }
            if vma.flags().is_executable() {
                continue;
            }
            let start = vma.start().as_usize() as u64;
            let end = vma.end().as_usize() as u64;
            if end - start < 0x1_0000 || end - start > 0x200_0000 {
                continue;
            }
            // The FFRT mutexes all live in the SAME malloc arena as the
            // known lock (the deterministic 0x7ff0000xxxxx-class heap);
            // the 8 MB thread/coroutine stacks and the big pools sit
            // FAR above (0x7ff08xxxxxxxx) and only burn scan budget.
            // Window: ±64 MB around the known lock.
            let wlo = known_lock.saturating_sub(0x400_0000);
            let whi = known_lock.saturating_add(0x400_0000);
            if end <= wlo || start >= whi {
                continue;
            }
            if end <= cursor {
                continue;
            }
            let mut va = start.max(cursor & !0x7);
            while va < end {
                if scanned >= budget {
                    HM_CUR.store(va, Relaxed);
                    finished = false;
                    break 'vmas;
                }
                if let Some(w) = rd_word(root, va) {
                    if w == sig && va != known_lock {
                        let l = rd_word(root, va + 0x8).unwrap_or(0) & 0xffff_ffff;
                        let n = rd_word(root, va + 0x18).unwrap_or(0);
                        let mut hops = 0usize;
                        let mut ring = alloc::string::String::new();
                        let mut cur = va + 0x18;
                        for _ in 0..8 {
                            let Some(nx) = rd_word(root, cur) else {
                                break;
                            };
                            if nx == va + 0x10 {
                                break;
                            }
                            if nx == 0 || (nx >> 47) != 0 || hops >= 6 {
                                break;
                            }
                            let _ = write!(ring, "{:#x},", nx);
                            cur = nx;
                            hops += 1;
                        }
                        if (l == 1 || l == 2) && hops > 0 {
                            let _ = write!(
                                out,
                                " m{found}={:#x}l{l}ring[{hops}:{}]",
                                va,
                                ring
                            );
                            found += 1;
                            HM_FOUND.store(found as u32, Relaxed);
                        }
                    }
                }
                va += 8;
                scanned += 1;
            }
        }
        if finished {
            HM_CUR.store(0, Relaxed);
        }
    });
    if found == 0 {
        return alloc::string::String::new();
    }
    out
}

pub fn ffrt_lock_holder_scan(tgid: u32, lock: u64) -> alloc::string::String {
    use core::fmt::Write as _;
    let mut out = alloc::string::String::new();
    // The list head sits INSIDE the lock object; the lock itself
    // inside its container (SystemAbilityManager &c). Threads running
    // the container's methods hold `this` or &lock spilled — accept
    // any word in [lock-0x180, lock+0x28) and print the exact value
    // (common values across threads name the container base).
    let lo = lock.saturating_sub(0x180);
    let hi = lock + 0x28;
    crate::sched::for_each_task_try(|task| {
        // SAFETY: diagnostic reads under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        let Some(top) = tk.kernel_stack_top_checked() else {
            return;
        };
        #[cfg(feature = "x86_64")]
        let usp = crate::sched::edges::pt_regs_at_top(top).rsp as u64;
        #[cfg(feature = "riscv64")]
        let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
        #[cfg(feature = "aarch64")]
        let usp = crate::sched::edges::pt_regs_at_top(top).sp as u64;
        if usp == 0 {
            return;
        }
        let Some(aspace) = tk.address_space_arc() else {
            return;
        };
        let root = aspace.root_ppn();
        for wi in 0..2048u64 {
            // SAFETY: walker read of the parked task's frozen user
            // stack page.
            let Some(w) = (|| {
                match crate::sync::edges::pt_walk(root, usp + 8 * wi) {
                    Some((ppn, bits)) if bits & 1 != 0 && bits & 0x4 != 0 && ppn != 0 => {
                        let kv = crate::arch::mm::memory_layout::phys_to_virt(
                            crate::arch::mm::memory_layout::PhysAddr::new(
                                (ppn << 12) | ((usp + 8 * wi) & 0xfff),
                            ),
                        );
                        // SAFETY: linear-mapped RAM word.
                        Some(crate::sync::edges::read_volatile_u64(kv.as_usize()))
                    }
                    _ => None,
                }
            })() else {
                continue;
            };
            if w >= lo && w < hi {
                let _ = write!(out, " tid{}+{:#x}(={:#x})", tk.pid(), 8 * wi, w);
                // sc57: dump the hitting thread's frame candidates —
                // the holder's park site symbolizes directly. Bounded
                // to the first 6 hitting tids.
                {
                    // per-TID budget (a waiter thread hits the range at
                    // several spill slots; without this the first
                    // thread's repeats burn the whole budget)
                    static HOLDER_FRAMED_TIDS: [core::sync::atomic::AtomicU32; 8] =
                        [const { core::sync::atomic::AtomicU32::new(0) }; 8];
                    let tno = tk.pid();
                    if HOLDER_FRAMED_TIDS.iter().any(|t| {
                        t.load(core::sync::atomic::Ordering::Relaxed) == tno as u32
                    }) {
                        return; // already framed
                    } else {
                        let mut claimed = false;
                        for t in HOLDER_FRAMED_TIDS.iter() {
                            if t.compare_exchange(
                                0,
                                tno as u32,
                                core::sync::atomic::Ordering::Relaxed,
                                core::sync::atomic::Ordering::Relaxed,
                            )
                            .is_ok()
                            {
                                claimed = true;
                                break;
                            }
                        }
                        if !claimed {
                            return;
                        }
                    }
                    let Some(aspace2) = tk.address_space_arc() else {
                        return;
                    };
                    let root2 = aspace2.root_ppn();
                    let Some(_mgr2) = aspace2.vma_try_read() else {
                        return;
                    };
                    let mut fr = alloc::string::String::new();
                    for k in 0..96u64 {
                        let fa = usp + 8 * k;
                        let Some(x) = (|| {
                            match crate::sync::edges::pt_walk(root2, fa) {
                                Some((ppn2, bits2))
                                    if bits2 & 1 != 0 && bits2 & 0x4 != 0 && ppn2 != 0 =>
                                {
                                    let kv2 = crate::arch::mm::memory_layout::phys_to_virt(
                                        crate::arch::mm::memory_layout::PhysAddr::new(
                                            (ppn2 << 12) | (fa & 0xfff),
                                        ),
                                    );
                                    // SAFETY: linear-mapped RAM word.
                                    Some(crate::sync::edges::read_volatile_u64(kv2.as_usize()))
                                }
                                _ => None,
                            }
                        })() else {
                            continue;
                        };
                        if matches!(
                            _mgr2.find(crate::mm::vma::VirtAddr::new(x as usize)),
                            Some(v2) if v2.flags().is_executable()
                        ) {
                            let _ = write!(fr, " {:#x}", x);
                        }
                    }
                    let _ = write!(out, " tid{}fr:{}", tk.pid(), fr);
                }
            }
        }
    });
    out
}

/// Allocate a waiter slot
fn alloc_waiter() -> Option<usize> {
    for i in 0..WAITER_POOL_SIZE {
        let mut slot = WAITER_POOL[i].lock_irqsave();
        if slot.is_none() {
            // Reserve INSIDE the critical section: leaving the slot empty
            // until the caller initializes it let two CPUs hand out the
            // same index (review IPC-C2). A placeholder (task == null)
            // makes the slot visibly occupied; chain walkers skip null-task
            // waiters via the key/task checks below.
            *slot = Some(Waiter {
                key: FutexKey::new(0, 0, 0),
                task: core::ptr::null_mut(),
                bitset: 0,
                woken: false,
                park_j: 0,
                bucket: 0,
                next: None,
            });
            FUX_POOL_USED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            return Some(i);
        }
    }
    // sc58: stamp the exhaustion moment — the census reports it; a
    // wedge-time pool-full means FUTEX_WAITs spin in backoff retries,
    // invisible to the bucket-walk census.
    FUX_POOL_FULL_J.store(
        crate::drivers::timer::get_jiffies(),
        core::sync::atomic::Ordering::Relaxed,
    );
    None
}

/// Free a waiter slot
fn free_waiter(index: usize) {
    let mut slot = WAITER_POOL[index].lock_irqsave();
    *slot = None;
    // sc58: occupancy counter (census reads it O(1)).
    FUX_POOL_USED.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
}

/// Back off one jiffy when the waiter pool is exhausted (see
/// futex_wait_timeout). Sleeps INTERRUPTIBLE with a one-shot timer so a
/// slot frees while we are parked; returns immediately if no task/timer
/// context is available (caller retries anyway).
fn pool_full_backoff() {
    use crate::process::task::{Task, TaskState};

    let current = match crate::sched::current() {
        Some(c) => c as *mut Task,
        None => return,
    };
    let target = crate::drivers::timer::get_jiffies() + 1;
    let pid = crate::sched::edges::task_shared(current).pid();
    // arch-s5: typed one-shot guard — the scope-exit Drop cancels the
    // registration (the old explicit trailing del_timer).
    let Some(wake) = crate::timer::WakeArmed::arm_jiffy(target, pid) else {
        return; // no timer slot: busy retry (rare, bounded by wakers)
    };
    loop {
        if crate::drivers::timer::get_jiffies() >= target {
            break;
        }
        // Mark INTERRUPTIBLE BEFORE the final re-check (state-first
        // lost-wakeup discipline, same as sys_nanosleep).
        // SAFETY: current is the running task's pointer.
        crate::sched::edges::task_shared(current).set_state(TaskState::new(TaskState::INTERRUPTIBLE));
        if crate::drivers::timer::get_jiffies() >= target {
            // SAFETY: current is the running task's pointer.
            crate::sched::edges::task_shared(current).set_state(TaskState::new(TaskState::RUNNING));
            // A racing wake may have enqueued us while still executing —
            // take ourselves back off (NEW-C2 discipline).
            // SAFETY: current is the running task's pointer.
            crate::sched::dequeue_task(crate::sched::edges::task_shared(current));
            break;
        }
        // SAFETY: schedule() operates on the current task.
        crate::sched::schedule();
    }
    drop(wake);
}

/// Calculate futex hash value
pub(crate) fn futex_hash(key: &FutexKey) -> usize {
    // FWK (reference get_futex_key parity): object-keyed (SHARED-VMA)
    // words hash by the PHYSICAL word identity — a parent waiting on a
    // MAP_SHARED page at vaddr A and an exec'd child waking from a fresh
    // mmap at vaddr B share a bucket (the LTP tst_checkpoint protocol;
    // waitid08). Every anon word — PRIVATE-flag op or SHARED-semantic op
    // on a PRIVATE VMA — hashes (mm, uaddr): the musl cleartid interop
    // (priv=0 waiters vs the kernel's CLONE_CHILD_CLEARTID exit wake on
    // __thread_list_lock) lands both sides in ONE bucket by
    // construction, replacing the old phys-for-all bucketing. That old
    // scheme made anon keys frame-DEPENDENT: fork re-marks the page
    // RO+COW, the next store swaps the frame, and a parked waiter keyed
    // on the old frame became unreachable to every later wake — the
    // lostwake.c group strand (same-mm wake-miss with phys differing per
    // kill cycle; 8/8 parkers lost with a live waker).
    //
    // F12: the raw `uaddr % HASH_SIZE` clustered EVERY thread-stack
    // futex into ONE bucket. musl hands out 1 MB pthread stacks with a
    // fixed stride (0x101000 — stack + guard page), which is a multiple
    // of 64, so the ctid/join futex words of all threads of a process
    // landed in the same bucket: pth_str02's 1000-thread join chain
    // serialised on a single spinlock (all 256 pool slots chained in one
    // bucket, every wake/alloc walking 256 entries under that lock).
    // Fibonacci-multiply the identity so any fixed stride spreads
    // across the buckets.
    let x = if key.object {
        (key.phys >> 2) as u64
    } else {
        // mm: Arc allocation address (≥8-aligned); uaddr: 4-aligned.
        // Rotate the mm so its low entropy bits spread before the
        // Fibonacci multiply.
        (((key.mm as u64) >> 3).rotate_left(21)) ^ ((key.uaddr as u64) >> 2)
    };
    let mixed = x.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    // Take the high bits (multiplicative hashing) modulo HASH_SIZE.
    let bits = HASH_SIZE.trailing_zeros();
    (mixed >> (64 - bits)) as usize
}

/// Wake up waiters on a futex, keyed on the CURRENT task's mm.
pub fn futex_wake(uaddr: usize, flags: u32, nr_wake: i32, bitset: u32) -> i64 {
    let mm = current_futex_mm_id();
    futex_wake_in_mm(uaddr, mm, flags, nr_wake, bitset)
}

/// Wake up waiters on a futex keyed by an explicit mm identity.
///
/// Used by the exit path (clear_child_tid / robust list) where the waker's
/// CURRENT mm would be wrong or already dropped — the key must be the
/// EXITING task's mm.
///
/// Walks the hash chain for the given futex, waking up to `nr_wake` tasks
/// whose bitset intersects with the requested bitset.  Uses
/// `Task::wake_up()` which properly enqueues the task on the run queue
/// and triggers rescheduling on the target CPU.
pub fn futex_wake_in_mm(uaddr: usize, mm: usize, flags: u32, nr_wake: i32, bitset: u32) -> i64 {
    if bitset == 0 {
        return -EINVAL as i64;
    }

    let key = FutexKey::new_user(uaddr, mm, flags);
    let bucket_idx = futex_hash(&key);
    #[cfg(feature = "dfx-futex-trace")]
    ftx_trace(b"WAKE-IN", uaddr, mm as u64, nr_wake as u64);

    let mut ret = 0i64;
    let mut prev_idx: Option<usize> = None;
    // Collect tasks to wake after releasing the bucket lock, like
    // kernel/futex/waitwake.c wake_futex() + wake_q_add(). Dynamically
    // sized: a fixed 8-entry array silently stranded every waiter past the
    // 8th (pthread_cond_broadcast) — review IPC-C3.
    //
    // NO-ALLOC-UNDER-LOCK (oh-launch round 4): the pushes below run
    // INSIDE the bucket-lock section, and a Vec growth there allocates
    // with IRQs off — the pile-up ingredient (fdk3: 3 CPUs spun 2 s+ on
    // HASH_HEADS+0x870 at 6-8 s). The reference's bucket sections never
    // allocate (wake_q is stack-preallocated; waiters embed their list
    // nodes). The walk breaks at ret >= nr_wake, so reserving nr_wake
    // slots BEFORE the lock makes the section allocation-free by
    // construction; nr_wake <= 0 callers never reach the walk.
    let mut wake_list: alloc::vec::Vec<*mut Task> =
        // CLAMP (fc1/fc2 postmortem): libc's pthread_cond_broadcast
        // passes nr_wake=INT_MAX — reserving it verbatim asked bigalloc
        // for 0x3fffffff8 bytes, the reject threw, and the
        // alloc_error_handler SIGKILLed init at 1.8 s (2/2 boots).
        // Real wakes on one bucket are single digits; broadcasts spike
        // to tens. 1024 covers every observed shape; an overflow past
        // it merely grows the Vec (the pre-fix behavior), not a die.
        alloc::vec::Vec::with_capacity((nr_wake as usize).clamp(1, 1024));

    // Hold the hash bucket lock for the entire traversal so no
    // concurrent futex_wait can insert/remove while we walk.
    let mut head = HASH_HEADS[bucket_idx].lock_irqsave();

    let mut current_idx = head.head;
    while let Some(idx) = current_idx {
        if ret >= nr_wake as i64 {
            break;
        }

        // Slot under the bucket guard — proof-checked (D-11 slice 3).
        let mut waiter_slot = WAITER_POOL[idx].lock_nested(&head.proof());
        let should_wake = match *waiter_slot {
            Some(ref waiter) => {
                waiter.key.matches(&key) && (waiter.bitset & bitset) != 0
            }
            None => break,
        };

        if should_wake {
            let woken_task = match *waiter_slot {
                Some(ref waiter) => waiter.task,
                None => break,
            };
            let next_idx = match *waiter_slot {
                Some(ref waiter) => waiter.next,
                None => break,
            };
            // 51st session — cross-mm wake-theft alarm: a PRIVATE-keyed
            // wake consuming a waiter whose key mm differs from the
            // waker's is a key collision (phys-keyed bucketing feeding a
            // shared-keyed waiter to a private waker, or worse). The
            // stolen wake strands the true owner's waiter forever — the
            // frozen-mutex wedge shape. Rate-limited to 32 prints.
            if flags & FLAGS_SHARED == 0 && !woken_task.is_null() {
                let waiter_mm = match *waiter_slot {
                    Some(ref waiter) => waiter.key.mm,
                    None => 0,
                };
                if waiter_mm != 0 && waiter_mm != mm {
                    static THEFT_N: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    let tn = THEFT_N
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if tn < 32 {
                        // Read-only pid of a waiter still linked in this
                        // bucket under our lock (INV-SCE-2).
                        // HOTPATH-PRINT: budget-gated hunt diagnostic (first-N counter above).
                        crate::pr_warn!(
                            "FUTEX-WAKE-THEFT waker mm={:#x} consumed waiter mm={:#x} uaddr={:#x} waiter tid {}",
                            mm,
                            waiter_mm,
                            uaddr,
                            crate::sched::edges::task_shared(woken_task).pid(),
                        );
                    }
                }
            }

            // Mark woken so futex_wait knows it was explicitly woken.
            if let Some(ref mut w) = *waiter_slot {
                w.woken = true;
            }
            drop(waiter_slot);

            // Unlink from chain (62nd: maintain the FIFO tail — the
            // removed node was the tail iff its next is None).
            if prev_idx.is_none() {
                head.head = next_idx;
                if next_idx.is_none() {
                    head.tail = None;
                }
            } else if let Some(prev) = prev_idx {
                let mut prev_slot = WAITER_POOL[prev].lock_nested(&head.proof());
                if let Some(ref mut pw) = *prev_slot {
                    pw.next = next_idx;
                }
                if next_idx.is_none() {
                    head.tail = prev_idx;
                }
            }

            // Do NOT free the waiter slot here: the sleeping task still
            // inspects it after waking and frees it itself (review IPC-H4).
            // Defer wakeup — collect task pointer, wake after dropping lock.
            if !woken_task.is_null() {
                wake_list.push(woken_task);
            }

            ret += 1;
            current_idx = next_idx;
        } else {
            prev_idx = Some(idx);
            current_idx = match *waiter_slot {
                Some(ref waiter) => waiter.next,
                None => break,
            };
        }
    }

        // R12-2: wake WHILE STILL HOLDING the bucket lock — same reasoning as
        // WaitQueueHead::wake_up (R12-1): the waiter is still linked here, so
        // it cannot have passed its unlink-under-this-lock and exited. Bucket
        // -> GRQ order is safe (no GRQ-held path takes a futex bucket). The
        // old drop-then-wake window was the deferred-wake UAF.
        //
        // C8 wake-ordering invariant (waker side): for every waiter above,
        // (1) the task pointer was extracted from its entry under the slot
        // lock, (2) the `woken` flag was set to true (the slot spinlock's
        // Release store publishes it), and only then (3) Task::wake_up is
        // invoked — in that order. Reordering loses wakeups: the moment
        // wake_up runs, the sleeper is schedulable; a woken sleeper that
        // polls `woken` BEFORE the flag store returns from schedule(),
        // reads false, classifies the wake as spurious, re-checks *uaddr
        // and goes back to sleep — the later `woken = true` is a plain
        // store that schedules no one, and with no second FUTEX_WAKE the
        // waiter sleeps forever despite having been woken once.
        let woken_n = wake_list.len();
    for task in wake_list {
        if !task.is_null() {
            // R12-2 wake-under-bucket, now compile-checked: the proof
            // minted by the bucket guard is what the nested GRQ acquire
            // requires (INV-LOCK-5 forward; D-11).
            Task::wake_up_in_futex_bucket(task, &head.proof());
        }
    }
    drop(head);

    #[cfg(feature = "dfx-futex-trace")]
    ftx_trace(b"WAKE-OUT", uaddr, ret as u64, woken_n as u64);

    // b133 hunt (rux:syscalltrace (retired dfx=syscalltrace)): OH's samgr/SA threads park forever in
    // PRIVATE futex_wait inside musl's ld.so malloc locks — 120s+ binder
    // stalls queue the whole display chain behind them. Wake/wait protocol
    // is documented-solid, so the prime suspect is a KEY MISMATCH: a
    // waiter linked under a different (uaddr, mm) than this waker
    // computes. When a wake wanted more waiters than it found, scan every
    // bucket for same-uaddr entries whose key does NOT match, and report
    // both identities. Gated + rate-limited: the scan walks all buckets,
    // and uncontended FUTEX_WAKEs (every pthread_mutex_unlock) must not
    // pay for it.
    if ret < nr_wake as i64
        && crate::trace::EVENT_FUTEX_MISS.armed()
    {
        static MISS_REPORTS: core::sync::atomic::AtomicU32 =
            core::sync::atomic::AtomicU32::new(0);
        let mut waker_pid = 0u32;
        if let Some(t) = crate::sched::current() {
            // SAFETY: sched::current() yields the current task for the
            // duration of this syscall.
            waker_pid = crate::sched::edges::task_shared(t).pid();
        }
        for (bi, b) in HASH_HEADS.iter().enumerate() {
            let mut h = b.lock_irqsave();
            let mut idx = h.head;
            while let Some(i) = idx {
                // SAFETY: the slot index came from a chain link under the
                // bucket lock; slots are freed only under both locks.
                let (task, next, mismatch, w_phys) = {
                    let slot = WAITER_POOL[i].lock_irqsave();
                    match *slot {
                        Some(ref w) => {
                            let mismatch = w.key.uaddr == uaddr
                                && (!w.key.matches(&key) || (w.bitset & bitset) == 0);
                            (w.task, w.next, mismatch, w.key.phys)
                        }
                        None => (core::ptr::null_mut(), None, false, 0),
                    }
                };
                if mismatch {
                    let n = MISS_REPORTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n < 32 {
                        let mut wcomm = [0u8; 16];
                        if !task.is_null() {
                            // SAFETY: the task is linked in the bucket; it
                            // cannot be freed while we hold the lock.
                            let c = crate::sched::edges::task_shared(task).comm();
                            wcomm.copy_from_slice(c);
                        }
                        let name = core::str::from_utf8(
                            &wcomm[..wcomm.iter().position(|&c| c == 0).unwrap_or(16)],
                        )
                        .unwrap_or("?");
                        let wmm = {
                            // SAFETY: diagnostic identity read.
                            task_futex_mm_id(task)
                        };
                        // FWK (futex-lostwake lane): phys on BOTH sides — a
                        // COW frame swap between the waiter's park and this
                        // wake shows waiter-phys != waker-phys with the same
                        // uaddr: the phys-keyed bucket moved and the wake
                        // scanned the waker's bucket only.
                        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                        crate::pr_warn!(
                            "futex-wake-miss: uaddr={:#x} waker pid {} key(mm={:#x},shared={},phys={:#x}) found waiter pid-key mm={:#x} phys={:#x} bucket {} waiter-comm {}",
                            uaddr,
                            waker_pid,
                            mm,
                            flags & FLAGS_SHARED != 0,
                            key.phys,
                            wmm,
                            w_phys,
                            bi,
                            name
                        );
                        // dfx-migrate: the hit also records into the
                        // unified framework (rux:futex_miss carries the
                        // two mm identities — the lost-wake signature).
                        crate::trace::trace_futex_miss(uaddr as u64, mm as u64, wmm as u64, 1);
                    }
                }
                idx = next;
            }
            drop(h);
        }
    }

    ret
}

/// Wait for a futex
///
/// Checks `*uaddr` under the hash bucket lock.  If it still equals `val`,
/// inserts a waiter into the chain, sets state to INTERRUPTIBLE (still under
/// the lock), then drops the lock and schedules.  The "insert + set state
/// under lock" ordering prevents the lost-wakeup race: by the time
/// futex_wake sees the waiter, the task is already in INTERRUPTIBLE state
/// so `Task::wake_up()` (which checks `is_sleeping()`) can succeed.
pub fn futex_wait(uaddr: usize, flags: u32, val: u32, bitset: u32) -> i64 {
    futex_wait_timeout(uaddr, flags, val, bitset, None)
}

/// FUTEX_WAIT with an optional jiffies deadline (see do_futex).
pub fn futex_wait_timeout(uaddr: usize, flags: u32, val: u32, bitset: u32, deadline: Option<u64>) -> i64 {
    // The reference's __might_sleep at the park boundary: a futex wait
    // parks the task — a nonzero preempt count here means the caller
    // holds a raw-lock bracket ACROSS the park (sleep-in-atomic), which
    // migrates the bracket's release to another cpu on wake (the
    // count-split producer family). might_sleep_check is the reference
    // might_sleep's hunting-phase twin.
    crate::interrupt::preempt::might_sleep_check("futex-wait-park");
    if bitset == 0 {
        return -EINVAL as i64;
    }

    let uaddr_ptr = uaddr as *const AtomicU32;
    if uaddr_ptr.is_null() {
        return -EINVAL as i64;
    }

    let current = match crate::sched::current() {
        Some(t) => t,
        None => return -EFAULT as i64,
    };
    // SAFETY: current is the current task's raw pointer from sched::current(),
    // valid for the duration of this syscall.
    let mm = task_futex_mm_id(current);

    let key = FutexKey::new_user(uaddr, mm, flags);
    let bucket_idx = futex_hash(&key);

    // Linux futex_wait semantics: success (0) is returned ONLY when
    // FUTEX_WAKE (or a requeue) explicitly woke us. A spurious wakeup
    // (blocked-signal wake, timer noise) must RE-CHECK the value and go
    // back to sleep — returning 0 here let LTP's checkpoint handshake
    // (sighold02: child holds all signals, parent kills 60 of them, then
    // FUTEX_WAKEs) complete the wait early: the parent's wake found no
    // waiter and TBROK'd with ETIMEDOUT.
    loop {
        // Lock the hash bucket.  All subsequent operations (value check,
        // waiter insertion, state change) happen under this lock.
        let mut head = HASH_HEADS[bucket_idx].lock_irqsave();

        // Re-check value under lock (prevents lost wakeup).
        // SAFETY: get_user goes through the exception-table copy path; an
        // unmapped user address yields EFAULT instead of a kernel page fault.
        let uval = match crate::sync::edges::word_read(uaddr_ptr as usize) {
            Some(v) => v,
            None => return -EFAULT as i64,
        };
        #[cfg(feature = "dfx-futex-trace")]
        ftx_trace(b"WAIT-VAL", uaddr, uval as u64, val as u64);
        if uval != val {
            return -EAGAIN as i64;
        }

        // Deadline already passed while we were re-checking?
        // 63rd: deadlines are absolute monotonic ns now (was: jiffies).
        if let Some(dl) = deadline {
            if crate::drivers::timer::monotonic_ns_since_boot() >= dl {
                return -ETIMEDOUT as i64;
            }
        }

        // Allocate waiter slot.
        //
        // F12: a full pool must NEVER fail the wait with ENOMEM. Linux
        // parks futex waiters on a futex_q living on the CALLER'S KERNEL
        // STACK (futex_wait_queue), so a futex wait cannot fail for
        // capacity reasons, and userspace relies on that: musl's join /
        // __timedwait loops only exit on ETIMEDOUT/EINVAL and blindly
        // re-issue FUTEX_WAIT on any other error. With ENOMEM here,
        // pth_str02's 1000-thread join chain live-locked — every joiner
        // spinning lock-acquire → full-pool scan → ENOMEM, starving the
        // exit-path wakes that would have freed slots. Instead: drop the
        // bucket lock, back off one jiffy, and retry the whole sequence
        // (value re-check included). Slots free as wakes progress; the
        // exit path (ctid wake) never needs a slot, so forward progress
        // is guaranteed.
        let waiter_idx = match alloc_waiter() {
            Some(idx) => idx,
            None => {
                drop(head);
                pool_full_backoff();
                continue;
            }
        };

        // Initialize and insert waiter into hash chain (fill the placeholder
        // reserved by alloc_waiter in place). 62nd: TAIL append — FIFO
        // waiter order, reference plist parity (see FutexChain). The
        // OLDEST waiter must receive the first wake of every burst; the
        // head-insert (LIFO) starved the long-parked M2 holder behind
        // the samgr workers' transient re-parkers (ohw27/28).
        {
            let mut slot = WAITER_POOL[waiter_idx].lock_irqsave();
            if let Some(ref mut w) = *slot {
                w.key = key;
                w.task = current;
                w.bitset = bitset;
                w.woken = false;
                w.park_j = crate::drivers::timer::get_jiffies();
                w.bucket = bucket_idx;
                w.next = None;
            }
        }

        // Append at the chain tail.
        match head.tail {
            Some(t) => {
                let mut tslot = WAITER_POOL[t].lock_nested(&head.proof());
                if let Some(ref mut tw) = *tslot {
                    tw.next = Some(waiter_idx);
                }
                head.tail = Some(waiter_idx);
            }
            None => {
                head.head = Some(waiter_idx);
                head.tail = Some(waiter_idx);
            }
        }

        // Residency flag (see Task::futex_wait_enqueued): linked into the
        // chain here, cleared by every unlink/free path — do_exit's
        // futex_cleanup gates its 512-bucket scan on it. We still hold the
        // bucket lock; the flag is only read by this task's own exit path,
        // so a plain store suffices.
        crate::sched::edges::task_shared(current).futex_wait_enqueued.store(true, core::sync::atomic::Ordering::Release);

        // C8 wake-ordering invariant (sleeper side): in order — (1) our
        // waiter entry (task pointer, the flag the waker polls) is linked
        // into the bucket chain, (2) the task state is stored as
        // INTERRUPTIBLE with Release, both strictly BEFORE (3) the bucket
        // lock is dropped and schedule() runs. The waker (futex_wake /
        // futex_requeue) takes the same lock, so it can never observe the
        // entry without also observing the sleeping state — Task::wake_up
        // drops every wake of a non-sleeping task. Reordering loses
        // wakeups: linked-but-RUNNING lets the waker consume the wake
        // (entry marked woken, task never enqueued), and our later state
        // store + schedule() then sleep forever; symmetrically, the
        // post-schedule `woken` poll below must come AFTER the waker's
        // flag store, which the waker guarantees by setting `woken`
        // before it invokes Task::wake_up (see futex_wake_in_mm).
        //
        // Set task state to INTERRUPTIBLE while still holding the hash lock.
        // This guarantees that any futex_wake that sees the waiter in the chain
        // will also see the task in INTERRUPTIBLE state, preventing the
        // lost-wakeup race.
        // SAFETY: current is the current task, valid for the duration of this
        // function.  We hold the hash bucket lock so futex_wake will see the
        // state transition before checking is_sleeping().
        {
            // INV-SCE-2: current is the parking task itself; the bucket
            // lock holds the chain stable (see the comment above).
            let current_t = crate::sched::edges::task_shared(current);
            current_t.set_state(TaskState::new(TaskState::INTERRUPTIBLE));
        }

        // Release the hash bucket lock.  The Release semantics ensure that the
        // waiter entry (chain + INTERRUPTIBLE state) is visible to other
        // CPUs before they can observe the lock is free.
        drop(head);

        // Schedule — yields the CPU.  The task will be re-enqueued by
        // Task::wake_up() when futex_wake (or a signal) wakes it.  Arm a
        // wakeup timer when a deadline is set: nothing else would wake a
        // futex that is never signaled (pthread_cond_timedwait would hang).
        crate::arch::cpu::restore_irq(true);
        // 63rd: HIGH-RESOLUTION wake at the precise ns deadline — the
        // jiffy-grid arm fired every sub-10 ms FFRT timed wait at the
        // next 10 ms tick (reference hrtimer parity; same discipline as
        // nanosleep/sigtimedwait). The jiffy value is wheel bookkeeping
        // only (jiffies_covering_deadline ceils so the wheel entry never
        // precedes the hres expiry); drop(wake) below deletes the timer
        // after schedule() returns.
        let wake = deadline.map(|dl| {
            let id = crate::timer::add_timer_wakeup_hres(
                crate::syscall::misc::jiffies_covering_deadline(dl),
                crate::syscall::misc::deadline_ns_to_hres_ticks(dl),
                crate::sched::get_current_pid(),
            );
            crate::drivers::timer::rearm_for_hres();
            id
        });
        // R32 (NEW-3): if a deadline was requested but the timer pool is
        // exhausted (arm → 0), schedule() below would sleep
        // FOREVER — nothing else wakes an un-signaled futex, so the timed
        // wait degenerated into an untimed hang. Unlink and fail instead.
        if deadline.is_some() && wake == Some(0) {
            remove_waiter(bucket_idx, waiter_idx);
            return -ENOMEM as i64;
        }
        crate::sched::schedule();
        if let Some(id) = wake {
            if id != 0 {
                crate::timer::del_timer(id);
            }
        }
        #[cfg(feature = "dfx-futex-trace")]
        ftx_trace(b"WAIT-RET", uaddr, val as u64, 0);

        // The waiter's bucket may have changed while we slept (FUTEX_REQUEUE
        // moved us to uaddr2's bucket). Re-read it from the slot so the
        // removal below hits the right chain.
        let live_bucket = {
            let slot = WAITER_POOL[waiter_idx].lock_irqsave();
            slot.as_ref().map(|w| w.bucket).unwrap_or(bucket_idx)
        };

        // Check for signal interruption (EINTR). Ownership guard: only act on
        // the slot if it still belongs to us (task pointer matches).
        {
            let slot = WAITER_POOL[waiter_idx].lock_irqsave();
            let mine = slot.as_ref().map(|w| w.task == current).unwrap_or(false);
            drop(slot);
            if !mine {
                // Slot was recycled underneath us (should not happen now that
                // the waker never frees slots, but stay defensive).
                return 0;
            }
            if crate::signal::signal_pending() {
                let woken = {
                    let slot = WAITER_POOL[waiter_idx].lock_irqsave();
                    slot.as_ref().map(|w| w.woken).unwrap_or(false)
                };
                if !woken {
                    remove_waiter(live_bucket, waiter_idx);
                    return -crate::errno::constants::EINTR as i64;
                }
            }
        }

        // After waking up, check if we were explicitly woken. The waiter owns
        // its slot: unlink paths that did not wake us leave it in the chain
        // (remove), the waker unlinked it already (just free the slot).
        let mut was_spurious = false;
        {
            let mut slot = WAITER_POOL[waiter_idx].lock_irqsave();
            let mine = slot.as_ref().map(|w| w.task == current).unwrap_or(false);
            if mine {
                let was_woken = slot.as_ref().map(|w| w.woken).unwrap_or(false);
                if !was_woken {
                    // Not explicitly woken (spurious wakeup or the timeout
                    // timer): still in the chain.
                    drop(slot);
                    remove_waiter(live_bucket, waiter_idx);
                    // Timeout semantics (review 2R.9): if we were not woken and
                    // the deadline has passed, this is a genuine ETIMEDOUT —
                    // returning success here broke every timed waiter.
                    // 63rd: absolute monotonic-ns deadlines.
                    if let Some(dl) = deadline {
                        if crate::drivers::timer::monotonic_ns_since_boot() >= dl {
                            return -ETIMEDOUT as i64;
                        }
                    }
                    // Spurious: loop — re-check the value and sleep again.
                    was_spurious = true;
                } else {
                    // Woken: the waker unlinked us from the chain and left the
                    // slot for us to free.
                    *slot = None;
                    // sc58: occupancy counter (paired with alloc_waiter).
                    FUX_POOL_USED.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
                    // Residency flag (see Task::futex_wait_enqueued): the
                    // waker's unlink left the flag set for us to clear here.
                    crate::sched::edges::task_shared(current).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
                }
            }
        }
        if !was_spurious {
            return 0;
        }
        // else: continue the loop (Linux futex_wait re-sleeps).
    }
}

/// Remove waiter from hash chain.
///
/// Reference parity (kernel/futex/core.c futex_unqueue): the caller read
/// `w.bucket` WITHOUT any bucket lock, and FUTEX_REQUEUE can relink a
/// sleeping waiter into a different bucket's chain between that read and
/// the lock acquisition here. Re-read the waiter's CURRENT bucket under
/// the acquired bucket lock and retry with the fresh one. The invariant
/// exploited: `w.bucket` names the chain that contains the node, the
/// requeue updates both under BOTH bucket locks, and once we hold the
/// lock named by a fresh read, no requeue can move the node before we
/// unlink it (it would need the lock we hold).
///
/// Without this, a remove that raced a requeue walked the STALE chain,
/// found nothing, and silently returned — leaving the waiter linked in
/// the NEW chain while its task returned to userspace. The stale entry
/// then ate later FUTEX_WAKEs on the requeue target (the missed-wakeup
/// shape the FFRT mutex-word park census flagged): the wake's budget was
/// consumed unlinking a ghost whose task was long gone.
fn remove_waiter(bucket_idx: usize, target_idx: usize) {
    let mut b = bucket_idx;
    loop {
        let mut head = HASH_HEADS[b].lock_irqsave();

        // Revalidate under the bucket lock (futex_unqueue's lock_ptr
        // recheck-retry). Slot lock serializes against requeue's relink
        // writes to the same fields.
        let live = {
            let slot = WAITER_POOL[target_idx].lock_irqsave();
            match *slot {
                Some(ref w) if !w.task.is_null() => w.bucket,
                // Slot already freed or recycled underneath us: nothing
                // to remove (reference: q->lock_ptr == NULL case).
                _ => return,
            }
        };
        if live != b {
            drop(head);
            b = live;
            continue;
        }

        if head.head == Some(target_idx) {
            let next = {
                let slot = WAITER_POOL[target_idx].lock_irqsave();
                let n = slot.as_ref().and_then(|w| w.next);
                // Residency flag: this unlink takes the waiter out of every
                // chain (see Task::futex_wait_enqueued).
                if let Some(w) = slot.as_ref() {
                    if !w.task.is_null() {
                        crate::sched::edges::task_shared(w.task).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
                    }
                }
                n
            };
            head.head = next;
            if next.is_none() {
                // the removed head was also the tail
                head.tail = None;
            }
            free_waiter(target_idx);
            return;
        }

        let mut current_idx = head.head;
        let mut found = false;
        while let Some(idx) = current_idx {
            let next = {
                let slot = WAITER_POOL[idx].lock_irqsave();
                slot.as_ref().and_then(|w| w.next)
            };

            if next == Some(target_idx) {
                let target_next = {
                    let target_slot = WAITER_POOL[target_idx].lock_irqsave();
                    let n = target_slot.as_ref().and_then(|w| w.next);
                    if let Some(w) = target_slot.as_ref() {
                        if !w.task.is_null() {
                            crate::sched::edges::task_shared(w.task).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
                        }
                    }
                    n
                };
                {
                    let mut slot = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot {
                        w.next = target_next;
                    }
                }
                if target_next.is_none() {
                    // the removed node was the tail: prev becomes the tail
                    head.tail = Some(idx);
                }
                free_waiter(target_idx);
                found = true;
                break;
            }

            current_idx = next;
        }
        if !found {
            // Unreachable while the invariants hold (we held the bucket
            // the waiter itself says it is linked into): surface it
            // rather than silently leaking the slot, but do not spin.
            // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
            crate::pr_warn!(
                "futex-remove-miss: slot {} bucket {} not in chain",
                target_idx,
                b
            );
        }
        return;
    }
}

/// Clean up all futex waiters for a given task.
///
/// Called from `do_exit` so that no dangling waiter entries remain in
/// the hash chains after the task is freed.  Wakes the task (so it can
/// continue exiting) and frees all its waiter slots.
pub fn futex_cleanup(task: *mut Task) {
    if task.is_null() {
        return;
    }

    // Fast path (perf-mm lane, 2026-10-31): the residency flag is clear
    // unless this task died with a waiter entry still linked (kill raced
    // the sleeper-side unlink). The common exit — never parked on a
    // futex, or the wait returned and unlinked itself — skips the whole
    // 512-bucket scan (one lock_irqsave pair per bucket per exit, the
    // dominant cost of the exit "rest" block: measured ~50-80us of the
    // ~90us block under TCG).
    // SAFETY: do_exit calls this in the task's own context; no other CPU
    // stores the flag for this task concurrently.
    if !crate::sched::edges::task_shared(task).futex_wait_enqueued.load(core::sync::atomic::Ordering::Acquire) {
        return;
    }

    for bucket_idx in 0..HASH_SIZE {
        let mut head = HASH_HEADS[bucket_idx].lock_irqsave();
        let mut prev_idx: Option<usize> = None;
        let mut current_idx = head.head;

        while let Some(idx) = current_idx {
            // Match on the task POINTER (unique per waiter). The old pid
            // match broke once threads shared a tgid side of the key.
            let remove = {
                let slot = WAITER_POOL[idx].lock_irqsave();
                slot.as_ref().map_or(false, |w| w.task == task)
            };

            if remove {
                // Unlink from chain.
                let next = {
                    let slot = WAITER_POOL[idx].lock_irqsave();
                    slot.as_ref().and_then(|w| w.next)
                };
                if prev_idx.is_none() {
                    head.head = next;
                    if next.is_none() {
                        head.tail = None;
                    }
                } else if let Some(prev) = prev_idx {
                    let mut prev_slot = WAITER_POOL[prev].lock_irqsave();
                    if let Some(ref mut pw) = *prev_slot {
                        pw.next = next;
                    }
                    if next.is_none() {
                        head.tail = prev_idx;
                    }
                }
                free_waiter(idx);
                current_idx = next;
            } else {
                prev_idx = Some(idx);
                current_idx = {
                    let slot = WAITER_POOL[idx].lock_irqsave();
                    slot.as_ref().and_then(|w| w.next)
                };
            }
        }
        // Release bucket lock here (end of iteration — `head` dropped on next loop or at end).
        drop(head);
    }

    // Wake the task so it can continue the exit path — done outside all bucket locks.
    // C8: no `woken` flag is needed here (unlike futex_wake) because the
    // target never re-sleeps: do_exit calls this after the task's last
    // schedule(), so there is no sleeper-side poll that a reordered wake
    // could strand.
    // Residency flag: the scan above removed every chained entry of this
    // task — the flag is now false for good (this is the task's own exit
    // context; no new wait can start).
    // SAFETY: same context argument as the load above.
    crate::sched::edges::task_shared(task).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
    Task::wake_up(task);
}

/// ENOMEM
const ENOMEM: i32 = 12;

/// FUTEX_WAIT_BITSET implementation
pub fn futex_wait_bitset(uaddr: usize, flags: u32, val: u32, _timeout: u64, bitset: u32, deadline: Option<u64>) -> i64 {
    futex_wait_timeout(uaddr, flags, val, bitset, deadline)
}

/// Parse the futex ABI `struct timespec *timeout` (raw user pointer) into a
/// jiffies deadline.
///
/// - `Ok(None)`: NULL timeout — wait forever.
/// - `Ok(Some(dl))`: parsed deadline.
/// - `Err(EFAULT)`: non-NULL but unreadable / invalid timespec. Linux
///   returns EFAULT instead of silently waiting forever.
///
/// `absolute`: FUTEX_WAIT_BITSET (and FUTEX_WAIT|FUTEX_CLOCK_REALTIME) pass
/// an absolute timespec; CLOCK_REALTIME here counts from boot (CLINT cycles
/// / TIMER_CLOCK_FREQ_HZ) and so does jiffies, so the conversion needs no
/// offset. Plain FUTEX_WAIT passes a relative duration (round 6 MED: was
/// always relative, so every pthread_cond_timedwait fired instantly or
/// never).
/// Parse a futex timeout into an ABSOLUTE monotonic-ns deadline.
///
/// 63rd session (strand-wall/wedge hunt): the old conversion quantized
/// every timed futex wait onto the jiffy grid (HZ=100 → 10 ms) —
/// `(nsec*HZ)/1e9` TRUNCATED and a `.max(1)` floor made every sub-10 ms
/// FFRT timed wait (SerialQueue::Pull's cond_.wait_for(delay),
/// musl cv timeouts) fire at exactly the next 10 ms tick, and waits of
/// 10-20 ms could fire a full grid step EARLY. The reference arms
/// futex timeouts on hrtimers (ns resolution, never early); musl in
/// the OH image parks cv waiters via plain relative FUTEX_WAIT (op
 /// 0x80 in every FUX-STUCK row), so this path carries EVERY timed
/// pthread synchronization edge. Timed waits now convert exactly:
/// relative = now_ns + spec_ns (ns-exact, never early); WAIT_BITSET
/// keeps Linux's CLOCK_MONOTONIC-absolute default (the value is
/// boot-relative ns — same timebase as monotonic_ns_since_boot), and
/// FUTEX_CLOCK_REALTIME absolute values are rebased through the wall
/// epoch offset (the old jiffy arithmetic compared 1970-epoch seconds
/// against boot jiffies — a 2026-epoch deadline read as ~365 days of
/// monotonic wait and never expired; the ohw30 census caught exactly
/// that shape, fto=31535994s).
pub fn futex_parse_timeout_ns(
    timeout_ptr: u64,
    absolute: bool,
    clock_realtime: bool,
) -> Result<Option<u64>, i32> {
    if timeout_ptr == 0 {
        return Ok(None);
    }
    if !crate::arch::uaccess::access_ok(timeout_ptr as usize, 16) {
        return Err(EFAULT);
    }
    let mut buf = [0u8; 16];
    // SAFETY: access_ok-validated user pointer; exception-table copy.
    let uncopied =
        crate::sync::edges::copy_from_user_bytes(buf.as_mut_ptr(), timeout_ptr as usize, 16);
    if uncopied > 0 {
        return Err(EFAULT);
    }
    let sec = i64::from_le_bytes(buf[0..8].try_into().unwrap());
    let nsec = i64::from_le_bytes(buf[8..16].try_into().unwrap());
    if sec < 0 || nsec < 0 || nsec >= 1_000_000_000 {
        return Err(EINVAL);
    }
    let spec_ns = (sec as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add(nsec as u64);
    if !absolute {
        // Relative (FUTEX_WAIT, futex(2) WAIT): Linux futex_init_timeout
        // adds ktime_get() regardless of FUTEX_CLOCK_REALTIME.
        return Ok(Some(
            crate::drivers::timer::monotonic_ns_since_boot().saturating_add(spec_ns),
        ));
    }
    if clock_realtime {
        // WAIT_BITSET + FUTEX_CLOCK_REALTIME: absolute against the
        // realtime clock — rebase onto the monotonic timebase the wake
        // timers use. A deadline already in the past saturates to 0 and
        // expires on the next check (Linux returns ETIMEDOUT promptly).
        let wall = crate::timer::wall_epoch_offset_ns() as u128;
        let spec = spec_ns as u128;
        Ok(Some(spec.saturating_sub(wall) as u64))
    } else {
        // WAIT_BITSET default: absolute CLOCK_MONOTONIC — the timespec
        // is already boot-relative ns.
        Ok(Some(spec_ns))
    }
}

/// FUTEX_WAKE_BITSET implementation
pub fn futex_wake_bitset(uaddr: usize, flags: u32, nr_wake: i32, bitset: u32) -> i64 {
    futex_wake(uaddr, flags, nr_wake, bitset)
}

/// Convert FUTEX opcode to internal flags
pub fn futex_to_flags(op: u32) -> u32 {
    let mut flags = 0u32;

    if (op & FUTEX_PRIVATE_FLAG as u32) == 0 {
        flags |= FLAGS_SHARED;
    }

    if (op & FUTEX_CLOCK_REALTIME as u32) != 0 {
        flags |= FLAGS_CLOCKRT;
    }

    flags
}

/// FUTEX_REQUEUE / FUTEX_CMP_REQUEUE implementation.
///
/// Reference shape (kernel/futex/requeue.c futex_requeue, non-PI path):
/// - the cmpval check reads `*uaddr` UNDER the bucket lock(s), so the
///   "generation unchanged" verdict is atomic with the chain migration
///   (EAGAIN is decided while holding the same locks the waiters queue
///   under — our futex_wait also re-checks the value under its bucket
///   lock, which is what makes the pair airtight);
/// - the scan wakes up to `nr_wake` matched waiters (unlink + flag under
///   the locks) and requeues up to `nr_requeue` more by unlinking them
///   from uaddr's chain and linking them into uaddr2's chain, all under
///   BOTH bucket locks — a requeued waiter is never observable in limbo;
/// - requeued waiters are appended at the TAIL of the destination chain
///   (reference requeue_futex's plist_add: FIFO within the priority
///   class — a requeued waiter must not overtake waiters already queued
///   on uaddr2);
/// - woken tasks are woken while the bucket guards are still held
///   (R12-2, same invariant as futex_wake_in_mm: the deferred
///   wake-after-unlock used to leave a UAF window where a signal-roused
///   waiter returned, exited and was swept before Task::wake_up ran).
///
/// Returns the total number of waiters woken + requeued, or a negative errno.
pub fn futex_requeue(
    uaddr: usize,
    flags: u32,
    nr_wake: i32,
    nr_requeue: i32,
    uaddr2: usize,
    cmpval: u32,
    is_cmp: bool,
) -> i64 {
    let mm = current_futex_mm_id();

    let key1 = FutexKey::new_user(uaddr, mm, flags);

    // Degenerate shapes (dispatch already rejects uaddr2 == 0, but this
    // fn is reachable from other callers): same key or nothing to requeue
    // still runs the cmpval check under the bucket lock first — the
    // reference does not shortcut to futex_wake, so CMP_REQUEUE with a
    // stale value must fail with EAGAIN instead of waking.
    if uaddr2 == 0 || uaddr2 == uaddr || nr_requeue <= 0 {
        let mut head1 = HASH_HEADS[futex_hash(&key1)].lock_irqsave();
        if is_cmp {
            // SAFETY: exception-table protected read; unmapped → EFAULT.
            match crate::sync::edges::word_read(uaddr) {
                Some(uval) if uval == cmpval => {}
                Some(_) => return -EAGAIN as i64,
                None => return -EFAULT as i64,
            }
        }
        drop(head1);
        return futex_wake(uaddr, flags, nr_wake, FUTEX_BITSET_MATCH_ANY);
    }

    let key2 = FutexKey::new_user(uaddr2, mm, flags);
    let bucket1 = futex_hash(&key1);
    let bucket2 = futex_hash(&key2);

    let mut ret = 0i64;
    let mut woken = 0i32;
    let mut requeued = 0i32;

    // Collect tasks to wake. Dynamically sized: fixed 8/32-entry arrays
    // silently stranded waiters past their capacity (pthread_cond_broadcast)
    // — review IPC-C3/M7.
    //
    // NO-ALLOC-UNDER-LOCK (oh-launch round 4): pushes run inside the
    // (double) bucket-lock sections and are bounded by the walk's
    // woken < nr_wake break — reserve that capacity BEFORE the locks so
    // the sections never allocate (the reference's wake_q discipline;
    // see futex_wake_in_mm's note for the pile-up this closes).
    let mut wake_list: alloc::vec::Vec<*mut Task> =
        // CLAMP (fc1/fc2 postmortem): libc's pthread_cond_broadcast
        // passes nr_wake=INT_MAX — reserving it verbatim asked bigalloc
        // for 0x3fffffff8 bytes, the reject threw, and the
        // alloc_error_handler SIGKILLed init at 1.8 s (2/2 boots).
        // Real wakes on one bucket are single digits; broadcasts spike
        // to tens. 1024 covers every observed shape; an overflow past
        // it merely grows the Vec (the pre-fix behavior), not a die.
        alloc::vec::Vec::with_capacity((nr_wake as usize).clamp(1, 1024));

    // Lock both buckets to prevent requeued entries from being in limbo.
    // Use index ordering (lower first) to avoid ABBA deadlock — same
    // ordering as the reference's double_lock_hb on bucket address.
    if bucket1 == bucket2 {
        // Same bucket — lock once (reference double_lock_hb takes hb1 only
        // when hb1 == hb2).
        let mut head1 = HASH_HEADS[bucket1].lock_irqsave();

        // CMP_REQUEUE: verify *uaddr == cmpval UNDER the bucket lock
        // (reference futex_get_value_locked + EAGAIN at out_unlock).
        if is_cmp {
            // SAFETY: exception-table protected read; unmapped → EFAULT.
            match crate::sync::edges::word_read(uaddr) {
                Some(uval) if uval == cmpval => {}
                Some(_) => return -EAGAIN as i64,
                None => return -EFAULT as i64,
            }
        }

        let mut prev: Option<usize> = None;
        let mut cur = head1.head;

        while let Some(idx) = cur {
            let (matches, next) = {
                let slot = WAITER_POOL[idx].lock_irqsave();
                match *slot {
                    Some(ref w) => (w.key.matches(&key1), w.next),
                    None => break,
                }
            };

            if !matches {
                prev = Some(idx);
                cur = next;
                continue;
            }

            if woken < nr_wake {
                let task = {
                    let slot = WAITER_POOL[idx].lock_irqsave();
                    slot.as_ref().map(|w| w.task).unwrap_or(core::ptr::null_mut())
                };
                if prev.is_none() {
                    head1.head = next;
                    if next.is_none() {
                        head1.tail = None;
                    }
                } else if let Some(p) = prev {
                    let mut ps = WAITER_POOL[p].lock_irqsave();
                    if let Some(ref mut pw) = *ps { pw.next = next; }
                    if next.is_none() {
                        head1.tail = prev;
                    }
                }
                {
                    let mut slot = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot { w.woken = true; }
                }
                // The woken waiter frees its own slot (see futex_wait).

                if !task.is_null() {
                    wake_list.push(task);
                }
                woken += 1;
                ret += 1;
                cur = next;
            } else if requeued < nr_requeue {
                // Same bucket: the reference's requeue_futex only updates
                // the key when hb1 == hb2 — the node keeps its position.
                {
                    let mut slot = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot {
                        w.key = key2;
                        w.bucket = bucket2;
                    }
                }
                requeued += 1;
                ret += 1;
                prev = Some(idx);
                cur = next;
            } else {
                break;
            }
        }

        // R12-2: wake while the bucket guard is still held — the
        // flag-then-wake order (C8) is unchanged, but the Task deref is
        // bounded by the guard exactly like futex_wake_in_mm. A
        // signal-roused waiter that returned early cannot complete
        // do_exit past futex_cleanup's acquire of this bucket before the
        // wake below finishes; the pid revalidation stays as defense in
        // depth for the residency-fastpath residue.
        for task in &wake_list {
            if !task.is_null() {
                let pid = crate::sched::edges::task_shared(*task).pid();
                let fresh = crate::process::pid_hash::pid_hash_lookup(pid);
                if fresh == *task {
                    Task::wake_up_in_futex_bucket(*task, &head1.proof());
                }
            }
        }
        drop(head1);
    } else {
        // Different buckets — lock both with deadlock-avoidance ordering.
        let (lo, hi) = if bucket1 < bucket2 {
            (bucket1, bucket2)
        } else {
            (bucket2, bucket1)
        };

        let mut guard_lo = HASH_HEADS[lo].lock_irqsave();
        let mut guard_hi = HASH_HEADS[hi].lock_irqsave();

        // Get references to the actual heads we need.
        let (head1_ref, head2_ref) = if bucket1 < bucket2 {
            (&mut *guard_lo, &mut *guard_hi)
        } else {
            (&mut *guard_hi, &mut *guard_lo)
        };

        // CMP_REQUEUE: verify *uaddr == cmpval UNDER both bucket locks
        // (reference futex_get_value_locked inside the double_lock_hb
        // region). Our get_user goes through the exception table, so the
        // in-lock read cannot sleep-block on an unmapped word: it returns
        // None → EFAULT, where the reference drops the locks, faults the
        // page in with get_user, and retries — private futex words are
        // always resident here, so the observable contract matches.
        if is_cmp {
            // SAFETY: exception-table protected read; unmapped → EFAULT.
            match crate::sync::edges::word_read(uaddr) {
                Some(uval) if uval == cmpval => {}
                Some(_) => return -EAGAIN as i64,
                None => return -EFAULT as i64,
            }
        }

        let mut prev: Option<usize> = None;
        let mut cur = head1_ref.head;

        while let Some(idx) = cur {
            let (matches, next) = {
                let slot = WAITER_POOL[idx].lock_irqsave();
                match *slot {
                    Some(ref w) => (w.key.matches(&key1), w.next),
                    None => break,
                }
            };

            if !matches {
                prev = Some(idx);
                cur = next;
                continue;
            }

            if woken < nr_wake {
                let task = {
                    let slot = WAITER_POOL[idx].lock_irqsave();
                    slot.as_ref().map(|w| w.task).unwrap_or(core::ptr::null_mut())
                };
                if prev.is_none() {
                    head1_ref.head = next;
                    if next.is_none() {
                        head1_ref.tail = None;
                    }
                } else if let Some(p) = prev {
                    let mut ps = WAITER_POOL[p].lock_irqsave();
                    if let Some(ref mut pw) = *ps { pw.next = next; }
                    if next.is_none() {
                        head1_ref.tail = prev;
                    }
                }
                {
                    let mut slot = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot { w.woken = true; }
                }
                // The woken waiter frees its own slot (see futex_wait).

                if !task.is_null() {
                    wake_list.push(task);
                }
                woken += 1;
                ret += 1;
                cur = next;
            } else if requeued < nr_requeue {
                // Unlink from source chain.
                if prev.is_none() {
                    head1_ref.head = next;
                    if next.is_none() {
                        head1_ref.tail = None;
                    }
                } else if let Some(p) = prev {
                    let mut ps = WAITER_POOL[p].lock_irqsave();
                    if let Some(ref mut pw) = *ps { pw.next = next; }
                    if next.is_none() {
                        head1_ref.tail = prev;
                    }
                }
                // Relink at the TAIL of the destination chain and update
                // the key + bucket bookkeeping under the same slot lock,
                // so a concurrently-signalled sleeper reads a consistent
                // (bucket, key, next) triple from its own slot. Tail
                // append, not head push: reference requeue_futex inserts
                // with plist_add (FIFO within a priority class), so this
                // waiter must not overtake waiters already queued on
                // uaddr2 — head insertion inverted that order, letting a
                // just-requeued condvar waiter steal the mutex handoff
                // wake from a longer-blocked mutex waiter.
                {
                    let mut slot = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot {
                        w.key = key2;
                        w.bucket = bucket2;
                        w.next = None;
                    }
                }
                // 62nd: the bucket now carries its tail — O(1) append
                // (the old version walked the whole destination chain
                // under both bucket locks to find it).
                match head2_ref.tail {
                    None => {
                        head2_ref.head = Some(idx);
                        head2_ref.tail = Some(idx);
                    }
                    Some(t) => {
                        // Plain slot lock (not nested): the requeue holds
                        // BOTH bucket guards here — the D-11 same-class
                        // double-slot hold this path already uses for its
                        // relink writes.
                        let mut tslot = WAITER_POOL[t].lock_irqsave();
                        if let Some(ref mut tw) = *tslot {
                            tw.next = Some(idx);
                        }
                        head2_ref.tail = Some(idx);
                    }
                }

                requeued += 1;
                ret += 1;
                cur = next;
            } else {
                break;
            }
        }

        // R12-2: wake while BOTH bucket guards are still held (see the
        // same-bucket branch above; the proof of either guard satisfies
        // the nested GRQ acquire — INV-LOCK-5 class crossing).
        for task in &wake_list {
            if !task.is_null() {
                let pid = crate::sched::edges::task_shared(*task).pid();
                let fresh = crate::process::pid_hash::pid_hash_lookup(pid);
                if fresh == *task {
                    Task::wake_up_in_futex_bucket(*task, &guard_lo.proof());
                }
            }
        }
        drop(guard_lo);
        drop(guard_hi);
    }

    ret
}

/// FUTEX_OP_OPARG_SHIFT (include/uapi/linux/futex.h): bit 3 of the op
/// nibble makes oparg a SHIFT AMOUNT (oparg = 1 << oparg) instead of an
/// immediate.
pub const FUTEX_OP_OPARG_SHIFT: u32 = 1 << 3;

/// The decoded FUTEX_WAKE_OP operand encoding.
///
/// Reference contract (kernel/futex/waitwake.c futex_atomic_op_inuser):
/// - op nibble is 3 bits + the OPARG_SHIFT bit: `(encoded & 0x70000000) >> 28`
///   selects the operation, bit 3 (`0x80000000`) turns oparg into a shift
///   amount;
/// - oparg and cmparg are 12-bit SIGNED fields (sign_extend32(..., 11)) —
///   0xfff is -1, not 4095;
/// - an op nibble 5-7 or a cmp nibble 6-15 is -ENOSYS, not -EINVAL.
///
/// Split out so the in-kernel suite can pin the ABI decode (the old inline
/// decode masked op with 0xf and read the args unsigned).
pub fn futex_wake_op_decode(encoded: u32) -> Result<(u32, i32, u32, i32), i32> {
    let op = (encoded & 0x7000_0000) >> 28;
    let cmp = (encoded & 0x0f00_0000) >> 24;
    let mut oparg = sign_extend12((encoded & 0x00ff_f000) >> 12);
    let cmparg = sign_extend12(encoded & 0x0000_0fff);
    if encoded & (FUTEX_OP_OPARG_SHIFT << 28) != 0 {
        // Reference: oparg &= 31 after a ratelimited complaint when out of
        // range; negative oparg can never occur here (12-bit sign-extended
        // values in -2048..2047 — the reference's < 0 check dates from its
        // int-typed decode). 1 << (oparg & 31).
        oparg = 1i32 << (oparg & 31);
    }
    if op > FUTEX_OP_XOR {
        return Err(ENOSYS);
    }
    if cmp > crate::sync::futex::FUTEX_OP_CMP_GE {
        return Err(ENOSYS);
    }
    Ok((op, oparg, cmp, cmparg))
}

/// sign_extend32(v, 11) of the reference: 12-bit field to a signed i32.
const fn sign_extend12(v: u32) -> i32 {
    ((v << 20) as i32) >> 20
}

/// FUTEX_WAKE_OP implementation (Linux futex_wake_op).
///
/// Atomically (w.r.t. futex waiters on `uaddr2`) applies the encoded
/// operation to `*uaddr2`, wakes up to `nr_wake` waiters on `uaddr`, and
/// wakes up to `nr_wake2` waiters on `uaddr2` if the comparison holds.
///
/// Encoding (val3): `(op << 28) | (cmp << 24) | (oparg << 12) | cmparg`.
pub fn futex_wake_op(
    uaddr: usize,
    flags: u32,
    nr_wake: i32,
    nr_wake2: i32,
    uaddr2: usize,
    encoded: u32,
) -> i64 {
    // Reference errno shape: an invalid op/cmp nibble is -ENOSYS
    // (futex_atomic_op_inuser's default cases), not -EINVAL.
    let (op, oparg, cmp, cmparg) = match futex_wake_op_decode(encoded) {
        Ok(t) => t,
        Err(e) => return -(e as i64),
    };

    let mm = current_futex_mm_id();
    let key2 = FutexKey::new_user(uaddr2, mm, flags);
    let bucket2 = futex_hash(&key2);

    // Perform the user-word operation while holding uaddr2's bucket lock:
    // a concurrent futex_wait on uaddr2 either re-reads the word under
    // this lock (sees the new value) or is already queued when we wake.
    // Note: the read-modify-write of the user word itself is NOT atomic
    // against userspace amo instructions (no kernel-side user-atomic op
    // here); WAKE_OP users in practice pair it with their own atomics.
    let cmp_holds;
    {
        let _head2 = HASH_HEADS[bucket2].lock_irqsave();
        // SAFETY: exception-table protected access; EFAULT on bad pointer.
        let old = match crate::sync::edges::word_read(uaddr2) {
            Some(v) => v,
            None => return -EFAULT as i64,
        };
        let old_i = old as i32;
        let new: u32 = match op {
            FUTEX_OP_SET => (oparg) as u32,
            FUTEX_OP_ADD => old_i.wrapping_add(oparg) as u32,
            FUTEX_OP_OR => old | (oparg as u32),
            FUTEX_OP_ANDN => old & !(oparg as u32),
            FUTEX_OP_XOR => old ^ (oparg as u32),
            _ => unreachable!("op range checked in futex_wake_op_decode"),
        };
        cmp_holds = match cmp {
            FUTEX_OP_CMP_EQ => old_i == cmparg,
            FUTEX_OP_CMP_NE => old_i != cmparg,
            FUTEX_OP_CMP_LT => old_i < cmparg,
            FUTEX_OP_CMP_LE => old_i <= cmparg,
            FUTEX_OP_CMP_GT => old_i > cmparg,
            FUTEX_OP_CMP_GE => old_i >= cmparg,
            _ => unreachable!("cmp range checked in futex_wake_op_decode"),
        };
        if !crate::sync::edges::word_write(uaddr2 as usize, new) {
            return -EFAULT as i64;
        }
    }

    // The user-word RMW above happens under uaddr2's bucket lock so a
    // concurrent futex_wait on uaddr2 cannot miss it; the actual wakes go
    // through futex_wake, which carries the C8 waker-side invariant
    // (extract task → set `woken` → Task::wake_up).
    let mut woken = futex_wake(uaddr, flags, nr_wake, FUTEX_BITSET_MATCH_ANY);
    if cmp_holds && nr_wake2 > 0 {
        let woken2 = futex_wake(uaddr2, flags, nr_wake2, FUTEX_BITSET_MATCH_ANY);
        if woken >= 0 && woken2 >= 0 {
            woken += woken2;
        }
    }
    woken
}

/// DFX: dump the live state of a futex word + its waiter chain.
#[cfg(feature = "dfx-futex-trace")]
pub fn dfx_dump_futex_state(uaddr: usize, parked_pid: u32) {
    use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
    let bucket = uaddr % HASH_SIZE;
    taskdump_raw_line(b"FTX-STATE u=");
    taskdump_dec(uaddr as u64);
    // The user word and its neighbours (16 words starting uaddr-16).
    for i in 0..4 {
        let a = uaddr + 16 * i;
        match crate::sync::edges::word_read(a) {
            Some(v) => {
                taskdump_raw_line(b" +");
                taskdump_dec(i as u64 * 4);
                taskdump_raw_line(b"=");
                taskdump_dec(v as u64);
            }
            None => {
                taskdump_raw_line(b" EFAULT");
                break;
            }
        }
    }
    // The bucket chain.
    taskdump_raw_line(b" bucket=");
    taskdump_dec(bucket as u64);
    taskdump_raw_line(b" chain:");
    let head = HASH_HEADS[bucket].lock_irqsave();
    let mut idx = head.head;
    let mut n = 0;
    while let Some(i) = idx {
        let (t, ua, wk) = {
            let slot = WAITER_POOL[i].lock_irqsave();
            match slot.as_ref() {
                Some(w) => (w.task, w.key.uaddr, w.woken),
                None => (core::ptr::null_mut(), 0, false),
            }
        };
        taskdump_raw_line(b" [slot=");
        taskdump_dec(i as u64);
        if !t.is_null() {
            taskdump_raw_line(b" pid=");
            taskdump_dec(crate::sched::edges::task_shared(t).pid() as u64);
        }
        taskdump_raw_line(b" u=");
        taskdump_dec(ua as u64);
        if wk {
            taskdump_raw_line(b" WOKEN");
        }
        taskdump_raw_line(b"]");
        idx = {
            let slot = WAITER_POOL[i].lock_irqsave();
            slot.as_ref().and_then(|w| w.next)
        };
        n += 1;
        if n > 8 {
            taskdump_raw_line(b" ...");
            break;
        }
    }
    drop(head);
    taskdump_raw_line(b"\n");
}

/// do_futex - main dispatch function
pub fn do_futex(uaddr: usize, op: i32, val: u32, _timeout: u64, uaddr2: usize, _val2: u32, val3: u32) -> i64 {
    let flags = futex_to_flags(op as u32);
    let cmd = op & FUTEX_CMD_MASK;

    // All futex words must be 4-byte aligned (Linux get_futex_key).
    if uaddr & 0x3 != 0 {
        return -EINVAL as i64;
    }

    // sc184 (session R, the screen gate): hdf_devmgr's frozen-rwlock birth
    // tracer. Every stall dump shows devmgr's IPC threads parked in
    // FUTEX_WAIT on a musl-rwlock word reading 0x80000000|N-readers (16
    // and 148 observed) while their binder transactions sit SERVER-OWING —
    // the wedge that keeps render_service's GetService unanswered and SA
    // 10 unpublished (black screen). The word's lifecycle inside devmgr
    // is invisible to every existing probe (uncontended rd/unlock paths
    // never syscall). This tracer prints, for the latched devmgr pid
    // ONLY, every WAIT whose expected value carries the waiters bit (the
    // rwlock writer path — each line's `val` carries the reader count the
    // writer saw) plus every WAKE on an address such a WAIT named,
    // deduped per address so the UART survives: "WAIT-forever preceded by
    // matching WAKEs" vs "no WAKE ever" decides lost-wake vs leaked-reader
    // directly.
    //
    // Serial-cleanliness (print-audit lane, 2026-11): this whole block
    // runs on EVERY futex syscall. Unlatched, it paid a sched::current +
    // comm read + utf8 + name compare per op on every boot that never
    // runs hdf_devmgr; latched (or in the FXDV2 arena window below), it
    // printed up to 900 lines of HEALTHY churn per OH boot (~0.6 s of
    // polled-16550 time). The hunt is gated behind rux:futextrace (retired dfx=futextrace) (the
    // same switch as the wake-miss scan in futex_wake_in_mm); the
    // sc184/sc185 hunts re-arm with the flag.
    if crate::trace::EVENT_FUTEX_MISS.armed()
    {
        use core::sync::atomic::Ordering::Relaxed;
        let cur_tgid =
            crate::sched::current().map(|t| crate::sched::edges::task_shared(t).tgid() as u32);
        // sc185: the SA-5100 parcel latch never fired in sc184 (zero FXDV
        // lines), so also latch by process name — the first futex from any
        // thread of "hdf_devmgr" latches its tgid. The parcel matcher stays
        // (earlier latch = earlier coverage), this is the backstop.
        if FXDV_PID.load(Relaxed) == 0 {
            if let Some(t) = crate::sched::current() {
                let comm = crate::sched::edges::task_shared(t).comm();
                let name = core::str::from_utf8(&comm[..])
                    .unwrap_or("")
                    .trim_end_matches('\0');
                if name == "hdf_devmgr" {
                    fxdv_latch_devmgr(crate::sched::edges::task_shared(t).tgid() as u32);
                }
            }
        }
        if FXDV_PID.load(Relaxed) != 0 && cur_tgid == Some(FXDV_PID.load(Relaxed)) {
            let is_rw_wait = matches!(cmd, FUTEX_WAIT | FUTEX_WAIT_BITSET)
                && val & 0x8000_0000 != 0
                && (val & 0x7fff_ffff) < 0x4000_0000;
            let mut addr_idx = usize::MAX;
            for (i, s) in FXDV_ADDR.iter().enumerate() {
                if s.load(Relaxed) == uaddr {
                    addr_idx = i;
                    break;
                }
            }
            if is_rw_wait && addr_idx == usize::MAX {
                for (i, s) in FXDV_ADDR.iter().enumerate() {
                    if s.load(Relaxed) == 0 {
                        s.store(uaddr, Relaxed);
                        addr_idx = i;
                        break;
                    }
                }
            }
                // FXDV-WORD: the word's live value at every traced wait —
                // the formation curve (0x10 -> 0x80000010 -> stuck) with
                // the waiter's own expected val beside it decides
                // stale-marker vs racing-writer vs kernel stomp.
                if let Some(t) = crate::sched::current() {
                    if let Some(w) = crate::sync::edges::read_u32_via_task(t, uaddr) {
                        let c = if addr_idx == usize::MAX {
                            0
                        } else {
                            FXDV_CNT[addr_idx].load(Relaxed)
                        };
                        if c < 8 || c % 32 == 0 {
                            // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                            crate::pr_warn!(
                                "FXDV-WORD tid={} uaddr={:#x} word={:#x} want={:#x} jif={}",
                                crate::sched::edges::task_shared(t).pid(),
                                uaddr,
                                w,
                                val,
                                crate::drivers::timer::get_jiffies()
                            );
                        }
                    }
                }
            let interesting = is_rw_wait
                || (matches!(cmd, FUTEX_WAKE) && addr_idx != usize::MAX && val != 0);
            if interesting {
                let n = FXDV_N.fetch_add(1, Relaxed);
                if n < 400 {
                    // Dedup: first 12 per address, then every 16th (ohw84:
                    // first-3 hid the freeze-formation ordering).
                    let c = if addr_idx == usize::MAX {
                        0
                    } else {
                        FXDV_CNT[addr_idx].fetch_add(1, Relaxed)
                    };
                    if c < 12 || c % 16 == 0 {
                        // HOTPATH-PRINT: budget-gated hunt diagnostic (first-N counter above).
                        crate::pr_warn!(
                            "FXDV #{} tid={} op={} uaddr={:#x} val={:#x} jif={}",
                            n,
                            crate::sched::current()
                                .map(|t| t.pid())
                                .unwrap_or(0),
                            match cmd {
                                FUTEX_WAIT => "WAIT",
                                FUTEX_WAIT_BITSET => "WAITB",
                                _ => "WAKE",
                            },
                            uaddr,
                            val,
                            crate::drivers::timer::get_jiffies(),
                        );
                    }
                }
            }
        }
        // FXDV2 (sc184 follow-up): the PARAM-ARENA lock tracer. The OH
        // parameter service's shared arena is mapped at the fixed base
        // 0x7ff000000000 (/dev/__parameters__ + fixed-address anon pages —
        // the ww-line's mmap-time naming). Its rwlock word at 0x7ff00002ec64
        // froze with 16 readers in sc184 while writers from param_watcher,
        // el5_filekey_man and storage_manager parked on it — a MAP_SHARED
        // lock whose readers span processes. Trace EVERY futex op in the
        // first 64K of the arena window from ANY process: the WAIT/WAKE
        // lifecycle of the shared lock decides leaked-reader (WAKEs stop
        // while the count is nonzero) vs lost-wake (WAKE issued, writer
        // still parked) vs coherence drift (two processes observe
        // different vals for the same word).
        // GATED behind rux:futextrace (retired dfx=futextrace) since the lb243 decode: this tracer
        // ran ALWAYS-ON from inside do_futex's hot path, and the param
        // arena is the boot critical path (param_service sync + every
        // param read). Its 500 budgeted console writes (each allocating +
        // 0.36-0.93ms UART) all execute in the first seconds of boot; when
        // the still-unfixed phantom-preempt allocator stall bites
        // mid-print, the printing thread parks INSIDE do_futex with the
        // print half-done (lb243: samgr's self-send worker frozen at
        // do_futex+0x112e over LowerHex/unix_write_slice_owned residue)
        // and the param sync chain freezes the whole service graph — the
        // 'samgr-dark' boot family. Hunt with rux:futextrace (retired dfx=futextrace), never by
        // default.
        if (0x7ff0_0000_0000..0x7ff0_0010_0000).contains(&uaddr)
            && crate::trace::EVENT_FUTEX_MISS.armed()
        {
            use core::sync::atomic::Ordering::Relaxed as R2;
            let n = FXDV2_N.fetch_add(1, R2);
            if n < 500 {
                // HOTPATH-PRINT: budget-gated hunt diagnostic (first-N counter above).
                crate::pr_warn!(
                    "FXDV2 #{} tgid={} tid={} op={} uaddr={:#x} val={:#x} jif={}",
                    n,
                    crate::sched::current().map(|t| t.tgid()).unwrap_or(0),
                    crate::sched::current().map(|t| t.pid()).unwrap_or(0),
                    match cmd {
                        FUTEX_WAIT => "WAIT",
                        FUTEX_WAIT_BITSET => "WAITB",
                        FUTEX_WAKE => "WAKE",
                        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => "REQUEUE",
                        _ => "other",
                    },
                    uaddr,
                    val,
                    crate::drivers::timer::get_jiffies(),
                );
            }
        }
    }

    #[cfg(feature = "dfx-futex-trace")]
    {
        let pid = crate::sched::current().map(|t| crate::sched::edges::task_shared(t).pid() as u64).unwrap_or(0);
        use crate::debug::taskdump::{taskdump_dec, taskdump_raw_line};
        taskdump_raw_line(b"FTX ENTER pid=");
        taskdump_dec(pid);
        taskdump_raw_line(b" op=");
        taskdump_raw_line(ftx_opname(op));
        taskdump_raw_line(b" priv=");
        taskdump_dec(((op & FUTEX_PRIVATE_FLAG) != 0) as u64);
        taskdump_raw_line(b" u=");
        taskdump_dec(uaddr as u64);
        taskdump_raw_line(b" val=");
        taskdump_dec(val as u64);
        taskdump_raw_line(b"\n");
    }

    let ret = match cmd {
        FUTEX_WAIT => {
            // R7-A9: plain FUTEX_WAIT keeps a RELATIVE timeout even with
            // FUTEX_CLOCK_REALTIME set (Linux futex_init_timeout adds
            // ktime_get() for cmd == FUTEX_WAIT regardless of the flag);
            // only WAIT_BITSET interprets it absolutely.
            match futex_parse_timeout_ns(_timeout, false, false) {
                Ok(dl) => futex_wait_timeout(uaddr, flags, val, FUTEX_BITSET_MATCH_ANY, dl),
                Err(e) => -(e as i64),
            }
        }
        FUTEX_WAKE => {
            futex_wake(uaddr, flags, val as i32, FUTEX_BITSET_MATCH_ANY)
        }
        FUTEX_WAIT_BITSET => {
            // WAIT_BITSET always interprets timeout as absolute time
            // (CLOCK_MONOTONIC base; FUTEX_CLOCK_REALTIME rebases it).
            match futex_parse_timeout_ns(_timeout, true, (flags & FLAGS_CLOCKRT) != 0) {
                Ok(dl) => futex_wait_bitset(uaddr, flags, val, _timeout, val3, dl),
                Err(e) => -(e as i64),
            }
        }
        FUTEX_WAKE_BITSET => {
            futex_wake_bitset(uaddr, flags, val as i32, val3)
        }
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            // _timeout is repurposed as nr_requeue in the futex ABI.
            let nr_requeue = _timeout as i32;
            // Linux: negative nr_wake OR negative nr_requeue is EINVAL
            // (requeue.c: `if (nr_wake < 0 || nr_requeue < 0)`); a
            // negative nr_wake used to silently degrade into
            // "requeue everything" instead.
            if nr_requeue < 0 || (val as i32) < 0 {
                return -EINVAL as i64;
            }
            if uaddr2 == 0 || uaddr2 & 0x3 != 0 {
                return -EINVAL as i64;
            }
            // uaddr2 must be a readable user word (get_futex_key faults).
            if crate::sync::edges::word_read(uaddr2).is_none() {
                return -EFAULT as i64;
            }
            futex_requeue(uaddr, flags, val as i32, nr_requeue, uaddr2, val3, cmd == FUTEX_CMP_REQUEUE)
        }
        FUTEX_WAKE_OP => {
            // ABI: val = nr_wake on uaddr, args[3] (_timeout slot) = nr_wake2
            // on uaddr2, val3 = encoded op/cmp. uaddr2 == NULL needs no
            // special case: the reference runs the op through
            // pagefault-disabled user access and reports EFAULT, which is
            // exactly what futex_wake_op's get_user produces on its own.
            if uaddr2 & 0x3 != 0 {
                return -EINVAL as i64;
            }
            futex_wake_op(uaddr, flags, val as i32, _timeout as i32, uaddr2, val3)
        }
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 | FUTEX_TRYLOCK_PI | FUTEX_UNLOCK_PI => {
            // RT-2X item 7 (paired-test queue): dispatch the PI ops to
            // the long-implemented-but-never-wired futex_pi module (the
            // pair test suite's pi_stress row failed here with ENOSYS).
            // Shared/private rides the FLAGS_PRIVATE bit like every
            // other op. LOCK_PI/LOCK_PI2 treat the timeout as an
            // ABSOLUTE CLOCK_MONOTONIC timespec (the module parks on an
            // absolute-jiffy deadline); TRYLOCK/UNLOCK take none.
            let shared = (flags & FLAGS_SHARED) != 0;
            match cmd {
                FUTEX_TRYLOCK_PI => crate::sync::futex_pi::futex_trylock_pi(uaddr, shared),
                FUTEX_UNLOCK_PI => crate::sync::futex_pi::futex_unlock_pi(uaddr, shared),
                _ => {
                    let dl = match futex_parse_timeout_ns(_timeout, true, false) {
                        Ok(Some(ns)) => {
                            // ns (absolute, boot-anchored MONOTONIC) ->
                            // absolute jiffies, rounded up so an
                            // in-progress jiffy never under-times
                            let hz = crate::config::KERNEL_HZ as u64;
                            Some(ns.saturating_mul(hz).div_ceil(1_000_000_000))
                        }
                        Ok(None) => None,
                        Err(e) => return -(e as i64),
                    };
                    crate::sync::futex_pi::futex_lock_pi(uaddr, dl, shared)
                }
            }
        }
        _ => {
            // The remaining PI family (WAIT_REQUEUE_PI / CMP_REQUEUE_PI,
            // the glibc PI-condvar path) is not yet implemented.
            -ENOSYS as i64
        }
    };
    // 76th (launcher lane, txnhang-gated): samgr FFRT wake audit. The
    // accountmgr ready-flag gate (ohw106): accountmgr's four SA-listener
    // subscribes post two subscribe-time OnAddSystemAbility notify tasks
    // into samgr's FFRT workHandler queue ~30 ms apart — the FIRST runs
    // (notify sent 26.375 s) and the SECOND never does, silently
    // dropping the BMS ready callback and with it the whole StartUser(46)
    // chain. FFRT dispatches queues via futex wakes on its worker pool;
    // this tap prints every WAKE-class op issued by a samgr thread
    // during the first 70 s so the missing PostTask's wake (and its ret
    // — whether a parked worker was actually found) is visible. Zero
    // cost when the gate is off.
    if matches!(
        cmd,
        FUTEX_WAKE | FUTEX_WAKE_BITSET | FUTEX_WAKE_OP | FUTEX_REQUEUE | FUTEX_CMP_REQUEUE
    ) {
        let sp = crate::ipc::binder::binder_sareg_samgr_pid();
        if sp != 0 {
            let mine = crate::sched::current()
                .map(|t| crate::sched::edges::task_shared(t).tgid() == sp)
                .unwrap_or(false);
            if mine
                && crate::trace::EVENT_TXNHANG.armed()
                && crate::drivers::timer::get_jiffies() <= 7000
            {
                static SMW_N: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if SMW_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 3000 {
                    let tid = crate::sched::current()
                        .map(|t| t.pid())
                        .unwrap_or(0);
                    let comm = crate::sched::current()
                        .map(|t| t.comm())
                        .map(|c| core::str::from_utf8(c).unwrap_or(""))
                        .unwrap_or("")
                        .trim_end_matches('\0');
                    // HOTPATH-PRINT: budget-gated hunt diagnostic (first-N counter above).
                    crate::pr_warn!(
                        "SAMWAKE tid={} comm='{}' cmd={} uaddr={:#x} val={} ret={}",
                        tid,
                        comm,
                        match cmd {
                            FUTEX_WAKE => "WAKE",
                            FUTEX_WAKE_BITSET => "WAKE-bs",
                            FUTEX_WAKE_OP => "WAKE-op",
                            FUTEX_REQUEUE => "REQ",
                            _ => "CMP-REQ",
                        },
                        uaddr,
                        val,
                        ret
                    );
                }
            }
        }
    }
    ret
}

/// sys_futex system call entry point
pub fn sys_futex_handler(args: &[u64; 6]) -> i64 {
    let uaddr = args[0] as usize;
    let op = args[1] as i32;
    let val = args[2] as u32;
    let timeout = args[3];
    let uaddr2 = args[4] as usize;
    let val3 = args[5] as u32;

    // sc118 decode (Session P): every OH app child parks single-threaded
    // in FUTEX_WAIT on its own main-thread stack at the SAME site
    // (uaddr 0x7fffffffc754 / 0x7fffffffc7f4 — page 0x7fffffffc000; the
    // site is shared across launcher/settingsdata/systemui binaries, so
    // it lives in the common musl/early-runtime startup). The sc117
    // clone-refusal probes never fired, so no clone failed. Remaining
    // hypotheses: (a) the runtime never attempts the worker clone,
    // (b) the worker clone succeeds but the thread dies before signaling,
    // (c) the worker DOES send FUTEX_WAKE on this page and the wake is
    // lost or mismatches. This census logs every futex op on that page
    // from ANY comm (workers rename themselves — OS_FFRT_* etc. — so a
    // comm filter would miss the very wake we hunt). Two lines per op:
    // the entry BEFORE do_futex (a WAIT that parks for minutes must
    // still have printed its arrival) and the result after. A WAKE line
    // printing ->0 while a waiter sits parked is a lost wake; no WAKE
    // at all after a WAIT is never-sent ((a) or (b) — the paired
    // appclone census in sys_clone separates those). Budget 150 lines.
    //
    // Serial-cleanliness (print-audit lane, 2026-11): STK_PAGE is 3
    // pages below the stack top of EVERY x86_64 process, so any
    // main-thread futex on a shallow frame hit this — two pr_warn
    // lines per op through the polled UART until the 400-op budget
    // burned (~0.8 s of serial per boot). The census joins the
    // rux:futextrace (retired dfx=futextrace) family; the sc118/sc119 hunts re-arm with the
    // flag.
    {
        const STK_PAGE: usize = 0x7fffffffc000;
        if uaddr & !0xfff == STK_PAGE
            && crate::trace::EVENT_FUTEX_MISS.armed()
        {
            // Budget raised 150 -> 400 for sc119: the page is 3 pages below
            // the stack top of EVERY x86_64 process, so ANY main-thread
            // futex on a shallow frame burns it — appspawn's own main-loop
            // wait would exhaust 150 before the first app child parks.
            // 400 ops = <=800 lines ~= 7 s of UART across a 15 min boot
            // (vs sc115's 2472-line RWFRZ storm at ~1 s) — affordable to
            // guarantee the census still has budget when children park.
            static NS: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if NS.load(core::sync::atomic::Ordering::Relaxed) < 400 {
                NS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let comm = crate::sched::current()
                    .map(|t| t.comm())
                    .map(|c| core::str::from_utf8(c).unwrap_or(""))
                    .unwrap_or("")
                    .trim_end_matches('\0');
                let tid = crate::sched::current()
                    .map(|t| t.pid())
                    .unwrap_or(0);
                // HOTPATH-PRINT: budget-gated hunt diagnostic (first-N counter above).
                crate::pr_warn!(
                    "stkfutex: tid {} op={:#x} uaddr={:#x} val={:#x} comm='{}'",
                    tid,
                    op,
                    uaddr,
                    val,
                    comm
                );
                let r = do_futex(uaddr, op, val, timeout, uaddr2, 0, val3);
                // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                crate::pr_warn!("stkfutex: tid {} -> {}", tid, r);
                return r;
            }
        }
    }
    // sc209 (leg 14): render_service futex lifecycle tracer (see the
    // FXRS_TGID block near the top of this file). Entry line BEFORE
    // do_futex + result line after, for every WAIT/WAKE/BITSET/REQUEUE op
    // issued by any thread of the latched render_service tgid. Main's
    // park uaddr + whether ANY wake ever targets it decides kernel
    // wake-loss vs the FFRT worker never running the synced task.
    {
        let lt = FXRS_TGID.load(core::sync::atomic::Ordering::Relaxed);
        let word_hit = fxrs_word_watched(uaddr);
        if (lt != 0 || word_hit)
            && matches!(
                op & FUTEX_CMD_MASK,
                FUTEX_WAIT
                    | FUTEX_WAKE
                    | FUTEX_WAIT_BITSET
                    | FUTEX_WAKE_BITSET
                    | FUTEX_CMP_REQUEUE
            )
        {
            let mine = crate::sched::current()
                .map(|t| crate::sched::edges::task_shared(t).tgid() == lt)
                .unwrap_or(false);
            if mine || word_hit {
                let n = FXRS_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                if n < FXRS_BUDGET {
                    let tid = crate::sched::current()
                        .map(|t| t.pid())
                        .unwrap_or(0);
                    let tgid = crate::sched::current()
                        .map(|t| t.tgid())
                        .unwrap_or(0);
                    let comm = crate::sched::current()
                        .map(|t| t.comm())
                        .map(|c| core::str::from_utf8(c).unwrap_or(""))
                        .unwrap_or("")
                        .trim_end_matches('\0');
                    let cmd = match op & FUTEX_CMD_MASK {
                        FUTEX_WAIT => "WAIT",
                        FUTEX_WAKE => "WAKE",
                        FUTEX_WAIT_BITSET => "WAIT-bs",
                        FUTEX_WAKE_BITSET => "WAKE-bs",
                        FUTEX_CMP_REQUEUE => "CMP-REQ",
                        _ => "other",
                    };
                    crate::pr_debug!(
                        "FXRS #{} {} tid {} tgid {} comm='{}' uaddr={:#x} val={:#x} u2={:#x} v3={:#x} tmo={:#x}",
                        n,
                        cmd,
                        tid,
                        tgid,
                        comm,
                        uaddr,
                        val,
                        uaddr2,
                        val3,
                        timeout
                    );
                    let r = do_futex(uaddr, op, val, timeout, uaddr2, 0, val3);
                    crate::pr_debug!("FXRS #{} -> ret={}", n, r);
                    return r;
                }
            }
        }
    }
    // sc156 (Session R): the SA-501 wedge tracer. sc155 closed the
    // registration question to the registrar side: foundation's safwk
    // loader main thread opens libs 401/4606/4607/3299/3203/3704 then
    // NEVER reaches OpenSo(180) — and safwk's FindAndStartPhaseTasks
    // escapes any hung OnStart through WaitForTasks'
    // condition_variable::wait_for(100s), so the loader can only be
    // permanently stuck if a TIMED futex wait never returns. This census
    // prints every timed WAIT/WAIT_BITSET from foundation/sa_main
    // threads (entry line BEFORE the wait + result line after): a
    // missing "->" line names a never-firing timeout as the wedge. The
    // first two waits also dump the caller's syscall rings. The timespec
    // is decoded so relative(100s)/absolute(now+100s) deadlines are
    // distinguishable offline.
    //
    // Serial-cleanliness (print-audit lane, 2026-11): condition_variable
    // wait_for is a hot per-op path for foundation/sa_main threads —
    // ungated this paid a comm compare per timed WAIT plus up to 240
    // pr_warn lines per OH boot. The census joins the rux:futextrace (retired dfx=futextrace)
    // family; the sc156 hunt re-arms with the flag.
    if matches!(op & FUTEX_CMD_MASK, FUTEX_WAIT | FUTEX_WAIT_BITSET)
        && timeout != 0
        && crate::trace::EVENT_FUTEX_MISS.armed()
    {
        if let Some(t) = crate::sched::current() {
            let tk = crate::sched::edges::task_shared(t);
            let comm = core::str::from_utf8(&tk.comm()[..])
                .unwrap_or("")
                .trim_end_matches('\0');
            if comm.contains("foundation") || comm.contains("sa_main") {
                static FTW_N: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let n = FTW_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                if n < 240 {
                    let mut ts = [0u8; 16];
                    let ts_ok = crate::sync::edges::copy_from_user_bytes(
                        ts.as_mut_ptr(),
                        timeout as usize,
                        ts.len(),
                    ) == 0;
                    let (sec, nsec) = if ts_ok {
                        (
                            u64::from(ts[0]) | (u64::from(ts[1]) << 8) | (u64::from(ts[2]) << 16)
                                | (u64::from(ts[3]) << 24),
                            u32::from(ts[8]) | (u32::from(ts[9]) << 8)
                                | (u32::from(ts[10]) << 16)
                                | (u32::from(ts[11]) << 24),
                        )
                    } else {
                        (0, 0)
                    };
                    // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                    crate::pr_warn!(
                        "FTWAIT #{} tid {} comm='{}' uaddr={:#x} val={:#x} op={:#x} ts={}{}.{:09}s",
                        n,
                        tk.pid(),
                        comm,
                        uaddr,
                        val,
                        op,
                        if ts_ok { "" } else { "?" },
                        sec,
                        nsec
                    );
                    // sc156: ring dump on the first two timed waits only —
                    // the wait that never returns carries its caller
                    // context in the rings.
                    if n < 2 {
                        use core::fmt::Write;
                        use core::sync::atomic::Ordering::Relaxed;
                        const RL: usize = crate::process::task::LAST_CALLS_LEN;
                        let cur = tk.last_calls_cur.load(Relaxed);
                        let mut s2 = alloc::string::String::new();
                        let _ = write!(s2, "FTWAIT calls:");
                        for k in 0..RL {
                            let i = (cur + RL - k) % RL; // newest first
                            let v = tk.last_calls[i].load(Relaxed);
                            if v != 0 {
                                let _ = write!(s2, " {}", v);
                            }
                        }
                        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                        crate::pr_warn!("{}", s2);
                        let fcur = tk.last_fails_cur.load(Relaxed);
                        let mut s3 = alloc::string::String::new();
                        let _ = write!(s3, "FTWAIT fails:");
                        for k in 0..8 {
                            let i = (fcur + 8 - 1 - k) % 8;
                            let v = tk.last_fails[i].load(Relaxed);
                            if v != 0 {
                                let a0 = tk.last_fails_a0[i].load(Relaxed);
                                let _ = write!(s3, " nr{}=-{} a0={:#x}", v & 0xffff, v >> 16, a0);
                            }
                        }
                        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                        crate::pr_warn!("{}", s3);
                    }
                    let r = do_futex(uaddr, op, val, timeout, uaddr2, 0, val3);
                    // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
                    crate::pr_warn!("FTWAIT #{} -> ret={}", n, r);
                    return r;
                }
            }
        }
    }
    let r = do_futex(uaddr, op, val, timeout, uaddr2, 0, val3);
    r
}

// ==================== rwlock freeze watch (sc81) ====================
//
// sc76/sc80 terminal shape: samgr's abilityMapLock_ (musl rwlock) shows
// word 0x80000010 — waiters bit + 16 held READ counts — while the tgid
// has 7 live threads, ALL parked on that word in FUTEX_WAIT. Decoded OH
// musl protocol (from /system/lib/ld-musl-x86_64.so.1):
//   word==0            free
//   0 < count < 0x7fffffff   N readers hold the lock
//   word==0x7fffffff  writer holds (bit31 ORed while parked waiters exist)
// Readers NEVER park at a positive count (tryrdlock CASes unconditionally
// unless overflow) — so every thread parked on this word is a WRITER, and
// new read acquisitions still succeed. The wedge is writer starvation:
// the 16 read counts must drain to 0 for any writer to proceed, and with
// only 7 live threads none of them can hold more than a non-recursive
// scope's worth. Either threads exited holding read scopes (leak), the
// count was inflated by corruption, or threads exist that the futex
// waiter graph does not show (parked in non-futex sleeps). This watch
// decides: word deltas (any unlock traffic), futex op traffic on the
// word, per-scan tid-liveness of the tgid (reader exits), and a one-shot
// full-tgid park-stack dump when the freeze holds.


/// 81st: read the parked word's CURRENT value through the parked
/// task's page tables (shape test for the frozen-rwlock class).
/// INV-SY-1 in crate::sync::edges owns the read; kept here as the
/// pub face binder's diagnostic uses.
pub fn read_park_word_via_task(task: *mut crate::process::Task, word: u64) -> Option<u32> {
    if task.is_null() || word < 0x1000 {
        return None;
    }
    crate::sync::edges::read_u32_via_task(task as *const Task, word as usize)
}

// The cross-task user-memory diagnostic readers (read_bytes_via_task,
// read_cstr_via_task, read_u32_via_task) moved into crate::sync::edges
// (INV-SY-1).

/// 81st: reader-identity scan for a FROZEN rwlock word. The 68th-era
/// freeze dump needed waiters>=3 to adopt (our freezes carry 1-2 waiters:
/// the parked looper itself), so the frozen 16-reader words (value
/// 0x80000010-class, ohw135 tid 1583's park) never got the full
/// treatment. A reader inside its critical section keeps the lock
/// object pointer in a stack slot: scan every task of the tgid for the
/// word address in the 160 words above its entry rsp and print each
/// hit's tid/comm/entry-syscall/park-uaddr — naming the readers and
/// what EACH is blocked on. ConsoleWriter (censusd drops printk).
/// 118th (mouse-endgame): malloc-lock holder hunt. The standing word
/// 0x3fbf13e6a8 is ld-musl's `__malloc_lock[0]` (bss static at vaddr
/// 0x13e6a8 of the oh image's ld-musl-x86_64.so.1 — verified by
/// disassembly: mallocng's LOCK(__malloc_lock) per musl glue.h, where
/// rdlock==wrlock==exclusive; bit31 = held, low count = 1+waiters).
/// ls1 froze foundation's copy at <=12.43 s (val=0x8000001d = held +
/// 28 waiters, low count tracking arrivals 1:1) with NO thread parked
/// inside malloc on any syscall and NO running thread — so the holder
/// either exited while holding, or is a recursive-malloc self-deadlock
/// (the holder parks on its own lock as the first waiter). This scan
/// walks every same-tgid thread's user stack and counts frames inside
/// the allocator code ranges of that image (base 0x3fbf000000, fixed
/// by the loader):
///   WRAP [0x3fbf12adb0, 0x3fbf12b4b8) — malloc/calloc/free/realloc/
///        aligned_alloc/malloc_usable_size wrappers
///   NG   [0x3fbf0ba000, 0x3fbf0bd000) — mallocng internals (incl.
///        the unlock helper with the cmpxchg ladder)
///   HOOK [0x3fbf12bb00, 0x3fbf12c500) — OH malloc-hook cluster
/// Verdict rules:
///   - a WAITER on this word with >= 2 WRAP frames = recursive
///     self-deadlock holder (named);
///   - a thread parked OFF the word (any other syscall/futex) with a
///     WRAP or NG frame = holder stuck inside malloc (named);
///   - all waiters carry <= 1 WRAP frame and no off-word thread hits
///     = thread-side holders acquitted (holder exited holding).
/// Same for_each_task_try + page-walk cost class as the reader scan.
///
/// 120th ROOT-CAUSE CORRECTION #2 (cotask-decode): the classifier
/// constants since the 118th compared runtime addresses against
/// `MUSL_BASE = 0x3fbf_0000_0000` — 256x ABOVE the real mapping (the
/// loader maps ld-musl at 0x3fbf000000-class; the extra two hex digits
/// were a unit error, same family as the 32-bit page-mask bug). The
/// WRAP/NG/HOOK/LCKHLP windows sat in an unmapped gap below every real
/// code address and NEVER matched — the thread-side holder hunt has
/// been inert since birth (its "acquitted" verdicts were vacuous).
/// Robust replacement: classify by FILE OFFSET against the tgid's LIVE
/// ld-musl exec VMA (file_off = addr - vma.start + vma.offset); the
/// windows below are the BuildID 99627cfd ELF-vaddr windows shifted by
/// the exec LOAD's vaddr-file delta (0x1000):
///   WRAP_F  [0x129db0, 0x12a4b8) malloc/calloc/realloc/free wrappers
///   NG_F    [0xb9000,  0xbc000)  mallocng internals (incl. unlock)
///   HOOK_F  [0x12ab00, 0x12b500) OH malloc-hook cluster
///   LCKHLP_F [0x115b40, 0x115e00) LOCK() futex helper (parked
///                                  waiters' saved rip lands here)
pub fn musl_anchor(tgid: u32) -> Option<(u64, u64)> {
    let mut anchor: Option<(u64, u64)> = None;
    crate::sched::for_each_task_try(|task| {
        if anchor.is_some() {
            return;
        }
        // SAFETY: diagnostic read under the for_each_task contract.
        let tk = crate::sched::edges::task_shared(task);
        if tk.tgid() as u32 != tgid {
            return;
        }
        if let Some(aspace) = tk.address_space_arc() {
            if let Some(mgr) = aspace.vma_try_read() {
                for vma in mgr.iter() {
                    if !vma.flags().is_executable() {
                        continue;
                    }
                    let name = aspace
                        .try_get_vma_file(vma.start().as_usize())
                        .map(|f| f.path())
                        .unwrap_or_default();
                    let base: alloc::string::String = name
                        .rsplit('/')
                        .next()
                        .unwrap_or("-")
                        .chars()
                        .take(28)
                        .collect();
                    if base.starts_with("ld-musl") {
                        anchor = Some((
                            vma.start().as_usize() as u64,
                            vma.offset() as u64,
                        ));
                        break;
                    }
                }
            }
        }
    });
    anchor
}

/// File-offset classifier for the windows documented on musl_anchor.
/// Returns (wrap, ng, hook, lckhlp) membership as a packed u8.
#[inline]
pub fn musl_off_class(anchor: (u64, u64), x: u64) -> u8 {
    let Some(off) = x.checked_sub(anchor.0).map(|d| d + anchor.1) else {
        return 0;
    };
    if (0x129db0..0x12a4b8).contains(&off) {
        1
    } else if (0xb9000..0xbc000).contains(&off) {
        2
    } else if (0x12ab00..0x12b500).contains(&off) {
        3
    } else if (0x115b40..0x115e00).contains(&off) {
        4
    } else {
        0
    }
}
pub fn malloc_holder_scan(tgid: u32, word: u64) {
    use core::fmt::Write as _;
    #[cfg(feature = "x86_64")]
    const FUTEX_SYSNO: u64 = 202;
    #[cfg(not(feature = "x86_64"))]
    const FUTEX_SYSNO: u64 = 0;
    let mut w = crate::debug::backtrace::ConsoleWriter::new();
    let _ = writeln!(w, "MHUNT tgid={} word={:#x}:", tgid, word);
    let mut rows = 0u32;
    let mut waiters = 0u32;
    let mut verdict_recursive: Option<u64> = None;
    let mut verdict_stuck: Option<(u64, u64, u64)> = None;
    let musl = musl_anchor(tgid);
    crate::sched::for_each_task_try(|t| {
        if rows >= 24 {
            return;
        }
        // SAFETY: pid-hash walk contract; reads confined to pt-regs and
        // the task's own user pages.
        let tk = crate::sched::edges::task_shared(t);
        if tk.tgid() as u32 != tgid {
            return;
        }
        let Some(top) = tk.kernel_stack_top_checked() else {
            return;
        };
        #[cfg(feature = "x86_64")]
        let (sys, a0, rsp) = {
            let regs = crate::sched::edges::pt_regs_at_top(top);
            { (regs.orig_rax, regs.rdi, regs.rsp) }
        };
        #[cfg(not(feature = "x86_64"))]
        let (sys, a0, rsp) = (0u64, 0u64, 0u64);
        if rsp == 0 || rsp > 0x7fff_ffff_ffff {
            return;
        }
        let on_word = sys == FUTEX_SYSNO && a0 == word;
        if on_word {
            waiters += 1;
        }
        let mut wrap_hits: [u64; 3] = [0; 3];
        let mut ng_hits: [u64; 2] = [0; 2];
        let mut hook_hits: [u64; 2] = [0; 2];
        let mut nw = 0usize;
        let mut nn = 0usize;
        let mut nh = 0usize;
        // 4096 words (32 KB) — the proven reader-scan window depth.
        for i in 0..4096u64 {
            let va = rsp + 8 * i;
            if va & 0xfff > 0xff8 {
                continue; // page-cross split — skip
            }
            let lo = crate::sync::edges::read_u32_via_task(t, va as usize).unwrap_or(0) as u64
                | ((crate::sync::edges::read_u32_via_task(t, va as usize + 4).unwrap_or(0) as u64) << 32);
            let cls = musl.map(|a| musl_off_class(a, lo)).unwrap_or(0);
            if cls == 1 {
                if nw < 3 {
                    wrap_hits[nw] = lo;
                }
                nw += 1;
            } else if cls == 2 {
                if nn < 2 {
                    ng_hits[nn] = lo;
                }
                nn += 1;
            } else if cls == 3 {
                if nh < 2 {
                    hook_hits[nh] = lo;
                }
                nh += 1;
            }
        }
        if nw == 0 && nn == 0 {
            return;
        }
        rows += 1;
        let comm = tk.comm();
        let name = core::str::from_utf8(&comm[..])
            .unwrap_or("")
            .trim_end_matches('\0');
        let _ = writeln!(
            w,
            "  MHUNT-ROW tid={} comm='{}' sys={} a0={:#x} on_word={} wrap={} [+{:#x},{:#x},{:#x}] ng={} [+{:#x},{:#x}] hook={} [+{:#x},{:#x}]",
            tk.pid(),
            name,
            sys,
            a0,
            on_word,
            nw,
            wrap_hits[0],
            wrap_hits[1],
            wrap_hits[2],
            nn,
            ng_hits[0],
            ng_hits[1],
            nh,
            hook_hits[0],
            hook_hits[1],
        );
        if on_word && nw >= 2 && verdict_recursive.is_none() {
            verdict_recursive = Some(tk.pid() as u64);
        }
        if !on_word && verdict_stuck.is_none() {
            verdict_stuck = Some((tk.pid() as u64, sys, a0));
        }
    });
    match (verdict_recursive, verdict_stuck) {
        (Some(tid), _) => {
            let _ = writeln!(w, "MHUNT-VERDICT recursive-holder tid={} (>=2 WRAP frames while parked on __malloc_lock)", tid);
        }
        (None, Some((tid, sys, a0))) => {
            let _ = writeln!(w, "MHUNT-VERDICT stuck-holder tid={} sys={} a0={:#x} (allocator frames while parked OFF the lock)", tid, sys, a0);
        }
        (None, None) => {
            let _ = writeln!(w, "MHUNT-VERDICT none: all allocator-frame threads are single-frame waiters; thread-side holders acquitted (holder exited holding)");
        }
    }
    let _ = writeln!(w, "MHUNT end rows={} waiters_on_word={}", rows, waiters);
    // 120th (cotask-decode): the standing-word adoption is the LATE arm
    // of the same hunt the early trigger (do_futex CTD-EARLY) starts at
    // first-waiter +2 s; ctd_decode self-latches once per tgid so the
    // late call is a no-op when the early one already ran, and the
    // backstop when the early window missed (boot without fuxstuck, or
    // a wedge whose waiters never cross the >=2-waiter early gate).
    ctd_decode(tgid, word, "L");
}

/// 120th (cotask-decode): FFRT CoTask saved-stack decoder for the
/// malloc-lock wedge. The 118th proved foundation's __malloc_lock
/// (0x3fbf13e6a8, ld-musl fixed base) latches held-forever with the
/// low count climbing 1:1 with parked waiters, no unlocking write, no
/// wake attempt, and NO thread carrying allocator frames — the open
/// hypotheses are (a) a suspended FFRT coroutine holding through a
/// yield, (b) a holder that exited holding, (c) a holder descheduled
/// mid-critical-section in a state no prior instrument names (page
/// fault inside mallocng, signal-handler recursion). This decoder runs
/// the full structural pass ONCE per tgid at the earliest wedge signal:
///
///  Phase T — every same-tgid thread: syscall, park uaddr, USER RIP
///    (pt_regs) classified by module. A thread faulting INSIDE the
///    allocator (RIP in mallocng/wrapper code, no syscall — the IO-stuck
///    or demand-paging-stuck holder shape) is named here; prior taskdump
///    rows only printed the syscall.
///  Phase W — every worker's ExecuteCtx (musl TSD scan, the oh68
///    contract): ctx, ctx->task, task label, ThreadWait word ctx+224.
///    The ctx pointers are also the heap anchors for Phase C.
///  Phase C — CoTask heap sweep over anchor-derived windows (each ctx
///    +-1.5 MB merged; the 118th slab sweep anchored on the ld-musl
///    mapping itself and never reached foundation's 0x2aab... arena).
///    Structural shape (BuildID-verified layouts, libffrt bb6920ed):
///      CoTask: type@0x18 in 0..=4 (ffrt task types), gid@0x20 small,
///        preStatus@0x30/curStatus@0x34 (uint8 enums, cur<=11),
///        createTime@0x60, executeTime@0x68, fromTid@0x70, label@0xd8
///        (libc++ SSO or long), we@0x100 (WaitEntry: ring links +0x8,
///        task@0x20), wue@0x128 (WaitUntilEntry*: status@+0x30,
///        deadline@+0x38), coRoutine@0x130, runningTid@0x140,
///        threadMode_@0x1a9; QueueTask adds handler_@0x1b8,
///        nextTask_@0x1d8.
///      CoRoutine: status@0 (0=uninit 1=not_finish 2=running), task@0x10
///        backref, fiber RSP@+0x48 RIP@+0x50, stkMem.size@0x68,
///        stkMem.magic@0x70 == 0x7bcdabcdabcdabcd (the shape test),
///        stack [co+0x78, co+0x78+size).
///    Every suspended CoTask (saved RIP not at libffrt's context_entry
///    trampoline, file offset 0x86a24 = queued-fresh) prints label +
///    saved RIP/RSP as module file offsets plus a walked stack; any
///    stack word EQUAL to the malloc word (W!) or inside the ld-musl
///    allocator/lock-helper VA ranges (A!) flags a holder candidate,
///    which the verdict line names. TaskStatus strings from
///    ffrt types.h: 0 PND 1 ENQ 2 DEQ 3 SUB 4 RDY 5 POP 6 EXE 7 THB
///    (THREAD_BLOCK) 8 CRB (COROUTINE_BLOCK) 9 FIN 10 WRS 11 CAN.
///
/// All prints are SHORT self-contained rows (the 118th's single-line
/// OH68 dump was garbled beyond recovery by concurrent census printers
/// on the same wedge). Cost: ~30 tasks x (2 walks + 64-word TSD scan)
/// + sweep budget 500k single-word reads — the proven reader-scan class
/// (for_each_task_try, no pid-bucket locks held). x86_64-only content.
pub fn ctd_decode(tgid: u32, word: u64, tag: &str) {
    use core::fmt::Write as _;
    use core::sync::atomic::Ordering::Relaxed;
    if tgid == 0 {
        return;
    }
    // once per tgid (the early arm carries the freshest holder state;
    // re-runs would only re-print the same frozen graph). ctf1 live
    // fire: the OLD single global slot was eaten by hilogd's benign
    // 2 s boot-contention at 21.9 s, so foundation's trigger 0.3 s
    // later decoded nothing — per-tgid slots now (16; overflow falls
    // back to skip, the census late arm still prints for latecomers).
    const DONE_SLOTS: usize = 16;
    static DONE_TGIDS: [core::sync::atomic::AtomicU32; DONE_SLOTS] =
        [const { core::sync::atomic::AtomicU32::new(0) }; DONE_SLOTS];
    let mut claimed = false;
    for i in 0..DONE_SLOTS {
        let s = DONE_TGIDS[i].load(Relaxed);
        if s == tgid {
            return;
        }
        if s == 0 && !claimed {
            claimed = DONE_TGIDS[i]
                .compare_exchange(0, tgid, Relaxed, Relaxed)
                .is_ok();
            if !claimed {
                // lost the race and it wasn't us — recheck this slot
                if DONE_TGIDS[i].load(Relaxed) == tgid {
                    return;
                }
            }
        }
    }
    if !claimed {
        return;
    }
    let mut w = crate::debug::backtrace::ConsoleWriter::new();
    let _ = writeln!(
        w,
        "CTD-HEAD {} tgid={} word={:#x} jif={}",
        tag,
        tgid,
        word,
        crate::drivers::timer::get_jiffies()
    );
    if cfg!(not(target_arch = "x86_64")) {
        let _ = writeln!(w, "CTD-END (x86_64-only)");
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // Phase 0: any same-tgid root (address spaces are shared).
        let mut root: u64 = 0;
        crate::sched::for_each_task_try(|task| {
            if root != 0 {
                return;
            }
            // SAFETY: diagnostic read under the for_each_task contract.
            let tk = crate::sched::edges::task_shared(task);
            if tk.tgid() as u32 != tgid {
                return;
            }
            if let Some(aspace) = tk.address_space_arc() {
                root = aspace.root_ppn();
            }
        });
        if root == 0 {
            let _ = writeln!(w, "CTD-END no-root");
            return;
        }
        let rd = |va: u64| -> Option<u64> { rd_word(root, va) };
        let rd32at = |va: u64| -> Option<u32> {
            rd(va & !7).map(|w| (w >> ((va & 4) * 8)) as u32)
        };
        // Phase 1: exec-VMA table (module classifier). 96 entries (was
        // 48 — ctf7: foundation maps more than 48 exec VMAs and the
        // cap lost libffrt, so CoYield rips printed as `?`), one
        // task's map (all threads share it).
        let mut exec_vmas: alloc::vec::Vec<(u64, u64, u64, alloc::string::String)> =
            alloc::vec::Vec::new();
        crate::sched::for_each_task_try(|task| {
            if !exec_vmas.is_empty() {
                return;
            }
            // SAFETY: diagnostic read under the for_each_task contract.
            let tk = crate::sched::edges::task_shared(task);
            if tk.tgid() as u32 != tgid {
                return;
            }
            if let Some(aspace) = tk.address_space_arc() {
                if let Some(mgr) = aspace.vma_try_read() {
                    for vma in mgr.iter() {
                        if vma.flags().is_executable()
                            && exec_vmas.len() < 96
                        {
                            let name = aspace
                                .try_get_vma_file(vma.start().as_usize())
                                .map(|f| f.path())
                                .unwrap_or_default();
                            let base: alloc::string::String = name
                                .rsplit('/')
                                .next()
                                .unwrap_or("-")
                                .chars()
                                .take(28)
                                .collect();
                            exec_vmas.push((
                                vma.start().as_usize() as u64,
                                vma.end().as_usize() as u64,
                                vma.offset() as u64,
                                base,
                            ));
                        }
                    }
                }
            }
        });
        let word_off = |x: u64| -> Option<(usize, u64)> {
            for (i, &(s, e, f, _)) in exec_vmas.iter().enumerate() {
                if x >= s && x < e {
                    return Some((i, x - s + f));
                }
            }
            None
        };
        // libffrt's vma index + the ld-musl vma index (name match; the
        // OH image maps each exactly once per process).
        let mut ffrt_ix = usize::MAX;
        let mut musl_ix = usize::MAX;
        for (i, &(_, _, _, ref n)) in exec_vmas.iter().enumerate() {
            if n.starts_with("libffrt") && ffrt_ix == usize::MAX {
                ffrt_ix = i;
            }
            if n.starts_with("ld-musl") && musl_ix == usize::MAX {
                musl_ix = i;
            }
        }
        for (i, &(s, e, f, ref n)) in exec_vmas.iter().enumerate() {
            let _ = writeln!(w, "CTD-VMA v{}={:#x}-{:#x}/{:#x}/{}", i, s, e, f, n);
        }
        // ld-musl allocator frame classifier — 120th CORRECTION #2: the
        // old MUSL_BASE(0x3fbf_0000_0000)+window form was 256x above
        // the real mapping and never matched (see musl_anchor doc).
        // Classify by FILE OFFSET through this decode's own VMA table
        // (musl_ix); windows are BuildID-pinned ELF vaddrs - 0x1000.
        let musl_off = |x: u64| -> Option<u64> {
            match word_off(x) {
                Some((m, o)) if m == musl_ix => Some(o),
                _ => None,
            }
        };
        let in_alloc = |x: u64| -> bool {
            match musl_off(x) {
                Some(o) => {
                    (0x129db0..0x12a4b8).contains(&o)  // WRAP wrappers
                        || (0xb9000..0xbc000).contains(&o)  // NG internals
                        || (0x12ab00..0x12b500).contains(&o) // HOOK cluster
                }
                None => false,
            }
        };
        let in_lckhlp = |x: u64| -> bool {
            matches!(musl_off(x), Some(o) if (0x115b40..0x115e00).contains(&o))
        };
        // Phase T + W: thread table and worker ctx sweep in ONE pass
        // (both walk the same task set; ctx discovery also collects the
        // Phase C anchors). Thread rows print FIRST (holder-nameable
        // even if the sweep later trips its budget).
        let mut anchors: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
        let mut nthreads = 0u32;
        let mut alloc_rip_tids: alloc::vec::Vec<(u32, u64)> = alloc::vec::Vec::new();
        crate::sched::for_each_task_try(|task| {
            if nthreads >= 40 {
                return;
            }
            // SAFETY: diagnostic read under the for_each_task contract;
            // reads confined to pt-regs, TLS and the task's own pages.
            let tk = crate::sched::edges::task_shared(task);
            if tk.tgid() as u32 != tgid {
                return;
            }
            nthreads += 1;
            let tid = tk.pid() as u32;
            let comm = tk.comm();
            let name = core::str::from_utf8(&comm[..])
                .unwrap_or("")
                .trim_end_matches('\0');
            let Some(top) = tk.kernel_stack_top_checked() else {
                return;
            };
            let regs = crate::sched::edges::pt_regs_at_top(top);
            let (sys, a0, rip) =
                { (regs.orig_rax, regs.rdi, regs.rip) };
            let ripoff = match word_off(rip) {
                Some((m, o)) => alloc::format!("v{}+{:#x}", m, o),
                None => alloc::string::String::from("?"),
            };
            let mut flags = alloc::string::String::new();
            if in_alloc(rip) || in_lckhlp(rip) {
                let _ = write!(flags, " ALLOC-RIP");
                alloc_rip_tids.push((tid, rip));
            }
            if sys == 202 && a0 != 0 && (a0 as u64 >> 47) == 0 && a0 as u64 > 0x1000 {
                // heap-class park words anchor Phase C into the C++
                // object arena (the ld-musl word itself is not heap).
                if (a0 as u64) >= 0x1000_0000_0000 && (a0 as u64) < 0x7f00_0000_0000 {
                    anchors.push(a0 as u64);
                }
            }
            let _ = writeln!(
                w,
                "CTD-THR tid={} '{}' sys={} a0={:#x} rip={:#x}@{}{}",
                tid,
                name,
                sys,
                a0,
                rip,
                ripoff,
                flags
            );
            // Phase W: this thread's ExecuteCtx (TSD scan, oh68 key
            // cache). Thread-mode tasks (ctx->task set while parked
            // inside Execute()) carry the task identity here.
            let fs = tk.thread().fs_base;
            let ctx = oh68_ctx_of(root, fs, tid);
            if ctx != 0 {
                let taskp = rd(ctx + 16).unwrap_or(0);
                let (gid, ty, cur, lbl) = if taskp > 0x1000 && (taskp >> 47) == 0 {
                    (
                        rd(taskp + 0x20).unwrap_or(0),
                        rd32at(taskp + 0x18).unwrap_or(0xffff),
                        (rd(taskp + 0x30).unwrap_or(0) >> 32) & 0xff,
                        ctd_label(&rd, taskp + 0xd8),
                    )
                } else {
                    (0, 0xffff, 0xff, alloc::string::String::new())
                };
                let _ = writeln!(
                    w,
                    "CTD-WRK tid={} ctx={:#x} task={:#x} gid={:#x} ty={} cur={} lbl=\"{}\" parkw={:#x}",
                    tid,
                    ctx,
                    taskp,
                    gid,
                    ty,
                    cur,
                    lbl,
                    rd(ctx + 224).unwrap_or(0)
                );
                anchors.push(ctx);
                if taskp > 0x1000 && (taskp >> 47) == 0 {
                    anchors.push(taskp);
                }
            }
        });
        let _ = writeln!(w, "CTD-THREADS n={}", nthreads);
        let otask = OH68_OWNER_TASK.load(Relaxed);
        if otask > 0x1000 && (otask >> 47) == 0 {
            // the acquire-time latch (process-blind — validate it belongs
            // to THIS tgid by page-table reachability before anchoring)
            if rd(otask + 0x20).is_some() {
                let _ = writeln!(
                    w,
                    "CTD-OTASK latch={:#x} (cross-process latch, reachable)", otask
                );
                anchors.push(otask);
            }
        }
        // Phase C: CoTask sweep over merged anchor windows.
        anchors.sort_unstable();
        anchors.dedup();
        const WIN: u64 = 0x180000; // +-1.5 MB
        let mut wins: alloc::vec::Vec<(u64, u64)> = alloc::vec::Vec::new();
        for &a in anchors.iter() {
            if a < 0x1000 || (a >> 47) != 0 {
                continue;
            }
            // skip the fixed loader mapping (not a CoTask arena)
            if a >= 0x3fbf_0000_0000 && a < 0x3fbf_4000_0000 {
                continue;
            }
            let (lo, hi) = (a.saturating_sub(WIN), a + WIN);
            match wins.last_mut() {
                Some(last) if lo <= last.1 => {
                    if hi > last.1 {
                        last.1 = hi;
                    }
                }
                _ => wins.push((lo, hi)),
            }
            if wins.len() >= 4 {
                break;
            }
        }
        // ctf1 live fire: 500k words exhausted inside the second 3 MB
        // anchor window (cts=0, budget_left=0) — hilogd's arena walk
        // never finished. 2M words covers all four merged windows.
        let mut budget: u64 = 2_000_000;
        let mut found = 0u32;
        let mut suspended_n = 0u32;
        let mut holder_n = 0u32;
        for &(lo, hi) in wins.iter() {
            if budget == 0 || found >= 40 {
                break;
            }
            let _ = writeln!(w, "CTD-SWEEP win={:#x}-{:#x}", lo, hi);
            let mut base = lo;
            while base < hi && budget > 0 && found < 40 {
                budget -= 1;
                // type@gid window: one read at +0x18 covers type(4)+pad;
                // most words fail here.
                let Some(w18) = rd(base + 0x18) else {
                    base += 8;
                    continue;
                };
                let ty = w18 as u32;
                if ty > 4 {
                    base += 8;
                    continue;
                }
                let gid = match rd(base + 0x20) {
                    Some(g) if (1..=0x400000).contains(&g) => g,
                    _ => {
                        base += 8;
                        continue;
                    }
                };
                let co = match rd(base + 0x130) {
                    Some(c) if c > 0x1000 && (c >> 47) == 0 => c,
                    _ => {
                        base += 8;
                        continue;
                    }
                };
                // CoRoutine stkMem magic — the strong shape test.
                if rd(co + 0x70) != Some(0x7bcd_abcd_abcd_abcd) {
                    base += 8;
                    continue;
                }
                let w30 = rd(base + 0x30).unwrap_or(0);
                let cur = (w30 >> 32) & 0xff;
                let pre = w30 & 0xff;
                if cur > 11 || pre > 11 {
                    base += 8;
                    continue;
                }
                found += 1;
                let label = ctd_label(&rd, base + 0xd8);
                let rsp = rd(co + 0x48).unwrap_or(0);
                let rip = rd(co + 0x50).unwrap_or(0);
                let stk_sz = rd(co + 0x68).unwrap_or(0).min(0x1800);
                let ripoff = match word_off(rip) {
                    Some((m, o)) => alloc::format!("v{}+{:#x}", m, o),
                    None => alloc::string::String::from("?"),
                };
                // queued-fresh: saved RIP at libffrt context_entry.
                let fresh = match word_off(rip) {
                    Some((m, o)) if m == ffrt_ix && o == 0x86a24 => true,
                    _ => false,
                };
                let wue = rd(base + 0x128).unwrap_or(0);
                let rtid = rd(base + 0x140).unwrap_or(0);
                let thr_m = rd(base + 0x1a9).map(|v| v & 0xff).unwrap_or(0xff);
                let _ = writeln!(
                    w,
                    "CTD-CT tp={:#x} g{:#x} ty{} cur{}(pre{}) ct={} ex={} ft={} rtid={} thrM={} wue={:#x} rip={}{} lbl=\"{}\"",
                    base,
                    gid,
                    ty,
                    cur,
                    pre,
                    rd(base + 0x60).unwrap_or(0),
                    rd(base + 0x68).unwrap_or(0),
                    rd32at(base + 0x70).unwrap_or(0xffff),
                    rtid,
                    thr_m,
                    wue,
                    ripoff,
                    if fresh { " FRESH" } else { "" },
                    label
                );
                if fresh || rsp == 0 || (rsp >> 47) != 0 || rsp & 7 != 0 {
                    base += 8;
                    continue;
                }
                suspended_n += 1;
                // saved-stack walk: every exec-VMA word is a candidate
                // return address; W! = malloc-word data ref, A! =
                // allocator code frame. Also flag the saved RIP itself.
                let mut frames: alloc::vec::Vec<(usize, u64)> = alloc::vec::Vec::new();
                let mut wrefs = 0u32;
                let mut aframes: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
                let lo_stk = co + 0x78;
                let hi_stk = co + 0x78 + stk_sz;
                let top = (rsp + 0x1800).min(hi_stk);
                if rsp >= lo_stk {
                    let mut va = rsp;
                    while va < top {
                        if let Some(x) = rd(va) {
                            if x == word {
                                wrefs += 1;
                            } else if in_alloc(x) || in_lckhlp(x) {
                                if aframes.len() < 6 {
                                    aframes.push(
                                        musl_off(x).unwrap_or(0),
                                    );
                                }
                            } else if let Some((m, o)) = word_off(x) {
                                if frames.len() < 20 {
                                    frames.push((m, o));
                                }
                            }
                        }
                        va += 8;
                    }
                }
                let rip_alloc = in_alloc(rip) || in_lckhlp(rip);
                let mut fs = alloc::string::String::new();
                for (m, o) in frames.iter() {
                    let _ = write!(fs, " v{}:{:#x}", m, o);
                }
                if !aframes.is_empty() || rip_alloc || wrefs > 0 {
                    let _ = write!(fs, " W!={} A!=+{:x?}", wrefs, aframes);
                    if rip_alloc {
                        let _ = write!(fs, " RIPALLOC");
                    }
                }
                let _ = writeln!(
                    w,
                    "CTD-ST tp={:#x} rsp={:#x} rip={:#x} st={}{}",
                    base,
                    rsp,
                    rip,
                    rd32at(co).unwrap_or(0xffff),
                    fs
                );
                // resumer structures: the we ring (which sync object's
                // waiter list this task is on) and the wue timeout state
                // (status INIT + long-past deadline = the delayed-worker
                // never fired; the offline pass compares against boot
                // steady-clock ns).
                let wen = rd(base + 0x108).unwrap_or(0);
                if wen != 0 && (wen >> 47) == 0 && wen != base + 0x100 {
                    let mut ring = alloc::string::String::new();
                    let mut cur = wen;
                    let mut hops = 0u32;
                    while hops < 8 {
                        let _ = write!(ring, " {:#x}", cur);
                        match rd(cur + 0x8) {
                            Some(nx) if nx != 0 && (nx >> 47) == 0 && nx != base + 0x100 => {
                                cur = nx;
                                hops += 1;
                            }
                            _ => break,
                        }
                    }
                    let _ = writeln!(w, "CTD-WE tp={:#x} ring:{}", base, ring);
                }
                if wue > 0x1000 && (wue >> 47) == 0 {
                    let _ = writeln!(
                        w,
                        "CTD-WUE tp={:#x} wue={:#x} status={} dl={:#x}",
                        base,
                        wue,
                        rd32at(wue + 0x30).unwrap_or(0xffff),
                        rd(wue + 0x38).unwrap_or(0)
                    );
                }
                // QueueTask: the SQ that owns this task is its resumer.
                if ty == 3 {
                    let handler = rd(base + 0x1b8).unwrap_or(0);
                    if handler > 0x1000 && (handler >> 47) == 0 {
                        let queue = rd(handler + 8).unwrap_or(0);
                        if queue > 0x1000 && (queue >> 47) == 0 {
                            let _ = writeln!(
                                w,
                                "CTD-QT tp={:#x} h={:#x} q={:#x} active={} mapsz={} nxt={:#x} qname=\"{}\"",
                                base,
                                handler,
                                queue,
                                rd(queue + 78).unwrap_or(0) & 0xff,
                                rd(queue + 96).unwrap_or(0),
                                rd(base + 0x1d8).unwrap_or(0),
                                ctd_label(&rd, queue + 0xc8)
                            );
                        }
                    }
                }
                if rip_alloc || (!aframes.is_empty() && wrefs > 0) {
                    holder_n += 1;
                    let _ = writeln!(
                        w,
                        "CTD-HOLDER tp={:#x} gid={:#x} lbl=\"{}\" rip={} wrefs={} aframes={:?}",
                        base,
                        gid,
                        label,
                        ripoff,
                        wrefs,
                        aframes
                    );
                }
                base += 8;
            }
        }
        let _ = writeln!(
            w,
            "CTD-END {} tgid={} threads={} cts={} susp={} holders={} wins={} budget_left={}",
            tag,
            tgid,
            nthreads,
            found,
            suspended_n,
            holder_n,
            wins.len(),
            budget
        );
        for &(tid, rip) in alloc_rip_tids.iter() {
            let _ = writeln!(
                w,
                "CTD-ALLOCRIP tid={} rip={:#x} (thread executing allocator code, no syscall)",
                tid,
                rip
            );
        }
    }
}

/// 120th (cotask-decode): libc++ std::string decode at `va` — SSO
/// (size in byte0>>1, chars at +1) or long form (size@+8, ptr@+16).
/// Bounded 64 bytes; the label identifies the FFRT task (queue names,
/// sq_collect lambdas, service entry labels).
#[cfg(feature = "x86_64")]
fn ctd_label(
    rd: &dyn Fn(u64) -> Option<u64>,
    va: u64,
) -> alloc::string::String {
    let w0 = match rd(va) {
        Some(v) => v,
        None => return alloc::string::String::new(),
    };
    let mut out: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
    if w0 & 1 == 0 {
        let n = ((w0 & 0xff) >> 1) as usize;
        if n > 0 && n <= 22 {
            let w1 = rd(va + 8).unwrap_or(0);
            let w2 = rd(va + 16).unwrap_or(0);
            let buf = [w0, w1, w2];
            for i in 1..=n {
                let b = ((buf[i / 8] >> (8 * (i % 8))) & 0xff) as u8;
                if !(0x20..0x7f).contains(&b) {
                    return alloc::string::String::new();
                }
                out.push(b);
            }
        }
    } else {
        let size = rd(va + 8).unwrap_or(0);
        let ptr = rd(va + 16).unwrap_or(0);
        if size <= 64 && (ptr >> 47) == 0 && ptr > 0x1000 {
            for i in 0..size as u64 {
                match rd(ptr + i).map(|x| (x & 0xff) as u8) {
                    Some(b) if (0x20..0x7f).contains(&b) => out.push(b),
                    _ => break,
                }
            }
        }
    }
    alloc::string::String::from(core::str::from_utf8(&out).unwrap_or(""))
}

/// sc138 (Session Q): display path for a File that may be a memfd —
/// `File::path()` prints "anon_inode:[<ino>]" for the pathless files;
/// resolve <ino> through the memfd name registry (recorded at
/// memfd_create) so APPFD/APPMAP can name the engine libs the children
/// map through memfds ("anon_inode:[17] memfd:libXXX").
fn probe_file_path(f: &crate::fs::file::File) -> alloc::string::String {
    let p = f.path();
    if let Some(rest) = p.strip_prefix("anon_inode:[") {
        if let Some(num) = rest.strip_suffix(']') {
            if let Ok(ino) = num.parse::<u64>() {
                if let Some(name) = crate::fs::memfd::memfd_name_by_ino(ino) {
                    return alloc::format!("{} memfd:{}", p, name);
                }
            }
        }
    }
    p
}

/// sc139 (Session Q): call-site-validated stack scan for the parked
/// child. sc138 killed BOTH candidate "caller" slots as stale decoys
/// (slot[1] resolved into libc++ string::assign — data, not code flow;
/// slot[12] points into a zero page), so the cond's true caller chain
/// is still unnamed. This pass keeps a stack qword only when the bytes
/// Public shim for the exit-path forensics (process/exit.rs): walk the
/// DYING thread's user stack — its frames are intact at do_exit time.
/// SAFETY: caller guarantees `task` is the current, still-live task.
pub fn apppark_rets_public(task: *const Task) {
    apppark_rets(task)
}

/// IMMEDIATELY BEFORE it decode as a call instruction — `E8 rel32`
/// (v-5) or `FF D0-D7` call-reg (v-2) — the cheap x86-64 signature of
/// a real return address. Slots surviving that check are the real
/// frames. SAFETY: `task` live; diagnostic reads through its tables.
fn apppark_rets(task: *const Task) {
    let tk = crate::sched::edges::task_shared(task);
    // Stack-freed guard (KILLDUMP census race class): nothing to walk
    // without a live stack.
    let Some(top) = tk.kernel_stack_top_checked() else {
        return;
    };
    #[cfg(feature = "x86_64")]
    let rsp = {
        let regs = crate::sched::edges::pt_regs_at_top(top);
        regs.rsp as usize
    };
    #[cfg(not(feature = "x86_64"))]
    let rsp = 0usize;
    if rsp == 0 {
        return;
    }
    // sc242 (leg-17): Arc-pin the foreign task's mm for the whole scan
    // (same unaccounted-borrow #GP family as rwfz_stack_frames).
    let Some(aspace_pin) = tk.address_space_arc() else { return };
    let aspace = aspace_pin.as_ref();
    let vmas = aspace.vma_read();
    let read_u64_at = |va: usize| -> Option<u64> {
        if va & 0xfff > 0xff8 {
            return None;
        }
        let lo = crate::sync::edges::read_u32_via_task(task, va)?;
        let hi = crate::sync::edges::read_u32_via_task(task, va + 4)?;
        Some(lo as u64 | ((hi as u64) << 32))
    };
    use core::fmt::Write;
    let mut out = alloc::string::String::new();
    let _ = write!(out, "APPPARK-RETS:");
    let mut found = 0u32;
    for i in 0..128u32 {
        if found >= 12 {
            break;
        }
        let Some(v) = read_u64_at(rsp + 8 * i as usize) else {
            continue;
        };
        if v < 0x1000 || v > 0x7fff_ffff_ffff {
            continue;
        }
        // Must land in some VMA (code or JIT — anon allowed here, the
        // call-site check filters garbage).
        let Some(vm) = vmas.find(crate::mm::page::VirtAddr::new(v as usize)) else {
            continue;
        };
        // 8 bytes ending at v: b[7] is the byte at v-1.
        let Some(w) = read_u64_at(v as usize - 8) else {
            continue;
        };
        let b = w.to_le_bytes();
        let is_call = b[3] == 0xE8 /* call rel32 ends at v */
            || (b[6] == 0xFF && (b[7] & 0xF8) == 0xD0) /* call reg */
            || (b[4] == 0xFF && (b[5] & 0xC7) == 0x05); /* call [rip+disp32]-ish */
        if !is_call {
            continue;
        }
        let _ = write!(
            out,
            " [{}]@{:#x}({:#x}-{:#x},off={:#x},b={:#018x})",
            i,
            v,
            vm.start().as_usize(),
            vm.end().as_usize(),
            vm.offset() + (v as usize - vm.start().as_usize()),
            read_u64_at(v as usize).unwrap_or(0)
        );
        found += 1;
    }
    if found == 0 {
        let _ = write!(out, " none");
    }
    // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
    crate::pr_warn!("{}", out);
}

/// 71st (70th item 2): RWFRZ dump emission goes through the taskdump
/// focus ring ("rwfz:" class) instead of direct pr_warn. ohw85 showed
/// the direct prints spliced MID-RECORD by the other CPU's census flood
/// (a ret[55]= line cut at 12 hex chars, tail lines lost), so the
/// second-lock caller chain of the frozen-word holder never reached the
/// serial. censusd drains the focus ring single-threaded and first.
/// Splits multi-line strings, chunks each line under the 240-byte
/// printk record cap (cutting at the last space when one is near).
/// `prio` routes to the "rwfza:" ring (drained before everything) —
/// reserved for the ADOPTION dump: ohw90 showed the shared focus class
/// gets flooded by the NBR-PARK mass latch, evicting the founder dump.
/// One user-stack frame line resolved to its covering VMA (Session F's
/// byte-match symbolization method). sc90: `scan_slots` parametrizes the
/// stack window (64 for per-task dumps; the recursion holder needs 256 —
/// its 16-deep chain with OH frame sizes sits ~1-2 KiB above rsp).
/// SAFETY: diagnostic walk of `task`'s tables; `task` live.
/// Cluster of futex waiters on one (uaddr, mm): how many, which tgid and
/// one sample task (for the page-table read).
struct WordCluster {
    uaddr: usize,
    mm: usize,
    tgid: u32,
    n: usize,
    sample: *mut Task,
}

fn waiter_clusters(min: usize) -> alloc::vec::Vec<WordCluster> {
    let mut out: alloc::vec::Vec<WordCluster> = alloc::vec::Vec::new();
    for b in HASH_HEADS.iter() {
        let h = b.lock_irqsave();
        let mut idx = h.head;
        'chain: while let Some(i) = idx {
            let (entry, next) = {
                let slot = WAITER_POOL[i].lock_irqsave();
                match slot.as_ref() {
                    Some(w) if !w.task.is_null() => {
                        let t = w.task;
                        let pid = crate::sched::edges::task_shared(t).pid();
                        let live = core::ptr::eq(
                            crate::sched::find_task_by_pid(pid),
                            t,
                        );
                        if live {
                            (
                                Some((w.key.uaddr, w.key.mm, crate::sched::edges::task_shared(t).tgid() as u32, t)),
                                w.next,
                            )
                        } else {
                            (None, w.next)
                        }
                    }
                    Some(w2) => (None, w2.next),
                    None => (None, None),
                }
            };
            if let Some((uaddr, mm, tgid, t)) = entry {
                if let Some(c) = out.iter_mut().find(|c| c.uaddr == uaddr && c.mm == mm) {
                    c.n += 1;
                } else {
                    out.push(WordCluster { uaddr, mm, tgid, n: 1, sample: t });
                }
            }
            match next {
                Some(nx) => idx = Some(nx),
                None => break 'chain,
            }
        }
        drop(h);
    }
    out.retain(|c| c.n >= min);
    out
}

/// musl-rwlock-shaped word: waiters bit set and a sane holder count
/// (writer-held 0x7fffffff excluded — that shape drains normally).
fn rwlock_frozen_shape(v: u32) -> bool {
    let readers = v & 0x7fffffff;
    v & 0x80000000 != 0 && readers >= 1 && readers < 0x40000000
}
/// sc82: one tgid's full park-stack dump (comm/state/syscall/rip + 8
/// byte-verified user-stack frames per thread). Pure diagnostics.
// Repatriated from the audited sync edges file (unsafe-home2): fully safe
// diagnostic/read helpers (INV-SY-5 wedged-lock reads, the printable
// user-string snapshot, INV-SY-7's lock-held cb-list rewire). Bodies
// verbatim; they keep calling the floor's audited rawspin_ref /
// read_bytes_via_task edges unchanged.

/// Printable snapshot of a NUL-terminated user string in `task`'s space.
pub fn read_cstr_via_task(task: *const Task, va: usize, max: usize) -> alloc::string::String {
    if va == 0 {
        return alloc::string::String::from("(null)");
    }
    let mut raw = alloc::vec![0u8; max];
    let n = read_bytes_via_task(task, va, &mut raw);
    let end = raw[..n].iter().position(|&b| b == 0).unwrap_or(n);
    let mut s = alloc::string::String::new();
    for &b in &raw[..end] {
        if (0x20..0x7f).contains(&b) {
            s.push(b as char);
        } else {
            s.push('.');
        }
    }
    s
}
