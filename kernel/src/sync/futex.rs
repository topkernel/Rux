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
            match remove_waiter(bucket_idx, waiter_idx, current) {
                // A waker took the waiter before the timer was armed: its
                // wake counts (we never slept for it).
                Unqueued::Woken => return 0,
                _ => {}
            }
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

        // Ownership guard: only act on the slot if it still belongs to us
        // (task pointer matches).
        let (mine, was_woken) = {
            let slot = WAITER_POOL[waiter_idx].lock_irqsave();
            match *slot {
                Some(ref w) => (w.task == current, w.woken),
                None => (false, false),
            }
        };
        if !mine {
            // Slot was recycled underneath us (should not happen now that
            // the waker never frees slots, but stay defensive).
            return 0;
        }
        if was_woken {
            // Woken: the waker unlinked us from the chain and left the
            // slot for us to free. The common path takes no bucket lock
            // (reference futex_unqueue: `q->lock_ptr == NULL`).
            {
                let mut slot = WAITER_POOL[waiter_idx].lock_irqsave();
                *slot = None;
            }
            release_waiter_slot(current);
            return 0;
        }

        // Not marked woken when we looked: take ourselves out. What the
        // wait ended with is decided there, under the bucket lock (see
        // remove_waiter). Reference parity (kernel/futex/waitwake.c
        // futex_wait, after futex_wait_queue): "If we were woken (and
        // unqueued), we succeeded, whatever" else is pending for the
        // task. A waker that took the waiter between the look above and
        // the lock has consumed a wake and counted it (FUTEX_WAKE
        // returned 1); classifying that wake by a pending signal (EINTR)
        // or by nothing (back to sleep) lost it, since no second wake
        // comes: LTP pidns31's checkpoint wait was interrupted by
        // SIGUSR1, the child's FUTEX_WAKE landed in that window, and the
        // parent slept on to its 10 s timeout.
        match remove_waiter(bucket_idx, waiter_idx, current) {
            Unqueued::Removed => {}
            // Taken by a waker: success, whatever else is pending.
            Unqueued::Woken | Unqueued::Gone => return 0,
        }

        // We took ourselves out (the slot is freed): the timer, then a
        // signal, then a spurious wake, in the reference's order.
        //
        // Timeout semantics (review 2R.9): if we were not woken and the
        // deadline has passed, this is a genuine ETIMEDOUT — returning
        // success here broke every timed waiter.
        // 63rd: absolute monotonic-ns deadlines.
        if let Some(dl) = deadline {
            if crate::drivers::timer::monotonic_ns_since_boot() >= dl {
                return -ETIMEDOUT as i64;
            }
        }
        if !crate::signal::signal_pending() {
            // Spurious: loop — re-check the value and sleep again.
            continue;
        }
        return -crate::errno::constants::EINTR as i64;
    }
}

/// Bookkeeping of a waiter slot freed by its own task (the woken path):
/// the occupancy counter and the residency flag the waker's unlink left
/// for the owner (see Task::futex_wait_enqueued).
fn release_waiter_slot(task: *mut Task) {
    // sc58: occupancy counter (paired with alloc_waiter).
    FUX_POOL_USED.fetch_sub(1, core::sync::atomic::Ordering::Relaxed);
    // INV-SCE-2: called for the running task on its own wait path.
    crate::sched::edges::task_shared(task).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
}

/// What the waiter's unlink found, decided under the bucket lock.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Unqueued {
    /// The waiter was still queued and this call took it out: the wait
    /// was ended by something else (a signal, the timer, a spurious
    /// wake). The slot is freed.
    Removed,
    /// A waker had taken the waiter: the wait succeeded. The slot is
    /// freed here too (the waker leaves it to the owner).
    Woken,
    /// The slot holds nothing of the caller's (freed or recycled
    /// underneath it).
    Gone,
}

