//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
#![forbid(unsafe_code)]

//! cgroup v2 — unified hierarchy core (simplified Linux cgroup v2)
//!
//! systemd hard-depends on a writable cgroup v2 hierarchy mounted at
//! /sys/fs/cgroup; without it systemd fails at boot. This module owns the
//! hierarchy itself (CgroupNode tree + task membership); the cgroupfs
//! presentation layer lives in `fs::cgroup`.
//!
//! ## Design (Linux cgroup v2, simplified)
//!
//! - Single unified hierarchy rooted at `CGROUP_ROOT` (mounted as "cgroup2").
//! - `CgroupNode`: name / parent / children / level / task list / controller
//!   state. Directory create/remove maps to mkdir/rmdir on cgroupfs.
//! - Task membership is a raw `cgroup_ptr` in `Task` (Linux
//!   task_struct::cgroups analogue). `NULL` means "implicit root, no
//!   limits" — kernel threads and early boot tasks never attach.
//! - Three controllers:
//!   - **cpu**: cpu.max quota/period bandwidth. scheduler_tick charges one
//!     tick of runtime into every ancestor; crossing quota throttles the
//!     cgroup until the period rolls over. The CFS/RT pick paths skip
//!     throttled tasks.
//!   - **pids**: pids.max task-count ceiling checked in fork (EAGAIN).
//!   - **memory**: memory.max byte ceiling charged at mmap time (simplified
//!     RSS approximation: charge mapping length, uncharge at munmap/exit).
//!
//! ## Locking
//!
//! Every cgroup Spinlock (children / tasks / controllers) is taken with
//! `lock_irqsave()` — the cpu accounting walks run from the timer tick
//! (IRQ context), and a process-context `lock()` holder interrupted on the
//! same CPU would deadlock. Lock order is always parent → child.
//!
//! Runtime accounting uses plain atomics (no lock) for the pick-path
//! `task_throttled()` check, which runs under the scheduler GRQ lock.
//!
//! ## Lifetime
//!
//! CgroupNodes are NEVER freed: rmdir requires an empty cgroup and then
//! only unlinks it from the parent's map (`mem::forget` keeps the
//! allocation alive), so raw `cgroup_ptr`s in tasks and leaked
//! cgroupfs inodes can never dangle.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::process::task::Task;
use crate::sync::spinlock::Spinlock;

// ============================================================================
// Constants
// ============================================================================

/// Sentinel for "no limit" (Linux "max") in cpu.max / memory.max / pids.max.
pub const LIMIT_MAX: u64 = u64::MAX;

/// Default cpu.max period: 100 ms (Linux default, in ns here).
pub const DEFAULT_CPU_PERIOD_NS: u64 = 100_000_000;

/// One scheduler tick in ns (KERNEL_HZ ticks per second).
pub const CGROUP_TICK_NS: u64 = 1_000_000_000 / (crate::config::KERNEL_HZ as u64);

/// Controller bit flags (cgroup.controllers / cgroup.subtree_control).
pub const CTRL_CPU: u32 = 1 << 0;
pub const CTRL_MEMORY: u32 = 1 << 1;
pub const CTRL_PIDS: u32 = 1 << 2;

/// All controllers this kernel implements.
pub const ALL_CONTROLLERS: u32 = CTRL_CPU | CTRL_MEMORY | CTRL_PIDS;

/// Controller names in /proc-styles display order.
pub const CONTROLLER_NAMES: [&str; 3] = ["cpu", "memory", "pids"];

// ============================================================================
// Legacy memory-controller interface constants
// ============================================================================
//
// The OH reference kernel extends its memory controller (mm/memcg_control.c
// and mm/zswapd_control.c): the memory manager service stores a reclaim
// score and three reclaim ratios per cgroup, and the available-buffer
// targets system-wide. The names below are the reference's.

/// Largest app score `memory.app_score` accepts (MAX_APP_SCORE).
pub const MEMCG_MAX_APP_SCORE: u64 = 1000;

/// Largest ratio and refault threshold of `memory.zswapd_single_memcg_param`
/// (MAX_RATIO, in percent).
pub const MEMCG_MAX_RATIO: u32 = 100;

/// Values a new memory cgroup starts with (mem_cgroup_css_alloc).
pub const MEMCG_DEFAULT_APP_SCORE: u64 = 300;
pub const MEMCG_DEFAULT_MEM2ZRAM_RATIO: u32 = 60;
pub const MEMCG_DEFAULT_ZRAM2UFS_RATIO: u32 = 10;
pub const MEMCG_DEFAULT_REFAULT_THRESHOLD: u32 = 50;

// ============================================================================
// Controller state
// ============================================================================

/// Per-cgroup controller configuration.
///
/// `subtree_control` is the cgroup.subtree_control bitset (which controllers
/// are enabled FOR THE CHILDREN). The limit knobs are atomics so the timer
/// tick can read them without the enclosing Spinlock; the Spinlock still
/// serializes multi-field updates (e.g. cpu.max quota+period pairs).
pub struct CgroupControllers {
    /// Controllers enabled for children via cgroup.subtree_control.
    pub subtree_control: u32,

    /// cpu controller: bandwidth quota per period (ns; LIMIT_MAX = max).
    pub cpu_quota_ns: AtomicU64,
    /// cpu controller: period length (ns). Defaults to 100 ms.
    pub cpu_period_ns: AtomicU64,

    /// memory controller: memory.max in bytes (LIMIT_MAX = max).
    pub memory_max_bytes: AtomicU64,

    /// pids controller: pids.max task ceiling (LIMIT_MAX = max).
    pub pids_max: AtomicU64,

    /// memory controller, the reference's legacy interface: the reclaim
    /// score of the cgroup (memory.app_score) and the three values of
    /// memory.zswapd_single_memcg_param, as written. This kernel has no
    /// reclaim daemon that acts on them yet.
    pub memcg_app_score: AtomicU64,
    pub memcg_ub_mem2zram_ratio: AtomicU32,
    pub memcg_ub_zram2ufs_ratio: AtomicU32,
    pub memcg_refault_threshold: AtomicU32,
}

impl CgroupControllers {
    pub const fn new() -> Self {
        Self {
            subtree_control: 0,
            cpu_quota_ns: AtomicU64::new(LIMIT_MAX),
            cpu_period_ns: AtomicU64::new(DEFAULT_CPU_PERIOD_NS),
            memory_max_bytes: AtomicU64::new(LIMIT_MAX),
            pids_max: AtomicU64::new(LIMIT_MAX),
            memcg_app_score: AtomicU64::new(MEMCG_DEFAULT_APP_SCORE),
            memcg_ub_mem2zram_ratio: AtomicU32::new(MEMCG_DEFAULT_MEM2ZRAM_RATIO),
            memcg_ub_zram2ufs_ratio: AtomicU32::new(MEMCG_DEFAULT_ZRAM2UFS_RATIO),
            memcg_refault_threshold: AtomicU32::new(MEMCG_DEFAULT_REFAULT_THRESHOLD),
        }
    }
}

// ============================================================================
// Available-buffer targets (the reference's memory.avail_buffers file)
// ============================================================================

/// System-wide, not per cgroup, as in the reference: the three buffer
/// targets in pages, and the swap threshold in megabytes (the reference
/// keeps it in pages and prints megabytes; this reads the same).
static AVAIL_BUFFERS: AtomicU32 = AtomicU32::new(0);
static MIN_AVAIL_BUFFERS: AtomicU32 = AtomicU32::new(0);
static HIGH_AVAIL_BUFFERS: AtomicU32 = AtomicU32::new(0);
static FREE_SWAP_THRESHOLD_MB: AtomicU64 = AtomicU64::new(0);