/// Take the waiter `target_idx`, owned by `owner`, out of its hash chain
/// and say which of the three ways it went (see [`Unqueued`]).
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
///
/// The decision of what a wake was belongs here, under the bucket lock
/// (the reference's `futex_unqueue` returns 0 for a waiter the waker
/// already removed). A waiter missing from the chain it names was taken
/// by a waker: every waker sets `woken` and unlinks under the bucket
/// lock, before it wakes the task. That waiter's wake was counted by the
/// waker, so the waiter's wait succeeded; reading `woken` without the
/// lock and unlinking afterwards had a window between the two in which
/// the waiter was taken, and the wait was then classified by what else
/// was pending. The orphaned slot was never freed in that window either.
fn remove_waiter(bucket_idx: usize, target_idx: usize, owner: *mut Task) -> Unqueued {
    let mut b = bucket_idx;
    loop {
        let mut head = HASH_HEADS[b].lock_irqsave();

        // Revalidate under the bucket lock (futex_unqueue's lock_ptr
        // recheck-retry). Slot lock serializes against requeue's relink
        // writes to the same fields. A slot that is not the caller's has
        // nothing to remove (reference: q->lock_ptr == NULL case).
        let live = {
            let slot = WAITER_POOL[target_idx].lock_irqsave();
            match *slot {
                Some(ref w) if w.task == owner => w.bucket,
                _ => return Unqueued::Gone,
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
            return Unqueued::Removed;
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
        if found {
            return Unqueued::Removed;
        }
        // Not in the chain it names, with the lock held: a waker took it.
        // `woken` is stable under this lock (the wakers set it under the
        // bucket lock, before the unlink and the wake).
        let taken = {
            let slot = WAITER_POOL[target_idx].lock_irqsave();
            slot.as_ref().map(|w| w.woken).unwrap_or(false)
        };
        if taken {
            free_waiter(target_idx);
            // Residency flag: the waker's unlink left it set for the owner.
            crate::sched::edges::task_shared(owner).futex_wait_enqueued.store(false, core::sync::atomic::Ordering::Release);
            return Unqueued::Woken;
        }
        // Unreachable while the invariants hold (we held the bucket
        // the waiter itself says it is linked into): surface it, free the
        // orphan (nothing links to it) and report a wait that no waker
        // ended. Do not spin.
        // HOTPATH-PRINT: hunt-era diagnostic on a rare adjudication path (wedge/freeze class).
        crate::pr_warn!(
            "futex-remove-miss: slot {} bucket {} not in chain",
            target_idx,
            b
        );
        free_waiter(target_idx);
        return Unqueued::Removed;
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
    let r = do_futex(uaddr, op, val, timeout, uaddr2, 0, val3);
    r
}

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

// Unit-test seam (kernel/src/tests/futex_test.rs): the steps of the
// waiter's queued-state decision, each the same steps the wait, wake and
// requeue paths run, without opening the module's private state.

#[cfg(feature = "unit-test")]
pub(crate) mod test_support {
    //! The waiter's queued-state decision (kernel/src/tests/futex_test.rs):
    //! link a waiter of the running task into a chain, let a waker take
    //! it or a requeue move it, and read what the unlink step decides.

    use super::*;

    /// The wait path's insertion: a waiter of the running task at the
    /// tail of `bucket`'s chain. Returns its slot.
    pub fn queue_waiter(bucket: usize) -> usize {
        let owner = match crate::sched::current() {
            Some(t) => t as *mut Task,
            None => panic!("futex test_support: no current task"),
        };
        let idx = match alloc_waiter() {
            Some(i) => i,
            None => panic!("futex test_support: waiter pool full"),
        };
        {
            let mut slot = WAITER_POOL[idx].lock_irqsave();
            let w = match *slot {
                Some(ref mut w) => w,
                None => unreachable!("alloc_waiter reserved the slot"),
            };
            w.key = FutexKey::new(0, 0, 0);
            w.task = owner;
            w.bitset = FUTEX_BITSET_MATCH_ANY;
            w.woken = false;
            w.park_j = 0;
            w.bucket = bucket;
            w.next = None;
        }
        let mut head = HASH_HEADS[bucket].lock_irqsave();
        match head.tail {
            Some(t) => {
                let mut tslot = WAITER_POOL[t].lock_nested(&head.proof());
                if let Some(ref mut tw) = *tslot {
                    tw.next = Some(idx);
                }
                head.tail = Some(idx);
            }
            None => {
                head.head = Some(idx);
                head.tail = Some(idx);
            }
        }
        idx
    }

    /// What a waker does to a queued waiter under the bucket lock, minus
    /// the wake of its task (futex_wake_in_mm): `woken` set, the waiter
    /// unlinked, the slot left to its owner.
    pub fn waker_takes(bucket: usize, slot: usize) {
        let mut head = HASH_HEADS[bucket].lock_irqsave();
        let mut prev_idx: Option<usize> = None;
        let mut cur = head.head;
        while let Some(idx) = cur {
            let next = {
                let slot_g = WAITER_POOL[idx].lock_nested(&head.proof());
                match *slot_g {
                    Some(ref w) => w.next,
                    None => break,
                }
            };
            if idx == slot {
                {
                    let mut slot_g = WAITER_POOL[idx].lock_nested(&head.proof());
                    if let Some(ref mut w) = *slot_g {
                        w.woken = true;
                    }
                }
                if prev_idx.is_none() {
                    head.head = next;
                    if next.is_none() {
                        head.tail = None;
                    }
                } else if let Some(prev) = prev_idx {
                    let mut ps = WAITER_POOL[prev].lock_nested(&head.proof());
                    if let Some(ref mut pw) = *ps {
                        pw.next = next;
                    }
                    if next.is_none() {
                        head.tail = Some(prev);
                    }
                }
                return;
            }
            prev_idx = Some(idx);
            cur = next;
        }
        panic!("futex test_support: slot {} not in chain {}", slot, bucket);
    }

    /// What FUTEX_REQUEUE does to a waiter beyond its wake count: out of
    /// `from`'s chain, at the tail of `to`'s, with the bucket bookkeeping
    /// updated under both bucket locks (index order).
    pub fn requeue_moves(from: usize, to: usize, slot: usize) {
        let (lo, hi) = if from < to { (from, to) } else { (to, from) };
        let mut lo_g = HASH_HEADS[lo].lock_irqsave();
        let mut hi_g = HASH_HEADS[hi].lock_irqsave();
        let (src, dst) = if from < to { (&mut lo_g, &mut hi_g) } else { (&mut hi_g, &mut lo_g) };
        let mut prev_idx: Option<usize> = None;
        let mut cur = src.head;
        while let Some(idx) = cur {
            let next = {
                let slot_g = WAITER_POOL[idx].lock_irqsave();
                match *slot_g {
                    Some(ref w) => w.next,
                    None => break,
                }
            };
            if idx == slot {
                if prev_idx.is_none() {
                    src.head = next;
                    if next.is_none() {
                        src.tail = None;
                    }
                } else if let Some(prev) = prev_idx {
                    let mut ps = WAITER_POOL[prev].lock_irqsave();
                    if let Some(ref mut pw) = *ps {
                        pw.next = next;
                    }
                    if next.is_none() {
                        src.tail = Some(prev);
                    }
                }
                {
                    let mut slot_g = WAITER_POOL[idx].lock_irqsave();
                    if let Some(ref mut w) = *slot_g {
                        w.bucket = to;
                        w.next = None;
                    }
                }
                match dst.tail {
                    None => {
                        dst.head = Some(idx);
                        dst.tail = Some(idx);
                    }
                    Some(t) => {
                        let mut tslot = WAITER_POOL[t].lock_irqsave();
                        if let Some(ref mut tw) = *tslot {
                            tw.next = Some(idx);
                        }
                        dst.tail = Some(idx);
                    }
                }
                return;
            }
            prev_idx = Some(idx);
            cur = next;
        }
        panic!("futex test_support: slot {} not in chain {}", slot, from);
    }

    /// The unlink step of the waiter that owns `slot`.
    pub fn unqueue(bucket: usize, slot: usize) -> Unqueued {
        let owner = match crate::sched::current() {
            Some(t) => t as *mut Task,
            None => panic!("futex test_support: no current task"),
        };
        remove_waiter(bucket, slot, owner)
    }

    /// Whether `slot` still holds a waiter.
    pub fn slot_live(slot: usize) -> bool {
        let slot_g = WAITER_POOL[slot].lock_irqsave();
        slot_g.is_some()
    }

    /// Whether `bucket`'s chain links `slot`.
    pub fn chain_has(bucket: usize, slot: usize) -> bool {
        let head = HASH_HEADS[bucket].lock_irqsave();
        let mut cur = head.head;
        while let Some(idx) = cur {
            if idx == slot {
                return true;
            }
            let next = {
                let slot_g = WAITER_POOL[idx].lock_nested(&head.proof());
                match *slot_g {
                    Some(ref w) => w.next,
                    None => break,
                }
            };
            cur = next;
        }
        false
    }

    /// The slot at the head of `bucket`'s chain, and the one after it.
    pub fn chain_head(bucket: usize) -> (Option<usize>, Option<usize>) {
        let head = HASH_HEADS[bucket].lock_irqsave();
        let first = head.head;
        let second = match first {
            None => None,
            Some(f) => {
                let slot_g = WAITER_POOL[f].lock_nested(&head.proof());
                slot_g.as_ref().and_then(|w| w.next)
            }
        };
        (first, second)
    }
}