/// The `memory.avail_buffers` write: "buffers min high swap_mb". The reference's
/// check: the minimum may exceed neither the target nor the high mark, and
/// the target may not exceed the high mark, except over a zero one.
pub fn set_avail_buffers(
    buffers: u32,
    min_buffers: u32,
    high_buffers: u32,
    swap_mb: u64,
) -> Result<(), i32> {
    let over = |value: u32, limit: u32| limit != 0 && value > limit;
    if over(min_buffers, buffers) || over(min_buffers, high_buffers) || over(buffers, high_buffers)
    {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    AVAIL_BUFFERS.store(buffers, Ordering::Release);
    MIN_AVAIL_BUFFERS.store(min_buffers, Ordering::Release);
    HIGH_AVAIL_BUFFERS.store(high_buffers, Ordering::Release);
    FREE_SWAP_THRESHOLD_MB.store(swap_mb, Ordering::Release);
    Ok(())
}

/// The `memory.avail_buffers` read: (buffers, min, high, swap_mb).
pub fn avail_buffers() -> (u32, u32, u32, u64) {
    (
        AVAIL_BUFFERS.load(Ordering::Acquire),
        MIN_AVAIL_BUFFERS.load(Ordering::Acquire),
        HIGH_AVAIL_BUFFERS.load(Ordering::Acquire),
        FREE_SWAP_THRESHOLD_MB.load(Ordering::Acquire),
    )
}

// ============================================================================
// Cgroup node
// ============================================================================

/// A node in the unified cgroup hierarchy.
///
/// Node lifetime: see module docs — nodes are never freed once created
/// (rmdir only unlinks), so `Arc<CgroupNode>` → raw pointer → `&'static`
/// reinterpretation is sound.
pub struct CgroupNode {
    /// Name of this cgroup (component name; "" for the root).
    pub name: String,
    /// Parent node (None for the root only).
    pub parent: Option<Arc<CgroupNode>>,
    /// Child cgroups, keyed by name (mkdir/rmdir on cgroupfs).
    pub children: Spinlock<BTreeMap<String, Arc<CgroupNode>>>,
    /// Depth from the root (root = 0).
    pub level: u32,
    /// PIDs of member tasks (leaf membership; ancestors see them via the
    /// subtree walk in `count_tasks_subtree`).
    pub tasks: Spinlock<Vec<u32>>,
    /// Controller configuration (limits + subtree_control).
    pub controllers: Spinlock<CgroupControllers>,

    // ---- cpu runtime accounting (atomics: touched from timer IRQ) ----
    /// Total cpu time consumed by this cgroup's tasks (ns), all periods.
    pub cpu_usage_total_ns: AtomicU64,
    /// cpu time consumed in the CURRENT period (ns).
    pub cpu_usage_period_ns: AtomicU64,
    /// sched_clock timestamp when the current period started (ns).
    pub cpu_period_start_ns: AtomicU64,
    /// Throttle flag: set when usage exceeds quota, cleared at rollover.
    pub cpu_throttled: AtomicBool,
    /// How many times this cgroup entered the throttled state.
    pub nr_throttled: AtomicU64,
    /// Throttle duration accumulator (ns) — approximated at unthrottle.
    pub throttled_ns: AtomicU64,

    // ---- memory accounting (atomics) ----
    /// memory.current: bytes charged to this cgroup (includes children —
    /// charges propagate up the chain).
    pub memory_usage_bytes: AtomicU64,

    /// Inode-number base for this node (cgroupfs). File inodes are
    /// `ino_base + file kind`, so the stride below must exceed the number
    /// of control files.
    pub ino_base: u64,

    // ---- cgroupfs inode attributes ----
    /// chmod/chown result for this cgroup's directory. Kept on the node
    /// because the node outlives the VFS inode: the reference cgroupfs
    /// stores iattr on the kernfs_node, so a chown survives a re-lookup.
    pub dir_iattr: CgroupIattr,
    /// Owner the control files of this cgroup are created with (Linux
    /// cgroup_kn_set_ugid: the creating task's fsuid/fsgid, root for the
    /// root cgroup). Written once by mkdir, before the node is visible.
    pub file_owner: (AtomicU32, AtomicU32),
    /// chmod/chown results for the control files, indexed by file kind.
    /// Empty until the first control-file setattr; the table is allocated
    /// before the lock is taken.
    pub file_iattr: Spinlock<Option<Box<[CgroupIattr]>>>,
}

/// chmod/chown result for one cgroupfs inode. `mode` 0 means "no chmod".
pub struct CgroupIattr {
    pub mode: AtomicU32,
    pub uid: AtomicU32,
    pub gid: AtomicU32,
}

impl CgroupIattr {
    pub const fn new() -> Self {
        Self {
            mode: AtomicU32::new(0),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
        }
    }
}

/// Inode-number stride between sibling cgroups (room for the control files).
pub const CGROUP_INO_STRIDE: u64 = 32;

/// Next inode base allocator (root gets 1).
static NEXT_INO_BASE: AtomicU64 = AtomicU64::new(1 + CGROUP_INO_STRIDE);

/// Number of cgroups that currently carry a cpu quota (limits the tick-time
/// period-rollover tree walk to "there is at least one limited cgroup").
static CPU_LIMITED_NODES: AtomicU64 = AtomicU64::new(0);

/// Number of cgroups that currently carry a memory.max limit. At zero no
/// charge can exceed a limit, so charge_bytes skips the per-level limit
/// verification (which takes the controllers lock at every ancestor of
/// the mmap caller's chain) — one atomic load instead.
static MEMORY_LIMITED_NODES: AtomicU64 = AtomicU64::new(0);

impl CgroupNode {
    /// Root node constructor.
    fn new_root() -> Self {
        Self {
            name: String::new(),
            parent: None,
            children: Spinlock::new(BTreeMap::new()),
            level: 0,
            tasks: Spinlock::new(Vec::new()),
            controllers: Spinlock::new(CgroupControllers::new()),
            cpu_usage_total_ns: AtomicU64::new(0),
            cpu_usage_period_ns: AtomicU64::new(0),
            cpu_period_start_ns: AtomicU64::new(0),
            cpu_throttled: AtomicBool::new(false),
            nr_throttled: AtomicU64::new(0),
            throttled_ns: AtomicU64::new(0),
            memory_usage_bytes: AtomicU64::new(0),
            ino_base: 1,
            file_owner: (AtomicU32::new(0), AtomicU32::new(0)),
            dir_iattr: CgroupIattr::new(),
            file_iattr: Spinlock::new(None),
        }
    }

    /// Child node constructor.
    fn new_child(name: &str, parent: Arc<Self>, level: u32, ino_base: u64) -> Self {
        let now = crate::sched::fair::sched_clock();
        Self {
            name: name.to_string(),
            parent: Some(parent),
            children: Spinlock::new(BTreeMap::new()),
            level,
            tasks: Spinlock::new(Vec::new()),
            controllers: Spinlock::new(CgroupControllers::new()),
            cpu_usage_total_ns: AtomicU64::new(0),
            cpu_usage_period_ns: AtomicU64::new(0),
            cpu_period_start_ns: AtomicU64::new(now),
            cpu_throttled: AtomicBool::new(false),
            nr_throttled: AtomicU64::new(0),
            throttled_ns: AtomicU64::new(0),
            memory_usage_bytes: AtomicU64::new(0),
            ino_base,
            file_owner: (AtomicU32::new(0), AtomicU32::new(0)),
            dir_iattr: CgroupIattr::new(),
            file_iattr: Spinlock::new(None),
        }
    }

    /// Absolute path of this cgroup within the hierarchy
    /// ("" for root, "/init.scope" style for children).
    #[allow(dead_code)] // debug/diagnostic helper (pr_* on migration)
    pub fn path(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let mut cur = self;
        loop {
            match cur.parent.as_ref() {
                Some(p) => {
                    if !cur.name.is_empty() {
                        parts.push(&cur.name);
                    }
                    // SAFETY: parent Arc outlives `cur` (children keep
                    // parents alive; nodes are never freed).
                    cur = p;
                }
                None => break,
            }
        }
        if parts.is_empty() {
            return String::from("/");
        }
        parts.reverse();
        let mut s = String::new();
        for p in parts {
            s.push('/');
            s.push_str(p);
        }
        s
    }

    /// Run `f` on this node and every ancestor (self first, up to root).
    pub fn for_each_ancestor<F: FnMut(&CgroupNode)>(&self, mut f: F) {
        let mut cur = self;
        loop {
            // b61/b63 containment: this walk runs from BOTH scheduler pick
            // paths (RT list walk and the fair-class twin) on task-derived
            // node pointers; a freed-then-reused task's cgroup_ptr is
            // garbage and the first field deref was a fatal kernel fault
            // twice (badaddr 0x1200003404 / #GP in atomic_load). Nodes are
            // never freed once created, so a live node ALWAYS sits in the
            // kernel physmap, qword-aligned — anything else means the
            // entry came from corrupted task memory: stop the walk (the
            // caller treats "no ancestor throttled" as schedulable)
            // instead of dying.
            if !crate::sched::sched::kernel_ptr_in_physmap(cur as *const CgroupNode as *const u8) {
                crate::sched::sched::report_poisoned_rq_entry(0, cur as *const CgroupNode as usize);
                return;
            }
            f(cur);
            match cur.parent.as_ref() {
                Some(p) => {
                    // SAFETY: see path().
                    cur = p;
                }
                None => return,
            }
        }
    }

    /// Whether any cgroup from this node up to the root is cpu-throttled.
    /// Lock-free (atomics only) — called from the scheduler pick path under
    /// the GRQ lock.
    pub fn chain_throttled(&self) -> bool {
        let mut hit = false;
        self.for_each_ancestor(|n| {
            if n.cpu_throttled.load(Ordering::Acquire) {
                hit = true;
            }
        });
        hit
    }

    /// Whether this cgroup currently has member tasks (cgroup.events
    /// "populated" — includes tasks living in descendant cgroups).
    pub fn populated(&self) -> bool {
        self.subtree_task_count() > 0
    }

    /// Count member tasks in this node's whole subtree (children included).
    pub fn subtree_task_count(&self) -> usize {
        let children: Vec<Arc<CgroupNode>> = {
            let guard = self.children.lock_irqsave();
            guard.values().cloned().collect()
        };
        let mut count = self.tasks.lock_irqsave().len();
        for c in children {
            // SAFETY: Arc-derived references; nodes are never freed.
            count += crate::sched::edges::cgroup_node_ref(Arc::as_ptr(&c) as *mut _).unwrap().subtree_task_count();
        }
        count
    }
}

// Send/Sync commitments moved to the subsystem's one audited unsafe
// file (crate::sched::edges, unsafe.rs) — mainline consolidation; the
// SAFETY argument (all shared mutable state behind irqsave Spinlocks
// or atomics) is recorded with the impls there.

// ============================================================================
// Global root
// ============================================================================

static CGROUP_ROOT_CELL: Spinlock<Option<Arc<CgroupNode>>> = Spinlock::new(None);

/// Initialize the unified hierarchy (idempotent). Called once at boot,
/// before the cgroup2 mount and before the first user task attaches.
pub fn init_cgroup() -> Result<(), i32> {
    let mut guard = CGROUP_ROOT_CELL.lock();
    if guard.is_none() {
        *guard = Some(Arc::new(CgroupNode::new_root()));
    }
    Ok(())
}

/// The unified-hierarchy root ("/sys/fs/cgroup" itself).
pub fn cgroup_root() -> Option<Arc<CgroupNode>> {
    CGROUP_ROOT_CELL.lock().clone()
}

/// Allocate the next cgroupfs inode base.
pub fn alloc_ino_base() -> u64 {
    NEXT_INO_BASE.fetch_add(CGROUP_INO_STRIDE, Ordering::Relaxed)
}

// ============================================================================
// Hierarchy operations (mkdir / rmdir / lookup)
// ============================================================================

/// Validate a cgroup name (mkdir component). Linux forbids '/', "." and ".."
/// and names that collide with control files are handled by the cgroupfs
/// lookup order (control files win).
fn valid_cgroup_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name.contains('/')
}

/// Create a child cgroup (mkdir on cgroupfs).
pub fn cgroup_create(parent: &Arc<CgroupNode>, name: &str) -> Result<Arc<CgroupNode>, i32> {
    if !valid_cgroup_name(name) {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }

    let mut children = parent.children.lock_irqsave();
    if children.contains_key(name) {
        return Err(crate::errno::Errno::FileExists.as_neg_i32());
    }

    let node = Arc::new(CgroupNode::new_child(
        name,
        parent.clone(),
        parent.level + 1,
        alloc_ino_base(),
    ));
    children.insert(name.to_string(), node.clone());
    Ok(node)
}

/// Remove a child cgroup (rmdir on cgroupfs).
///
/// Linux semantics: the cgroup must have no children and no member tasks
/// (EBUSY otherwise). The node allocation is intentionally leaked (see
/// module lifetime docs) so outstanding raw pointers stay valid.
pub fn cgroup_rmdir(parent: &Arc<CgroupNode>, name: &str) -> Result<(), i32> {
    let mut children = parent.children.lock_irqsave();
    let node = match children.get(name) {
        Some(n) => n.clone(),
        None => {
            return Err(crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32());
        }
    };

    // Lock order parent → child.
    if !node.children.lock_irqsave().is_empty() {
        return Err(crate::errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }
    if !node.tasks.lock_irqsave().is_empty() {
        return Err(crate::errno::Errno::DeviceOrResourceBusy.as_neg_i32());
    }

    // A limited cgroup disappearing must not leave the tick-time walk
    // counting a dead node, nor the charge verification gated open.
    if node.controllers.lock_irqsave().cpu_quota_ns.load(Ordering::Acquire) != LIMIT_MAX {
        CPU_LIMITED_NODES.fetch_sub(1, Ordering::AcqRel);
    }
    if node.controllers.lock_irqsave().memory_max_bytes.load(Ordering::Acquire) != LIMIT_MAX {
        MEMORY_LIMITED_NODES.fetch_sub(1, Ordering::AcqRel);
    }

    let removed = children.remove(name);
    // Keep the allocation alive forever: task cgroup_ptrs and cached
    // cgroupfs inodes may still reference it.
    if let Some(arc) = removed {
        core::mem::forget(arc);
    }
    Ok(())
}

/// Look up a direct child cgroup by name.
pub fn cgroup_lookup_child(parent: &Arc<CgroupNode>, name: &str) -> Option<Arc<CgroupNode>> {
    parent.children.lock_irqsave().get(name).cloned()
}

// ============================================================================
// Task membership
// ============================================================================

/// Task's cgroup as a raw node pointer read back as a shared reference.
///
/// SAFETY contract (callers may rely on it): the pointer was obtained from
/// an `Arc<CgroupNode>` that is never freed (rmdir leaks the allocation),
/// and it is never written through. NULL → implicit root / no limits.
///
/// The field is valid by construction, like the reference `task->cgroups`
/// (css_set): every Task constructor writes NULL, the only store is
/// attach_task, and the pointed-to node outlives the task. There is no
/// range screen here — the former one compared the VIRTUAL pointer against
/// the PHYSICAL heap window of `memory_layout::HEAP_START`, rejected every
/// live node on every architecture, and made `None` the only answer: no
/// exit ever dropped membership (cgroup.procs kept dead pids, so systemd's
/// `KillMode=control-group` services waited out their 90 s stop timeout on
/// every exit), children never inherited the cgroup, migration never left
/// the old one, and the cpu/pids/memory controllers saw no task at all.
#[inline]
pub fn task_cgroup(task: *const Task) -> Option<&'static CgroupNode> {
    // SAFETY (one adopt edge): callers pass a live task (fork/exit hook,
    // find_task_by_pid result, the running task) — TaskBorrow's short-read
    // contract.
    let ptr = crate::sched::edges::task_borrow(task as *mut Task)?.cgroup_ptr();
    // SAFETY: see contract above (cgroup_node_ref maps NULL to None).
    crate::sched::edges::cgroup_node_ref(ptr)
}

/// Absolute hierarchy path of `node` in the unified hierarchy — the path
/// field of a `/proc/[pid]/cgroup` line. "/" for the root.
///
/// Names are created through valid_cgroup_name (no '/', no "." or ".."),
/// so joining the parent chain with '/' is unambiguous.
pub fn cgroup_path(node: &CgroupNode) -> alloc::string::String {
    let mut parts: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    let mut cur = node;
    while let Some(parent) = cur.parent.as_ref() {
        parts.push(cur.name.as_str());
        cur = parent;
    }
    if parts.is_empty() {
        return alloc::string::String::from("/");
    }
    let mut path = alloc::string::String::with_capacity(
        parts.iter().map(|p| p.len() + 1).sum::<usize>(),
    );
    for part in parts.iter().rev() {
        path.push('/');
        path.push_str(part);
    }
    path
}

/// The cgroup path a task reports in `/proc/[pid]/cgroup`: its own node's
/// path, or "/" for an unattached task (kernel threads, and what they
/// spawn before anything attaches it — the reference puts those in the
/// root cgroup too).
pub fn task_cgroup_path(task: *const Task) -> alloc::string::String {
    match task_cgroup(task) {
        Some(node) => cgroup_path(node),
        None => alloc::string::String::from("/"),
    }
}

/// Attach a task to a cgroup (sets cgroup_ptr and records the pid).
///
/// `node` must be a reference into an `Arc<CgroupNode>` allocation — the
/// address stored into the task is exactly `Arc::as_ptr` of that Arc.
fn attach_task(node: &CgroupNode, task: *mut Task, pid: u32) {
    let mut tasks = node.tasks.lock_irqsave();
    if !tasks.contains(&pid) {
        tasks.push(pid);
    }
    drop(tasks);
    // SAFETY (one adopt edge): exclusive task handle from the caller
    // (fork/exit hook or pinned lookup); the node pointer stays valid
    // forever (nodes are never freed), so no refcount is needed.
    if let Some(mut tk) = crate::sched::edges::task_borrow(task) {
        tk.set_cgroup_ptr(node as *const CgroupNode as *mut CgroupNode);
    }
}

/// Detach a task from its cgroup (drops pid membership only; memory
/// accounting is settled separately).
fn detach_task(node: &CgroupNode, pid: u32) {
    let mut tasks = node.tasks.lock_irqsave();
    if let Some(pos) = tasks.iter().position(|&p| p == pid) {
        tasks.swap_remove(pos);
    }
}

/// Attach the boot init task (PID 1) to the root cgroup so its membership
/// and memory usage are tracked from the start. Kernel threads stay
/// cgroup_ptr = NULL (implicit root, unlimited — Linux kthreads bypass
/// cgroup limits too).
pub fn attach_init_to_root(task: *mut Task) {
    if let Some(root) = cgroup_root() {
        // SAFETY (one adopt edge): the boot init task handle (live).
        let pid = crate::sched::edges::task_borrow(task)
            .map(|t| t.pid())
            .unwrap_or(1);
        attach_task(&root, task, pid);
    }
}

/// fork hook: pids controller check + child inherits the parent's cgroup.
///
/// Linux checks the limit in every ancestor where the pids controller is
/// relevant and fails the fork with EAGAIN. Returns Ok(()) when the child
/// was attached.
pub fn cgroup_on_fork(parent: *mut Task, child: *mut Task) -> Result<(), i32> {
    let node = match task_cgroup(parent) {
        Some(n) => n,
        None => {
            // Parent is an unattached (kernel) task: the child inherits the
            // implicit-root status — nothing to check or record.
            return Ok(());
        }
    };

    // pids.max along the whole ancestor chain (self first).
    let mut cur = node;
    loop {
        {
            let controllers = cur.controllers.lock_irqsave();
            let max = controllers.pids_max.load(Ordering::Acquire);
            if max != LIMIT_MAX {
                drop(controllers);
                if cur.subtree_task_count() as u64 >= max {
                    return Err(crate::errno::Errno::TryAgain.as_neg_i32());
                }
            }
        }
        match cur.parent.as_ref() {
            Some(p) => {
                // SAFETY: nodes are never freed.
                cur = p;
            }
            None => break,
        }
    }

    // SAFETY (one adopt edge): the fork hook's just-built child (live,
    // pre-enqueue — exclusive by construction).
    let child_pid = crate::sched::edges::task_borrow(child)
        .map(|t| t.pid())
        .ok_or(crate::errno::Errno::TryAgain.as_neg_i32())?;
    attach_task(node, child, child_pid);
    Ok(())
}

/// The task a cgroup.procs write names — cgroup_procs_write_start().
///
/// "0" is the calling task. It has to be resolved here, before the pid
/// hash lookup: the hash carries the per-CPU idle tasks under pid 0, so a
/// literal 0 matched an idle task and attached it to the destination
/// cgroup — a member that never leaves, which made rmdir(2) answer EBUSY
/// for good (LTP cgroup_core01/02/03: the test library's cleanup recursed
/// on that EBUSY until its stack overflowed). Every cgroup.procs write
/// migrates by process, so the caller is named by its thread-group
/// leader. Any other pid is looked up (ESRCH when there is no such task).
pub fn cgroup_migrate_target(pid: u32) -> Result<&'static mut Task, i32> {
    let pid = match pid {
        0 => crate::sched::current()
            .map(|t| t.tgid())
            .filter(|&tgid| tgid != 0),
        pid => Some(pid),
    }
    .ok_or(crate::errno::Errno::NoSuchProcess.as_neg_i32())?;
    crate::process::find_task_by_pid(pid)
        .ok_or(crate::errno::Errno::NoSuchProcess.as_neg_i32())
}

/// Move a task into `node` — cgroup_attach_task(), the migration half of
/// `echo <pid> > cgroup.procs`. `task` is the result of
/// [`cgroup_migrate_target`].
///
/// Memory accounting follows the task: its mm's charged footprint is
/// subtracted from the old chain and added to the new chain so
/// memory.current stays consistent across migration.
pub fn cgroup_attach_task(node: &Arc<CgroupNode>, task: *mut Task) {
    // SAFETY (one adopt edge): live task handle for this context — the
    // pinned hash lookup behind cgroup_migrate_target.
    let pid = crate::sched::edges::task_borrow(task)
        .map(|t| t.pid())
        .unwrap_or(0);

    // Ledger BEFORE moving (migration transfers the task's charge; the
    // new chain is charged without a limit check — Linux memcg migration
    // moves charges and cannot fail the cgroup.procs write here).
    let charged = crate::sched::edges::task_borrow(task)
        .map(|t| t.cgroup_mem_charged())
        .unwrap_or(0);

    let old = task_cgroup(task);
    if let Some(old_node) = old {
        detach_task(old_node, pid);
        if charged > 0 {
            uncharge_bytes(old_node, charged);
        }
    }
    // SAFETY: node is a live Arc for the duration of the write.
    attach_task(node, task, pid);
    if charged > 0 {
        // SAFETY: see above.
        charge_bytes(node, charged);
    }
}

/// cgroup.kill — SIGKILL every member task of `node` and of its
/// descendants (cgroup_kill → __cgroup_kill).
///
/// The member lists are snapshotted under their locks and the signals are
/// sent with none held; a member that exits in between is simply gone.
pub fn cgroup_kill(node: &Arc<CgroupNode>) {
    fn collect(node: &CgroupNode, pids: &mut Vec<u32>) {
        pids.extend(node.tasks.lock_irqsave().iter().copied());
        let children: Vec<Arc<CgroupNode>> = {
            let guard = node.children.lock_irqsave();
            guard.values().cloned().collect()
        };
        for child in children {
            collect(&child, pids);
        }
    }

    let mut pids = Vec::new();
    collect(node, &mut pids);
    for pid in pids {
        let _ = crate::signal::send_signal(pid, crate::signal::Signal::SIGKILL as i32);
    }
}

/// exit hook: drop membership and settle memory accounting.
///
/// Called from do_exit while the task still lives; the uncharge is the
/// task's whole remaining ledger (Task::cgroup_mem_charged), so it is
/// exactly what was charged via mmap(2) — CLONE_VM threads that never
/// called mmap themselves carry a zero ledger and uncharge nothing.
pub fn cgroup_exit(task: *mut Task) {
    let node = match task_cgroup(task) {
        Some(n) => n,
        None => return,
    };
    let pid = crate::sched::edges::task_shared(task).pid();
    detach_task(node, pid);

    // SAFETY (one adopt edge): live task handle for this context.
    let charged = crate::sched::edges::task_borrow(task)
        .map(|t| t.cgroup_mem_charged())
        .unwrap_or(0);
    if charged > 0 {
        uncharge_bytes(node, charged);
        // SAFETY: task is the exiting task; ledger reset is defensive.
        crate::sched::edges::task_shared(task).sub_cgroup_mem_charged(charged);
    }
}

// ============================================================================
// cpu controller
// ============================================================================

/// Charge one tick of cpu time into `node`'s ancestor chain and evaluate
/// the throttle condition. Returns true when the chain is (now) throttled.
fn cpu_charge_chain(node: &CgroupNode, delta_ns: u64) -> bool {
    let mut throttled = false;
    node.for_each_ancestor(|n| {
        n.cpu_usage_total_ns.fetch_add(delta_ns, Ordering::AcqRel);
        let controllers = n.controllers.lock_irqsave();
        let quota = controllers.cpu_quota_ns.load(Ordering::Acquire);
        if quota == LIMIT_MAX {
            return;
        }
        drop(controllers);
        let used = n.cpu_usage_period_ns.fetch_add(delta_ns, Ordering::AcqRel) + delta_ns;
        if used > quota && !n.cpu_throttled.swap(true, Ordering::AcqRel) {
            n.nr_throttled.fetch_add(1, Ordering::AcqRel);
        }
        if n.cpu_throttled.load(Ordering::Acquire) {
            throttled = true;
        }
    });
    throttled
}

/// Period rollover + unthrottle pass over the whole tree.
///
/// Runs only when at least one cgroup carries a cpu quota (the common
/// unlimited case costs one atomic load per tick). Any CPU's tick can
/// unthrottle a cgroup; the sleeping-on-runqueue tasks of an unthrottled
/// cgroup become pickable again immediately (the pick path only skips
/// throttled chains), so no explicit wakeup list is needed.
fn cpu_period_rollover(now: u64) -> bool {
    let mut unthrottled_any = false;

    fn walk(node: &CgroupNode, now: u64, unthrottled_any: &mut bool) {
        {
            let controllers = node.controllers.lock_irqsave();
            let quota = controllers.cpu_quota_ns.load(Ordering::Acquire);
            let period = controllers.cpu_period_ns.load(Ordering::Acquire).max(1);
            if quota != LIMIT_MAX {
                let start = node.cpu_period_start_ns.load(Ordering::Acquire);
                if now.saturating_sub(start) >= period {
                    // New period: reset usage, move the window.
                    node.cpu_period_start_ns.store(now, Ordering::Release);
                    node.cpu_usage_period_ns.store(0, Ordering::Release);
                    if node.cpu_throttled.swap(false, Ordering::AcqRel) {
                        node.throttled_ns
                            .fetch_add(now.saturating_sub(start), Ordering::AcqRel);
                        *unthrottled_any = true;
                    }
                }
            }
        }
        let children: Vec<Arc<CgroupNode>> = {
            let guard = node.children.lock_irqsave();
            guard.values().cloned().collect()
        };
        for c in children {
            // SAFETY: nodes are never freed.
            walk(&c, now, unthrottled_any);
        }
    }

    if let Some(root) = cgroup_root() {
        // SAFETY: nodes are never freed.
        walk(&root, now, &mut unthrottled_any);
    }
    unthrottled_any
}

/// scheduler_tick hook: charge the current task's cgroup chain, roll
/// periods over, and report whether the current task is now throttled
/// (the caller then sets need_resched so the CPU switches away).
///
/// Kernel threads / unattached tasks (cgroup_ptr NULL) are skipped — they
/// are implicitly root and the root carries no quota in practice.
pub fn cgroup_cpu_tick(current: *mut Task) -> bool {
    if CPU_LIMITED_NODES.load(Ordering::Acquire) == 0 {
        return false;
    }

    let now = crate::sched::fair::sched_clock();
    let unthrottled = cpu_period_rollover(now);

    let throttled = match task_cgroup(current) {
        Some(node) => cpu_charge_chain(node, CGROUP_TICK_NS),
        None => false,
    };

    // Throttled → the CPU must switch away. Unthrottled → some runqueue
    // may now hold pickable tasks that were being skipped; ask for a
    // resched so they get reconsidered.
    throttled || unthrottled
}

/// Pick-path check: is this task's cgroup chain currently cpu-throttled?
/// Lock-free; called from fair/rt pick_next_cpu under the GRQ lock.
///
/// With no cgroup carrying a cpu quota nothing can be throttled: the walk
/// is skipped on one atomic load (the same gate cgroup_cpu_tick uses), so
/// the pick path pays nothing for the controller in the common case.
pub fn task_cgroup_throttled(task: *const Task) -> bool {
    if CPU_LIMITED_NODES.load(Ordering::Acquire) == 0 {
        return false;
    }
    match task_cgroup(task) {
        Some(node) => node.chain_throttled(),
        None => false,
    }
}

/// Account for a cpu.max write (fs::cgroup): track limited-node count and
/// refresh the period window.
pub fn note_cpu_limit_changed(node: &Arc<CgroupNode>, was_limited: bool, now_limited: bool) {
    if was_limited && !now_limited {
        CPU_LIMITED_NODES.fetch_sub(1, Ordering::AcqRel);
    } else if !was_limited && now_limited {
        CPU_LIMITED_NODES.fetch_add(1, Ordering::AcqRel);
        let now = crate::sched::fair::sched_clock();
        // SAFETY: nodes are never freed.
        let n = node;
        n.cpu_period_start_ns.store(now, Ordering::Release);
        n.cpu_usage_period_ns.store(0, Ordering::Release);
    }
}

/// Account for a memory.max write (fs::cgroup): track the limited-node
/// count that gates the limit verification in charge_bytes.
pub fn note_memory_limit_changed(was_limited: bool, now_limited: bool) {
    if was_limited && !now_limited {
        MEMORY_LIMITED_NODES.fetch_sub(1, Ordering::AcqRel);
    } else if !was_limited && now_limited {
        MEMORY_LIMITED_NODES.fetch_add(1, Ordering::AcqRel);
    }
}

// ============================================================================
// memory controller
// ============================================================================

/// Charge `bytes` into `node`'s ancestor chain (memory.current semantics:
/// ancestors see descendant usage). Returns false if a limit would be
/// exceeded (the charge is rolled back).
fn charge_bytes(node: &CgroupNode, bytes: u64) -> bool {
    // Charge every level first...
    node.for_each_ancestor(|n| {
        n.memory_usage_bytes.fetch_add(bytes, Ordering::AcqRel);
    });
    // ...then verify every level, rolling back on failure. With no cgroup
    // limited anywhere no level can refuse, so the locked pass is skipped.
    if MEMORY_LIMITED_NODES.load(Ordering::Acquire) == 0 {
        return true;
    }
    let mut over = false;
    node.for_each_ancestor(|n| {
        let controllers = n.controllers.lock_irqsave();
        let max = controllers.memory_max_bytes.load(Ordering::Acquire);
        drop(controllers);
        if max != LIMIT_MAX && n.memory_usage_bytes.load(Ordering::Acquire) > max {
            over = true;
        }
    });
    if over {
        uncharge_bytes(node, bytes);
        return false;
    }
    true
}

/// Uncharge `bytes` from `node`'s ancestor chain (saturating at zero —
/// defense in depth against any accounting imbalance).
fn uncharge_bytes(node: &CgroupNode, bytes: u64) {
    node.for_each_ancestor(|n| {
        let mut current = n.memory_usage_bytes.load(Ordering::Acquire);
        loop {
            let next = current.saturating_sub(bytes);
            match n.memory_usage_bytes.compare_exchange(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    });
}

/// mmap hook: charge the current task's cgroup chain for a new mapping
/// AND record the charge in the task's ledger (Task::cgroup_mem_charged)
/// so every future uncharge is exactly balanced.
/// Returns false when memory.max would be exceeded (caller fails with
/// ENOMEM). Unattached tasks (kernel) are unlimited.
pub fn cgroup_memory_charge(bytes: usize) -> bool {
    let current = match crate::sched::current() {
        Some(c) => c as *mut Task,
        None => return true,
    };
    let bytes = bytes as u64;
    match task_cgroup(current) {
        Some(node) => {
            if charge_bytes(node, bytes) {
                // SAFETY: current is this CPU's running task.
                crate::sched::edges::task_shared(current).add_cgroup_mem_charged(bytes);
                true
            } else {
                false
            }
        }
        None => true,
    }
}

/// mmap-failure / munmap hook: give `bytes` back to the current task's
/// cgroup chain and its ledger.
pub fn cgroup_memory_uncharge(bytes: usize) {
    let current = match crate::sched::current() {
        Some(c) => c as *mut Task,
        None => return,
    };
    match task_cgroup(current) {
        Some(node) => {
            uncharge_bytes(node, bytes as u64);
            // SAFETY: current is this CPU's running task.
            crate::sched::edges::task_shared(current).sub_cgroup_mem_charged(bytes as u64);
        }
        None => {}
    }
}

/// sc126 (Session P): one-line attribution when cgroup memory.max refuses
/// an mmap charge — names the limiting level's usage vs max so the
/// virtual-vs-RSS charge semantics question is decidable from the log.
pub fn dfx_report_memory_refusal(comm: &str, len: usize) {
    let current = match crate::sched::current() {
        Some(c) => c as *mut Task,
        None => return,
    };
    let node = match task_cgroup(current) {
        Some(n) => n,
        None => return,
    };
    let mut levels = alloc::string::String::new();
    use core::fmt::Write;
    let mut first = true;
    node.for_each_ancestor(|n| {
        let controllers = n.controllers.lock_irqsave();
        let max = controllers.memory_max_bytes.load(Ordering::Acquire);
        drop(controllers);
        let usage = n.memory_usage_bytes.load(Ordering::Acquire);
        let _ = write!(
            levels,
            "{}usage={:#x}max={:#x}",
            if first { "" } else { " | " },
            usage,
            max
        );
        first = false;
    });
    crate::pr_warn!(
        "mmap-enomem: CGROUP comm='{}' len={:#x} chain: {}",
        comm,
        len,
        levels
    );
}

/// Snapshot helpers for the cgroupfs presentation layer.
pub fn node_memory_current(node: &CgroupNode) -> u64 {
    node.memory_usage_bytes.load(Ordering::Acquire)
}

/// Parse helpers shared by the cgroupfs write path.
///
/// Parse a whitespace-separated controller list like "+cpu +memory -pids"
/// into a (set_bits, clear_bits) pair. Unknown names → None (EINVAL).
pub fn parse_subtree_control_tokens(input: &str) -> Option<(u32, u32)> {
    let mut set = 0u32;
    let mut clear = 0u32;
    for token in input.split_whitespace() {
        let (sign, name) = match token.as_bytes().first() {
            Some(b'+') => (true, &token[1..]),
            Some(b'-') => (false, &token[1..]),
            _ => return None,
        };
        let bit = match name {
            "cpu" => CTRL_CPU,
            "memory" => CTRL_MEMORY,
            "pids" => CTRL_PIDS,
            _ => return None,
        };
        if sign {
            set |= bit;
        } else {
            clear |= bit;
        }
    }
    Some((set, clear))
}

/// Format a subtree_control bitset as a space-separated name list.
pub fn format_subtree_control(bits: u32) -> String {
    let mut s = String::new();
    for (bit, name) in [
        (CTRL_CPU, "cpu"),
        (CTRL_MEMORY, "memory"),
        (CTRL_PIDS, "pids"),
    ] {
        if bits & bit != 0 {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(name);
        }
    }
    s
}
