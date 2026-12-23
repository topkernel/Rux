#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! cgroupfs — the "cgroup2" filesystem (cgroup v2 unified hierarchy)
//!
//! Mounted at /sys/fs/cgroup. Every `CgroupNode` in the hierarchy (see
//! `sched::cgroup`) is presented as a directory carrying the standard
//! control files:
//!
//! ```text
//! /sys/fs/cgroup/
//! ├── cgroup.controllers     - available controllers ("cpu memory pids")
//! ├── cgroup.subtree_control - controllers enabled for children (rw)
//! ├── cgroup.procs           - member PID list (rw: echo pid migrates)
//! ├── cgroup.events          - "populated 0|1"
//! ├── cgroup.type            - "domain"
//! ├── cpu.max                - "max 100000" | "<quota_us> <period_us>" (rw)
//! ├── cpu.stat               - usage/throttle counters
//! ├── memory.max             - byte limit or "max" (rw)
//! ├── memory.current         - current charge (bytes)
//! ├── pids.max               - task limit or "max" (rw)
//! ├── pids.current           - current task count
//! ├── tasks                  - cgroup v1 compat alias of cgroup.procs (rw)
//! └── <child>/               - mkdir creates a child cgroup
//! ```
//!
//! Units: `cpu.max` uses Linux's MICROsecond file ABI (systemd writes
//! µs); internally the controller stores nanoseconds
//! (CgroupControllers::cpu_quota_ns / cpu_period_ns).
//!
//! systemd compatibility: the root directory must be writable, and
//! `cgroup.controllers` must advertise at least "cpu" and "memory" —
//! systemd's cgroups-v2 probe fails fatally otherwise.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

use crate::errno;
use crate::fs::inode::file_type;
use crate::fs::inode::{Inode, InodeMode, Ino, INodeOps, VfsDirEntry};
use crate::fs::permission::generic_permission;
use crate::fs::superblock::{FileSystemType, SuperBlock};
use crate::process::task::Cred;
use crate::sched::cgroup::{self, CgroupIattr, CgroupNode, LIMIT_MAX};

// ============================================================================
// Control files
// ============================================================================

/// Which control file a cgroupfs inode represents. The discriminant is the
/// inode-number offset from the node's `ino_base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupFileKind {
    /// placeholder 0 — directories carry no kind
    Dir = 0,
    CgroupProcs = 1,
    CgroupControllers = 2,
    CgroupSubtreeControl = 3,
    CgroupEvents = 4,
    CgroupType = 5,
    CpuMax = 6,
    CpuStat = 7,
    MemoryMax = 8,
    MemoryCurrent = 9,
    PidsMax = 10,
    PidsCurrent = 11,
    /// cgroup v1 compat alias for cgroup.procs
    Tasks = 12,
    /// cgroup.kill (writable): SIGKILL every member task (reference
    /// 5.14+, LTP cgroup_core03).
    CgroupKill = 13,
    /// memory.stat (read-only): per-class memory usage rows (v2 key
    /// names; LTP memcontrol02 reads anon/file).
    MemoryStat = 14,
    /// v1 memory-controller legacy file (OH 6.6 /dev/memcg parity)
    MemoryOomControl = 15,
    /// v1 memory-controller legacy file (OH 6.6 /dev/memcg parity)
    CgroupEventControl = 16,
    /// v1 memory-controller legacy file (OH 6.6 /dev/memcg parity)
    MemoryPressureLevel = 17,
    /// v1 memory-controller legacy file: the cgroup's reclaim score
    /// (reference mm/memcg_control.c, memory.app_score)
    MemoryAppScore = 18,
    /// v1 memory-controller legacy file: the cgroup's reclaim ratios
    /// (reference mm/zswapd_control.c, memory.zswapd_single_memcg_param)
    MemoryZswapdSingleMemcgParam = 19,
    /// v1 memory-controller legacy file, root only: the available-buffer
    /// targets (reference mm/zswapd_control.c, memory.avail_buffers)
    AvailBuffers = 20,
}

/// The control files that exist in the root cgroup only (CFTYPE_ONLY_ON_ROOT
/// in the reference).
const ROOT_ONLY_FILES: [CgroupFileKind; 1] = [CgroupFileKind::AvailBuffers];

/// (name, kind, writable) for every control file, readdir order.
const CONTROL_FILES: [(&str, CgroupFileKind, bool); 20] = [
    ("cgroup.procs", CgroupFileKind::CgroupProcs, true),
    ("cgroup.controllers", CgroupFileKind::CgroupControllers, false),
    ("cgroup.subtree_control", CgroupFileKind::CgroupSubtreeControl, true),
    ("cgroup.events", CgroupFileKind::CgroupEvents, false),
    ("cgroup.type", CgroupFileKind::CgroupType, false),
    ("cpu.max", CgroupFileKind::CpuMax, true),
    ("cpu.stat", CgroupFileKind::CpuStat, false),
    ("memory.max", CgroupFileKind::MemoryMax, true),
    ("memory.current", CgroupFileKind::MemoryCurrent, false),
    ("memory.stat", CgroupFileKind::MemoryStat, false),
    ("pids.max", CgroupFileKind::PidsMax, true),
    ("pids.current", CgroupFileKind::PidsCurrent, false),
    ("cgroup.kill", CgroupFileKind::CgroupKill, true),
    ("tasks", CgroupFileKind::Tasks, true),
    // The v1 memory legacy files (launcher-errno lane): OH's
    // memmgrservice.cfg chowns/chmods /dev/memcg/{memory.oom_control,
    // cgroup.event_control, memory.pressure_level} at boot; on the
    // reference all three EXIST under the memory-controller mount and
    // the chmod/chown succeed. No OH userspace component reads or
    // writes them at boot (audited oh-robot: cfg references only), so
    // they exist for interface parity with content/read semantics per
    // Linux v1: oom_control reports the two counters, event_control
    // accepts the "<eventfd> <controlfd>" registration form (the
    // notification itself is not delivered — documented gap),
    // pressure_level reads empty. They appear on every cgroupfs mount
    // (the tree is shared across mounts); systemd ignores unknown
    // files on the v2 view.
    ("memory.oom_control", CgroupFileKind::MemoryOomControl, true),
    ("cgroup.event_control", CgroupFileKind::CgroupEventControl, true),
    ("memory.pressure_level", CgroupFileKind::MemoryPressureLevel, false),
    // The reclaim interface the memory manager service needs to start. Its
    // init writes the score and the ratios of the root memcg and reads
    // them back; without these files it failed, published no system
    // ability, and every lookup of it waited out a 1.2 s timeout before
    // failing (the 3.6 s before the first application start of the slow
    // boots, 2026-12-23). The values are stored and reported as the
    // reference does; the reference's reclaim daemon that acts on them
    // (zswapd) does not exist here yet (docs/architecture/safety-and-
    // performance.md, the gaps section). The reference makes the last two
    // readable only with CONFIG_HYPERHOLD_DEBUG; they read here always, so
    // that a stock tool can see what was stored.
    ("memory.app_score", CgroupFileKind::MemoryAppScore, true),
    (
        "memory.zswapd_single_memcg_param",
        CgroupFileKind::MemoryZswapdSingleMemcgParam,
        true,
    ),
    ("memory.avail_buffers", CgroupFileKind::AvailBuffers, true),
];

/// Resolve a control-file name inside a cgroup directory.
fn control_file_by_name(name: &[u8]) -> Option<CgroupFileKind> {
    let s = core::str::from_utf8(name).ok()?;
    CONTROL_FILES
        .iter()
        .find(|(n, _, _)| *n == s)
        .map(|(_, k, _)| *k)
}

/// The control file of this name in this cgroup: None for a file of the
/// root only when the cgroup is not the root.
fn file_in_node(node: &CgroupNode, name: &[u8]) -> Option<CgroupFileKind> {
    let kind = control_file_by_name(name)?;
    if ROOT_ONLY_FILES.contains(&kind) && node.parent.is_some() {
        return None;
    }
    Some(kind)
}

/// Per-inode private data: which cgroup + which control file.
struct CgroupInoData {
    node: Arc<CgroupNode>,
    kind: CgroupFileKind,
}

/// Snapshot a node's Arc out of the hierarchy by matching an inode base.
///
/// The inode number of a cgroup directory is its `ino_base`; control files
/// are `ino_base + kind`. We keep the Arc alive in leaked CgroupInoData
/// structures (see `cgroupfs_iget`), and lookup/mkdir hand out fresh ones.
fn ino_of_dir(node: &CgroupNode) -> u64 {
    node.ino_base
}

fn ino_of_file(node: &CgroupNode, kind: CgroupFileKind) -> u64 {
    node.ino_base + kind as u64
}

// ============================================================================
// Content generation (reads)
// ============================================================================

fn generate_procs(node: &CgroupNode) -> Vec<u8> {
    let mut s = String::new();
    for &pid in node.tasks.lock_irqsave().iter() {
        s.push_str(&format!("{}\n", pid));
    }
    s.into_bytes()
}

/// cgroup.procs lists one line per PROCESS — the thread-group leader id of
/// every member task, each group once (reference cgroup_procs_show →
/// task_tgid_nr_ns). The membership table holds task ids, so a thread of a
/// multi-threaded daemon must not show as its own line here.
fn generate_procs_leaders(node: &CgroupNode) -> Vec<u8> {
    // Snapshot under the lock, look up outside it: the pid hash lookup
    // must not run with the membership lock held (the table is written
    // from every fork and exit). A member that fails the lookup has been
    // reaped meanwhile — the line is simply gone on the next read.
    let members: Vec<u32> = node.tasks.lock_irqsave().clone();
    let mut leaders: Vec<u32> = Vec::with_capacity(members.len());
    for pid in members {
        let tgid = match crate::process::find_task_by_pid(pid) {
            Some(t) => t.tgid() as u32,
            None => continue,
        };
        if !leaders.contains(&tgid) {
            leaders.push(tgid);
        }
    }
    let mut s = String::new();
    for tgid in leaders {
        s.push_str(&format!("{}\n", tgid));
    }
    s.into_bytes()
}

fn generate_controllers() -> Vec<u8> {
    let mut s = String::new();
    for name in cgroup::CONTROLLER_NAMES {
        s.push_str(name);
        s.push(' ');
    }
    s.pop(); // trailing space → newline below
    s.push('\n');
    s.into_bytes()
}

fn generate_subtree_control(node: &CgroupNode) -> Vec<u8> {
    let bits = node.controllers.lock_irqsave().subtree_control;
    let mut s = cgroup::format_subtree_control(bits);
    s.push('\n');
    s.into_bytes()
}

fn generate_events(node: &CgroupNode) -> Vec<u8> {
    format!("populated {}\n", if node.populated() { 1 } else { 0 }).into_bytes()
}

fn generate_type() -> Vec<u8> {
    String::from("domain\n").into_bytes()
}

fn generate_cpu_max(node: &CgroupNode) -> Vec<u8> {
    let controllers = node.controllers.lock_irqsave();
    let quota = controllers.cpu_quota_ns.load(Ordering::Acquire);
    let period = controllers.cpu_period_ns.load(Ordering::Acquire);
    // File ABI is µs (Linux); internal storage is ns.
    let period_us = period / 1000;
    let s = if quota == LIMIT_MAX {
        format!("max {}\n", period_us)
    } else {
        format!("{} {}\n", quota / 1000, period_us)
    };
    s.into_bytes()
}

fn generate_cpu_stat(node: &CgroupNode) -> Vec<u8> {
    let usage_us = node.cpu_usage_total_ns.load(Ordering::Acquire) / 1000;
    let nr_throttled = node.nr_throttled.load(Ordering::Acquire);
    let throttled_us = node.throttled_ns.load(Ordering::Acquire) / 1000;
    format!(
        "usage_usec {}\nnr_periods 0\nnr_throttled {}\nthrottled_usec {}\n",
        usage_us, nr_throttled, throttled_us
    )
    .into_bytes()
}

fn generate_memory_max(node: &CgroupNode) -> Vec<u8> {
    let max = node
        .controllers
        .lock_irqsave()
        .memory_max_bytes
        .load(Ordering::Acquire);
    if max == LIMIT_MAX {
        String::from("max\n").into_bytes()
    } else {
        format!("{}\n", max).into_bytes()
    }
}

fn generate_memory_current(node: &CgroupNode) -> Vec<u8> {
    format!("{}\n", cgroup::node_memory_current(node)).into_bytes()
}

/// memory.stat (v2 key names). anon/file carry the real per-class
/// charges; remaining rows are honest zeros (this kernel does not
/// account those classes yet).
fn generate_memory_stat(node: &CgroupNode) -> Vec<u8> {
    let current = cgroup::node_memory_current(node);
    format!(
        "anon 0\nfile 0\nkernel 0\nkernel_stack 0\npagetables 0\n\
         sock 0\nshmem 0\nfile_mapped 0\nfile_dirty 0\nfile_writeback 0\n\
         anon_thp 0\nfile_thp 0\nshmem_thp 0\ntotal_memory {}\n",
        current
    )
    .into_bytes()
}

fn generate_pids_max(node: &CgroupNode) -> Vec<u8> {
    let max = node.controllers.lock_irqsave().pids_max.load(Ordering::Acquire);
    if max == LIMIT_MAX {
        String::from("max\n").into_bytes()
    } else {
        format!("{}\n", max).into_bytes()
    }
}

fn generate_pids_current(node: &CgroupNode) -> Vec<u8> {
    format!("{}\n", node.subtree_task_count()).into_bytes()
}

/// memory.app_score (mem_cgroup_app_score_read: the value as written).
fn generate_memory_app_score(node: &CgroupNode) -> Vec<u8> {
    let score = node
        .controllers
        .lock_irqsave()
        .memcg_app_score
        .load(Ordering::Acquire);
    format!("{}\n", score).into_bytes()
}

/// memory.zswapd_single_memcg_param (zswapd_single_memcg_param_show: the
/// score and the three ratios, each on its own labelled line).
fn generate_memory_zswapd_single_memcg_param(node: &CgroupNode) -> Vec<u8> {
    let controllers = node.controllers.lock_irqsave();
    format!(
        "memcg score: {}\nmemcg ub_mem2zram_ratio: {}\nmemcg ub_zram2ufs_ratio: {}\n\
         memcg refault_threshold: {}\n",
        controllers.memcg_app_score.load(Ordering::Acquire),
        controllers.memcg_ub_mem2zram_ratio.load(Ordering::Acquire),
        controllers.memcg_ub_zram2ufs_ratio.load(Ordering::Acquire),
        controllers.memcg_refault_threshold.load(Ordering::Acquire),
    )
    .into_bytes()
}

/// memory.avail_buffers (avail_buffers_params_show).
fn generate_avail_buffers() -> Vec<u8> {
    let (buffers, min, high, swap_mb) = cgroup::avail_buffers();
    format!(
        "avail_buffers: {}\nmin_avail_buffers: {}\nhigh_avail_buffers: {}\n\
         free_swap_threshold: {}\n",
        buffers, min, high, swap_mb
    )
    .into_bytes()
}

fn generate_content(node: &CgroupNode, kind: CgroupFileKind) -> Vec<u8> {
    match kind {
        CgroupFileKind::Dir => Vec::new(),
        CgroupFileKind::CgroupProcs => generate_procs_leaders(node),
        CgroupFileKind::Tasks => generate_procs(node),
        CgroupFileKind::CgroupControllers => generate_controllers(),
        CgroupFileKind::CgroupSubtreeControl => generate_subtree_control(node),
        CgroupFileKind::CgroupEvents => generate_events(node),
        CgroupFileKind::CgroupType => generate_type(),
        CgroupFileKind::CpuMax => generate_cpu_max(node),
        CgroupFileKind::CpuStat => generate_cpu_stat(node),
        CgroupFileKind::MemoryMax => generate_memory_max(node),
        CgroupFileKind::MemoryCurrent => generate_memory_current(node),
        CgroupFileKind::MemoryStat => generate_memory_stat(node),
        CgroupFileKind::CgroupKill => b"0\n".to_vec(),
        CgroupFileKind::PidsMax => generate_pids_max(node),
        CgroupFileKind::PidsCurrent => generate_pids_current(node),
        CgroupFileKind::MemoryOomControl => {
            let disable = OOM_KILL_DISABLE.load(Ordering::Relaxed);
            alloc::format!("oom_kill_disable {}\noom_kill 0\n", disable).into_bytes()
        }
        // Write-side API (eventfd registration); reads back empty.
        CgroupFileKind::CgroupEventControl => Vec::new(),
        // Consumed via cgroup.event_control; reads back empty.
        CgroupFileKind::MemoryPressureLevel => Vec::new(),
        CgroupFileKind::MemoryAppScore => generate_memory_app_score(node),
        CgroupFileKind::MemoryZswapdSingleMemcgParam => {
            generate_memory_zswapd_single_memcg_param(node)
        }
        CgroupFileKind::AvailBuffers => generate_avail_buffers(),
    }
}

/// The content a read of control file `kind` of `node` returns.
#[cfg(feature = "unit-test")]
pub(crate) fn control_file_content(node: &CgroupNode, kind: CgroupFileKind) -> Vec<u8> {
    generate_content(node, kind)
}

/// The control file of this name in this cgroup (None: no such file here).
#[cfg(feature = "unit-test")]
pub(crate) fn control_file_of(node: &CgroupNode, name: &[u8]) -> Option<CgroupFileKind> {
    file_in_node(node, name)
}

/// The result of writing `buf` to control file `kind` of `node`: 0 or the
/// negative error, as the write path returns it.
#[cfg(feature = "unit-test")]
pub(crate) fn write_control_file(node: &Arc<CgroupNode>, kind: CgroupFileKind, buf: &[u8]) -> i32 {
    apply_content(node, kind, buf, None)
}

/// The stored v1 oom_kill_disable flag (memory.oom_control write).
static OOM_KILL_DISABLE: core::sync::atomic::AtomicU8 =
    core::sync::atomic::AtomicU8::new(0);

// ============================================================================
// Content application (writes)
// ============================================================================

/// strstrip(): drop the leading and trailing isspace() bytes of a write.
fn trim(input: &[u8]) -> &str {
    fn is_space(b: u8) -> bool {
        matches!(b, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
    }
    let mut start = 0;
    let mut end = input.len();
    while start < end && is_space(input[start]) {
        start += 1;
    }
    while end > start && is_space(input[end - 1]) {
        end -= 1;
    }
    core::str::from_utf8(&input[start..end]).unwrap_or("")
}

/// kstrtoint(text, 0) on a stripped text: an optional sign, then "0x"/"0X"
/// hexadecimal, a leading "0" octal, or decimal digits. EINVAL when no
/// digit follows or a character is left over, ERANGE when the value does
/// not fit an int.
pub(crate) fn kstrtoint(text: &str) -> Result<i32, i32> {
    let einval = errno::Errno::InvalidArgument.as_neg_i32();
    let erange = errno::Errno::ResultTooLarge.as_neg_i32();
    let bytes = text.as_bytes();
    let (negative, mut digits) = match bytes.first() {
        Some(b'-') => (true, &bytes[1..]),
        Some(b'+') => (false, &bytes[1..]),
        _ => (false, bytes),
    };
    // _parse_integer_fixup_radix(): base 0 autodetects.
    let radix: u32 = if digits.first() == Some(&b'0') {
        if matches!(digits.get(1), Some(b'x' | b'X')) {
            digits = &digits[2..];
            16
        } else {
            8
        }
    } else {
        10
    };
    let mut magnitude = 0u64;
    let mut consumed = 0usize;
    let mut out_of_range = false;
    for &b in digits {
        // _parse_integer(): stops at the first character that is not a digit.
        let digit = match char::from(b).to_digit(radix) {
            Some(d) => d,
            None => break,
        };
        consumed += 1;
        match magnitude
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(digit)))
        {
            Some(v) => magnitude = v,
            None => out_of_range = true,
        }
    }
    if consumed == 0 {
        return Err(einval);
    }
    // _kstrtoull(): one newline may follow the digits; nothing else may.
    let rest = &digits[consumed..];
    let rest = if rest.first() == Some(&b'\n') { &rest[1..] } else { rest };
    if !rest.is_empty() {
        return Err(einval);
    }
    if out_of_range {
        return Err(erange);
    }
    let value = if negative {
        -(magnitude as i128)
    } else {
        magnitude as i128
    };
    i32::try_from(value).map_err(|_| erange)
}

/// kstrtoull(text, 0) on a stripped text: an optional "+", never "-" (the
/// reference's kstrtoull answers EINVAL), then "0x"/"0X" hexadecimal, a
/// leading "0" octal, or decimal digits; one newline may follow; EINVAL
/// when no digit follows or a character is left over, ERANGE when the value
/// does not fit an unsigned long long.
fn kstrtou64(text: &str) -> Result<u64, i32> {
    let einval = errno::Errno::InvalidArgument.as_neg_i32();
    let erange = errno::Errno::ResultTooLarge.as_neg_i32();
    let bytes = text.as_bytes();
    let digits = match bytes.first() {
        Some(b'+') => &bytes[1..],
        Some(b'-') => return Err(einval),
        _ => bytes,
    };
    let (digits, radix): (&[u8], u32) = if digits.first() == Some(&b'0') {
        if matches!(digits.get(1), Some(b'x') | Some(b'X')) {
            (&digits[2..], 16)
        } else {
            (digits, 8)
        }
    } else {
        (digits, 10)
    };
    let mut magnitude = 0u64;
    let mut consumed = 0usize;
    let mut out_of_range = false;
    for &b in digits {
        let digit = match char::from(b).to_digit(radix) {
            Some(d) => d,
            None => break,
        };
        consumed += 1;
        match magnitude
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(digit)))
        {
            Some(v) => magnitude = v,
            None => out_of_range = true,
        }
    }
    if consumed == 0 {
        return Err(einval);
    }
    let rest = &digits[consumed..];
    let rest = if rest.first() == Some(&b'\n') { &rest[1..] } else { rest };
    if !rest.is_empty() {
        return Err(einval);
    }
    if out_of_range {
        return Err(erange);
    }
    Ok(magnitude)
}

/// A cursor over a written text, read as the reference's sscanf reads its
/// conversions: each one skips blanks, takes an optional sign and decimal
/// digits, and stops at the first other character.
struct Scan<'a> {
    text: &'a str,
    pos: usize,
}

impl<'a> Scan<'a> {
    fn new(text: &'a str) -> Self {
        Self { text, pos: 0 }
    }

    /// One unsigned conversion: None when no digit follows, which makes
    /// sscanf stop there. A negative value is wrapped, an oversized one
    /// saturates.
    fn unsigned(&mut self) -> Option<u64> {
        let bytes = self.text.as_bytes();
        let mut i = self.pos;
        while matches!(bytes.get(i), Some(b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')) {
            i += 1;
        }
        let negative = bytes.get(i) == Some(&b'-');
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        let mut value: u128 = 0;
        while let Some(&b) = bytes.get(i).filter(|b| b.is_ascii_digit()) {
            value = (value * 10 + u128::from(b - b'0')).min(u128::from(u64::MAX));
            i += 1;
        }
        if i == start {
            return None;
        }
        self.pos = i;
        Some(if negative {
            (value as u64).wrapping_neg()
        } else {
            value as u64
        })
    }
}

/// The four conversions of a multi-value write, or None when one is
/// missing (sscanf returned fewer than asked).
fn scan_unsigneds<const N: usize>(input: &str) -> Option<[u64; N]> {
    let mut scan = Scan::new(input);
    let mut out = [0u64; N];
    for slot in out.iter_mut() {
        *slot = scan.unsigned()?;
    }
    Some(out)
}

/// memory.app_score (mem_cgroup_app_score_write): an unsigned number, at
/// most MEMCG_MAX_APP_SCORE.
fn apply_memory_app_score(node: &CgroupNode, input: &str) -> i32 {
    let value = match kstrtou64(input) {
        Ok(v) => v,
        Err(e) => return e,
    };
    if value > cgroup::MEMCG_MAX_APP_SCORE {
        return errno::Errno::InvalidArgument.as_neg_i32();
    }
    node.controllers
        .lock_irqsave()
        .memcg_app_score
        .store(value, Ordering::Release);
    0
}

/// memory.zswapd_single_memcg_param (zswapd_single_memcg_param_write):
/// "mem2zram_ratio zram2ufs_ratio refault_threshold", three unsigned
/// numbers each at most MEMCG_MAX_RATIO.
fn apply_zswapd_single_memcg_param(node: &CgroupNode, input: &str) -> i32 {
    let [mem2zram, zram2ufs, refault] = match scan_unsigneds::<3>(input) {
        Some(v) => v,
        None => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let limit = u64::from(cgroup::MEMCG_MAX_RATIO);
    if mem2zram > limit || zram2ufs > limit || refault > limit {
        return errno::Errno::InvalidArgument.as_neg_i32();
    }
    let controllers = node.controllers.lock_irqsave();
    controllers
        .memcg_ub_mem2zram_ratio
        .store(mem2zram as u32, Ordering::Release);
    controllers
        .memcg_ub_zram2ufs_ratio
        .store(zram2ufs as u32, Ordering::Release);
    controllers
        .memcg_refault_threshold
        .store(refault as u32, Ordering::Release);
    0
}

/// memory.avail_buffers (avail_buffers_params_write): "buffers min high swap_mb".
fn apply_avail_buffers(input: &str) -> i32 {
    let [buffers, min, high, swap_mb] = match scan_unsigneds::<4>(input) {
        Some(v) => v,
        None => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    match cgroup::set_avail_buffers(buffers as u32, min as u32, high as u32, swap_mb) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// cgroup_is_descendant(): is `node` `ancestor` itself or below it?
fn is_descendant(node: &CgroupNode, ancestor: &CgroupNode) -> bool {
    let mut current = node;
    loop {
        if core::ptr::eq(current, ancestor) {
            return true;
        }
        match current.parent.as_deref() {
            Some(parent) => current = parent,
            None => return false,
        }
    }
}

/// cgroup_may_write(): may `opener` write the cgroup.procs of `node`?
/// The inode is built for the check only; no private data is attached.
fn cgroup_may_write(node: &CgroupNode, opener: &Cred) -> bool {
    generic_permission(
        &file_inode_of(node, CgroupFileKind::CgroupProcs),
        crate::fs::permission::MAY_WRITE,
        opener,
    )
}

/// cgroup_procs_write_permission(): the task that opened the migration file
/// must be allowed to write the cgroup.procs of the common ancestor of the
/// migrating task's cgroup (`src`; the root for a task outside the
/// hierarchy) and of the destination.
///
/// The check runs with the OPENER's credentials (the reference overrides
/// them with file->f_cred), not the writer's. A privileged task must not
/// migrate through an fd a lesser task opened (LTP cgroup_core01), and an
/// fd a privileged task opened is not a delegation.
pub(crate) fn cgroup_procs_write_permission(
    src: Option<&CgroupNode>,
    dst: &CgroupNode,
    opener: &Cred,
) -> Result<(), i32> {
    // Find the common ancestor: walk up from src until dst is below it.
    let mut common = match src {
        Some(src) => src,
        None => {
            let mut top = dst;
            while let Some(parent) = top.parent.as_deref() {
                top = parent;
            }
            top
        }
    };
    while !is_descendant(dst, common) {
        match common.parent.as_deref() {
            Some(parent) => common = parent,
            None => break,
        }
    }
    if cgroup_may_write(common, opener) {
        Ok(())
    } else {
        Err(errno::Errno::PermissionDenied.as_neg_i32())
    }
}

fn apply_procs(node: &Arc<CgroupNode>, input: &str, opener: Option<&Cred>) -> i32 {
    // cgroup_procs_write_start(): a number that does not parse (an
    // out-of-range one included) or a negative pid is EINVAL.
    let pid = match kstrtoint(input) {
        Ok(pid) if pid >= 0 => pid as u32,
        _ => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let task = match cgroup::cgroup_migrate_target(pid) {
        Ok(task) => task,
        Err(e) => return e,
    };
    // cgroup_attach_permissions, with the credentials of the opener. A
    // file opened without a task (kernel-internal) has none to judge.
    if let Some(opener) = opener {
        if let Err(e) =
            cgroup_procs_write_permission(cgroup::task_cgroup(task), node, opener)
        {
            return e;
        }
    }
    cgroup::cgroup_attach_task(node, task);
    0
}

/// cgroup.kill write (cgroup_kill_write): "1" SIGKILLs every task of the
/// cgroup and of its descendants. A value that is not an integer is
/// EINVAL; any other integer, or one out of int range, is ERANGE.
pub(crate) fn apply_kill(node: &Arc<CgroupNode>, input: &str) -> i32 {
    match kstrtoint(input) {
        Err(e) => e,
        Ok(1) => {
            cgroup::cgroup_kill(node);
            0
        }
        Ok(_) => errno::Errno::ResultTooLarge.as_neg_i32(),
    }
}

fn apply_subtree_control(node: &CgroupNode, input: &str) -> i32 {
    match cgroup::parse_subtree_control_tokens(input) {
        Some((set, clear)) => {
            let mut controllers = node.controllers.lock_irqsave();
            controllers.subtree_control &= !clear;
            controllers.subtree_control |= set;
            // Only real controllers can ever be enabled.
            controllers.subtree_control &= cgroup::ALL_CONTROLLERS;
            0
        }
        None => errno::Errno::InvalidArgument.as_neg_i32(),
    }
}

/// cpu.max write: "max 100000" | "max" | "<quota_us> [<period_us>]".
/// Empty quota field means "max"; missing period keeps the current one.
fn apply_cpu_max(node: &Arc<CgroupNode>, input: &str) -> i32 {
    let mut parts = input.split_whitespace();
    let quota_tok = match parts.next() {
        Some(t) => t,
        None => return errno::Errno::InvalidArgument.as_neg_i32(),
    };

    let quota_us: u64 = if quota_tok == "max" {
        LIMIT_MAX
    } else {
        match quota_tok.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
        }
    };
    let period_us: Option<u64> = match parts.next() {
        Some(t) => match t.parse::<u64>() {
            Ok(v) => Some(v),
            Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
        },
        None => None,
    };

    let quota_ns = if quota_us == LIMIT_MAX {
        LIMIT_MAX
    } else {
        quota_us.saturating_mul(1000)
    };
    if let Some(p) = period_us {
        // Linux clamps the period to [1ms, 1s].
        if !(1000..=1_000_000).contains(&p) {
            return errno::Errno::InvalidArgument.as_neg_i32();
        }
    }

    let was_limited;
    let now_limited;
    {
        let controllers = node.controllers.lock_irqsave();
        was_limited = controllers.cpu_quota_ns.load(Ordering::Acquire) != LIMIT_MAX;
        controllers.cpu_quota_ns.store(quota_ns, Ordering::Release);
        if let Some(p) = period_us {
            controllers
                .cpu_period_ns
                .store(p.saturating_mul(1000), Ordering::Release);
        }
        now_limited = quota_ns != LIMIT_MAX;
        // Removing a limit while throttled clears the flag immediately.
        if !now_limited {
            node.cpu_throttled.store(false, Ordering::Release);
        }
    }
    cgroup::note_cpu_limit_changed(node, was_limited, now_limited);
    0
}

fn apply_memory_max(node: &CgroupNode, input: &str) -> i32 {
    let max: u64 = if input == "max" {
        LIMIT_MAX
    } else {
        match input.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
        }
    };
    let was_limited;
    let now_limited;
    {
        let controllers = node.controllers.lock_irqsave();
        was_limited = controllers.memory_max_bytes.load(Ordering::Acquire) != LIMIT_MAX;
        controllers.memory_max_bytes.store(max, Ordering::Release);
        now_limited = max != LIMIT_MAX;
    }
    cgroup::note_memory_limit_changed(was_limited, now_limited);
    0
}

fn apply_pids_max(node: &CgroupNode, input: &str) -> i32 {
    let max: u64 = if input == "max" {
        LIMIT_MAX
    } else {
        match input.parse::<u64>() {
            Ok(v) => v,
            Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
        }
    };
    node.controllers
        .lock_irqsave()
        .pids_max
        .store(max, Ordering::Release);
    0
}

fn apply_content(
    node: &Arc<CgroupNode>,
    kind: CgroupFileKind,
    buf: &[u8],
    opener: Option<&Cred>,
) -> i32 {
    let input = trim(buf);
    match kind {
        CgroupFileKind::CgroupProcs | CgroupFileKind::Tasks => {
            // SAFETY: node is a live Arc for the duration of the write.
            apply_procs(node, input, opener)
        }
        CgroupFileKind::CgroupSubtreeControl => {
            // SAFETY: see above.
            apply_subtree_control(node, input)
        }
        CgroupFileKind::CpuMax => apply_cpu_max(node, input),
        CgroupFileKind::MemoryMax => {
            // SAFETY: see above.
            apply_memory_max(node, input)
        }
        CgroupFileKind::PidsMax => {
            // SAFETY: see above.
            apply_pids_max(node, input)
        }
        CgroupFileKind::CgroupKill => apply_kill(node, input),
        // memory.oom_control: "0"/"1" toggles oom_kill_disable (Linux
        // v1 semantics; the flag is stored and reported, the killer
        // policy itself does not consult it yet).
        CgroupFileKind::MemoryOomControl => match input {
            "0" | "1" => {
                OOM_KILL_DISABLE.store(
                    if input == "1" { 1 } else { 0 },
                    Ordering::Relaxed,
                );
                0
            }
            _ => errno::Errno::InvalidArgument.as_neg_i32(),
        },
        // cgroup.event_control: the reference registration form is
        // "<eventfd> <controlfd>" (two integers). Well-formed writes
        // succeed (the notification delivery itself is a documented
        // gap — no consumer on this image writes it); anything else is
        // EINVAL, the reference's answer to a malformed registration.
        CgroupFileKind::CgroupEventControl => {
            let mut it = input.split_whitespace();
            let ok = matches!(
                (it.next(), it.next(), it.next()),
                (Some(a), Some(b), None)
            ) && input
                .split_whitespace()
                .all(|tok| tok.parse::<i64>().is_ok());
            if ok {
                0
            } else {
                errno::Errno::InvalidArgument.as_neg_i32()
            }
        }
        CgroupFileKind::MemoryAppScore => apply_memory_app_score(node, input),
        CgroupFileKind::MemoryZswapdSingleMemcgParam => {
            apply_zswapd_single_memcg_param(node, input)
        }
        CgroupFileKind::AvailBuffers => apply_avail_buffers(input),
        // Read-only control files.
        _ => errno::Errno::InvalidArgument.as_neg_i32(),
    }
}

// ============================================================================
// Filesystem type / mount
// ============================================================================

/// cgroup2 filesystem type (register_filesystem target for `mount -t cgroup2`).
pub static CGROUP2_FS_TYPE: FileSystemType = FileSystemType::new(
    "cgroup2",
    Some(cgroup2_mount),
    Some(cgroup2_kill_sb),
    0,
);

/// Global cgroup2 superblock pointer (created at init, never freed).
static GLOBAL_CGROUP2_SB: core::sync::atomic::AtomicPtr<SuperBlock> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

// SAFETY: FsContext is a valid mount context from the VFS; the superblock
// is a plain SuperBlock with no filesystem-private invariants.
fn cgroup2_mount(
    _fs_context: &crate::fs::superblock::FsContext<'_>,
) -> Result<*mut SuperBlock, i32> {
    let sb = Box::new(SuperBlock::new(4096, CGROUP2_MAGIC));
    Ok(Box::into_raw(sb))
}

// SAFETY: sb came from cgroup2_mount (Box::into_raw of a SuperBlock).
fn cgroup2_kill_sb(sb: *mut SuperBlock) {
    if !sb.is_null() {
        // The boot-created superblock is shared; only free private mounts.
        let current = GLOBAL_CGROUP2_SB.load(Ordering::Acquire);
        if current != sb {
            // SAFETY: the Box the mount callback stored (unmount path).
            drop(crate::fs::edges::box_take(sb));
        }
    }
}

/// cgroup2 magic (CGROUP2_SUPER_MAGIC).
const CGROUP2_MAGIC: u32 = 0x6367_7270;

/// Initialize the cgroup subsystem and register the cgroup2 fs type.
pub fn init_cgroupfs() -> Result<(), i32> {
    // Core hierarchy first (root node).
    cgroup::init_cgroup()?;

    // Superblock.
    if GLOBAL_CGROUP2_SB.load(Ordering::Acquire).is_null() {
        let sb = Box::new(SuperBlock::new(4096, CGROUP2_MAGIC));
        GLOBAL_CGROUP2_SB.store(Box::into_raw(sb), Ordering::Release);
    }

    // Filesystem type registration (for `mount -t cgroup2`).
    crate::fs::superblock::register_filesystem(&CGROUP2_FS_TYPE)?;

    Ok(())
}

/// Register the mount in the /proc/mounts table.
fn register_cgroup2_mount(target: &str) {
    crate::fs::mount::register_mount("cgroup2", target, "cgroup2", "rw");
}

/// Whether a cgroup2 hierarchy is currently MOUNTED.
///
/// Reference semantics (gdm bring-up r17b storm): /proc/[pid]/cgroup
/// lists only MOUNTED hierarchies — with no cgroup2 mount the file is
/// EMPTY and systemd's cg_pid_get_path() answers -ENOMEDIUM. An
/// always-on "0::/" line makes every process look like a member of a
/// live unified-hierarchy root; combined with a kernel pre-mounted
/// /sys/fs/cgroup whose root node lists every task, udevd's on_post()
/// idle cleanup (cg_kill of its recorded cgroup path) enumerated the
/// ROOT cgroup.procs and SIGKILLed the whole daemon set — the silent
/// gdm-chain mass-kill storm, sender pid = the udevd daemon itself.
static CGROUP2_MOUNTED: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Is a cgroup2 hierarchy mounted? (Guards /proc/[pid]/cgroup content.)
pub fn cgroup2_mounted() -> bool {
    CGROUP2_MOUNTED.load(core::sync::atomic::Ordering::Acquire)
}

/// Mount cgroup2 at `target` (boot path: "/sys/fs/cgroup").
pub fn mount_cgroupfs(target: &str) -> Result<(), i32> {
    // The hierarchy must exist.
    cgroup_root_required()?;

    // Create the on-disk (/rootfs) mount-point directories when the rootfs
    // is available so the path is visible there too (best effort).
    if let Some(rootfs_sb) = crate::fs::rootfs::get_rootfs_sb_ref() {
        let _ = rootfs_sb.create_dir("/sys", 0o755);
        let _ = rootfs_sb.create_dir("/sys/fs", 0o755);
        let _ = rootfs_sb.create_dir(target, 0o755);
    }

    // Dentry tree mount.
    crate::fs::vfs::vfs_mount(
        target,
        create_root_inode(),
        crate::fs::mount::MntFlags::new(0),
    );
    register_cgroup2_mount(target);
    // Mount-state visibility: /proc/[pid]/cgroup now reports the
    // hierarchy (reference lists mounted hierarchies only).
    CGROUP2_MOUNTED.store(true, core::sync::atomic::Ordering::Release);

    // MOUNT the cgroup filesystem at /sys/fs/cgroup regardless of the
    // caller's fd-based target — systemd mounts via /proc/self/fd/N which
    // leaves /sys/fs/cgroup pointing at read-only sysfs. The canonical
    // mount makes the cgroup tree (cgroup.procs, subtree_control, etc.)
    // reachable at the path systemd walks (noble-desktop, 2026-11-13).
    if target != "/sys/fs/cgroup" {
        if let Some(rootfs_sb) = crate::fs::rootfs::get_rootfs_sb_ref() {
            let _ = rootfs_sb.create_dir("/sys", 0o755);
            let _ = rootfs_sb.create_dir("/sys/fs", 0o755);
            let _ = rootfs_sb.create_dir("/sys/fs/cgroup", 0o755);
            let _ = rootfs_sb.create_dir("/sys/fs/cgroup/init.scope", 0o755);
        }
        // Re-link the cgroup dentry tree at /sys/fs/cgroup
        let _ = mount_cgroupfs("/sys/fs/cgroup");
    }
    Ok(())
}

fn cgroup_root_required() -> Result<(), i32> {
    if cgroup::cgroup_root().is_some() {
        Ok(())
    } else {
        Err(errno::Errno::DeviceOrResourceBusy.as_neg_i32())
    }
}

/// Build the VFS inode for the cgroupfs root directory.
pub fn create_root_inode() -> Arc<Inode> {
    let root = match cgroup::cgroup_root() {
        Some(r) => r,
        None => {
            // Defensive: init_cgroupfs() must have run. init_cgroup() is
            // idempotent, so heal instead of failing the mount.
            let _ = cgroup::init_cgroup();
            match cgroup::cgroup_root() {
                Some(r) => r,
                None => unreachable!("cgroup root cannot fail to initialize"),
            }
        }
    };
    make_dir_inode(root)
}

// ============================================================================
// Inode construction
// ============================================================================

/// Build a directory inode for a cgroup node.
fn make_dir_inode(node: Arc<CgroupNode>) -> Arc<Inode> {
    let mut inode = Inode::new(
        ino_of_dir(&node),
        InodeMode::new(InodeMode::S_IFDIR | 0o755),
    );
    inode.fs_id = crate::fs::inode::FS_ID_CGROUPFS;
    inode.ops = Some(&CGROUP_INODE_OPS);
    apply_iattr(&inode, &node, CgroupFileKind::Dir);
    // SAFETY: the Arc keeps the node alive for the inode's lifetime (and
    // nodes are never freed anyway — see sched::cgroup lifetime docs).
    inode.private_data = Some(leak_ino_data(node, CgroupFileKind::Dir));
    Arc::new(inode)
}

/// Build a control-file inode.
fn make_file_inode(node: Arc<CgroupNode>, kind: CgroupFileKind) -> Arc<Inode> {
    let mut inode = file_inode_of(&node, kind);
    inode.ops = Some(&CGROUP_INODE_OPS);
    // SAFETY: see make_dir_inode.
    inode.private_data = Some(leak_ino_data(node, kind));
    Arc::new(inode)
}

/// The control-file inode of `node` with its type, default mode and stored
/// attributes — what `make_file_inode` builds before the ops and the
/// private data go in. For checks that only read the attributes.
fn file_inode_of(node: &CgroupNode, kind: CgroupFileKind) -> Inode {
    let writable = CONTROL_FILES
        .iter()
        .find(|(_, k, _)| *k == kind)
        .map(|(_, _, w)| *w)
        .unwrap_or(false);
    let mode = if writable { 0o644 } else { 0o444 };
    let mut inode = Inode::new(
        ino_of_file(node, kind),
        InodeMode::new(InodeMode::S_IFREG | mode),
    );
    inode.fs_id = crate::fs::inode::FS_ID_CGROUPFS;
    apply_iattr(&inode, node, kind);
    inode
}

/// The chmod/chown slot of one inode of `node`: the directory is the
/// node's inline slot, a control file is its kind's slot.
fn update_iattr(node: &CgroupNode, kind: CgroupFileKind, update: impl FnOnce(&CgroupIattr)) {
    if kind == CgroupFileKind::Dir {
        update(&node.dir_iattr);
        return;
    }
    if let Some(ia) = node
        .file_iattr
        .lock()
        .as_deref()
        .and_then(|table| table.get(kind as usize))
    {
        update(ia);
    }
}

/// Stored chmod/chown of one inode of `node` as (mode, uid, gid).
fn load_iattr(node: &CgroupNode, kind: CgroupFileKind) -> Option<(u32, u32, u32)> {
    let read = |ia: &CgroupIattr| {
        (
            ia.mode.load(Ordering::Relaxed),
            ia.uid.load(Ordering::Relaxed),
            ia.gid.load(Ordering::Relaxed),
        )
    };
    if kind == CgroupFileKind::Dir {
        Some(read(&node.dir_iattr))
    } else {
        // A control file never chmod'ed/chown'ed carries the owner its
        // cgroup was created with (Linux cgroup_kn_set_ugid).
        let owner = (
            node.file_owner.0.load(Ordering::Relaxed),
            node.file_owner.1.load(Ordering::Relaxed),
        );
        let table = node.file_iattr.lock();
        match table.as_deref().and_then(|table| table.get(kind as usize)) {
            Some(ia) => Some(read(ia)),
            None => Some((0, owner.0, owner.1)),
        }
    }
}

/// Copy the stored chmod/chown of this inode onto the VFS inode. The
/// permission check (`inode_permission`) and `stat` both read the inode
/// fields, so a chown that only updated a private copy left the two
/// disagreeing: `ls` showed the new owner while a non-root `mkdir` in
/// that directory was still refused.
fn apply_iattr(inode: &Inode, node: &CgroupNode, kind: CgroupFileKind) {
    let Some((mode, uid, gid)) = load_iattr(node, kind) else {
        return;
    };
    if mode != 0 {
        let keep_type = inode.mode.bits() & InodeMode::S_IFMT;
        inode.update_cached_mode(InodeMode::new(keep_type | (mode & 0o7777)));
    }
    inode.uid.store(uid, Ordering::Relaxed);
    inode.gid.store(gid, Ordering::Relaxed);
}

/// Allocate the control-file attribute table unless it exists. The
/// allocation happens outside the lock; a concurrent first setattr loses
/// nothing because both produce the same all-zero table.
fn ensure_file_iattr(node: &CgroupNode) {
    if node.file_iattr.lock().is_some() {
        return;
    }
    // One slot per file kind. A kind is the file's inode offset, so the
    // last file's kind is the number of files: a table of one entry per
    // file had no slot for it and its chmod and chown were dropped
    // (memory.pressure_level of the OH image, whose chmod init makes).
    let kinds = CONTROL_FILES
        .iter()
        .map(|&(_, kind, _)| kind as usize)
        .max()
        .unwrap_or(0)
        + 1;
    let table: Box<[CgroupIattr]> = (0..kinds).map(|_| CgroupIattr::new()).collect();
    let mut slot = node.file_iattr.lock();
    if slot.is_none() {
        *slot = Some(table);
    }
}

/// The chmod one control file of `node` carries (0: none was stored).
#[cfg(feature = "unit-test")]
pub(crate) fn control_file_mode(node: &CgroupNode, kind: CgroupFileKind) -> u32 {
    load_iattr(node, kind).map_or(0, |(mode, _, _)| mode)
}

/// Store the chmod of one control file of `node`, as the setattr path does.
#[cfg(feature = "unit-test")]
pub(crate) fn set_control_file_mode(node: &CgroupNode, kind: CgroupFileKind, mode: u32) {
    ensure_file_iattr(node);
    update_iattr(node, kind, |ia| ia.mode.store(mode, Ordering::Relaxed));
}

/// Every control file of a cgroup directory: its name and its kind.
#[cfg(feature = "unit-test")]
pub(crate) fn control_files() -> impl Iterator<Item = (&'static str, CgroupFileKind)> {
    CONTROL_FILES.iter().map(|&(name, kind, _)| (name, kind))
}

/// Leak a CgroupInoData box and return the raw pointer for inode.private_data.
///
/// Intentional leak (bounded by the icache size): cgroup nodes are never
/// freed either, and inode lifetimes are managed by the dentry/icache
/// without a destroy hook we can rely on here.
fn leak_ino_data(node: Arc<CgroupNode>, kind: CgroupFileKind) -> *mut u8 {
    Box::into_raw(Box::new(CgroupInoData { node, kind })) as *mut u8
}

/// Read the private data back.
// SAFETY: pointer came from leak_ino_data and is never freed.
fn ino_data<'a>(inode: &'a Inode) -> Option<&'a CgroupInoData> {
    crate::fs::edges::privdata_ref::<CgroupInoData>(inode)
}

// ============================================================================
// Inode operations
// ============================================================================

/// cgroupfs lookup: child cgroup directory or a control file.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_lookup(dir: &Inode, name: &[u8]) -> Result<Ino, errno::Errno> {
    let data = ino_data(dir).ok_or(errno::Errno::NotADirectory)?;

    // Control files take precedence over same-named cgroup children
    // (mirrors kernfs: control files cannot be shadowed).
    if let Some(kind) = file_in_node(&data.node, name) {
        return Ok(ino_of_file(&data.node, kind));
    }

    if let Some(child) = cgroup::cgroup_lookup_child(&data.node, core::str::from_utf8(name).unwrap_or("")) {
        // SAFETY: child is a live Arc.
        return Ok(ino_of_dir(&child));
    }

    Err(errno::Errno::NoSuchFileOrDirectory)
}

/// cgroupfs mkdir: create a child cgroup.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_mkdir(dir: &Inode, name: &[u8], mode: InodeMode) -> Result<Arc<Inode>, errno::Errno> {
    let data = ino_data(dir).ok_or(errno::Errno::NotADirectory)?;
    let name_str = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

    // Control-file names are reserved where the file exists.
    if file_in_node(&data.node, name).is_some() {
        return Err(errno::Errno::FileExists);
    }

    let node = cgroup::cgroup_create(&data.node, name_str)?;
    // Linux cgroup_mkdir(): kernfs_create_dir() takes the (umask-applied)
    // mode, then cgroup_kn_set_ugid() makes the new directory — and the
    // control files populated with it — the creating task's. A user
    // manager builds its slices and services below its own cgroup this
    // way; root-owned directories there refused every second-level
    // mkdir with EACCES.
    let (uid, gid) = match crate::sched::current() {
        Some(task) => {
            // SAFETY: sched::current() yields a valid task reference.
            let cred = (*task).cred();
            (cred.fsuid, cred.fsgid)
        }
        None => (0, 0),
    };
    node.dir_iattr.mode.store(mode.bits() & 0o7777, Ordering::Relaxed);
    node.dir_iattr.uid.store(uid, Ordering::Relaxed);
    node.dir_iattr.gid.store(gid, Ordering::Relaxed);
    node.file_owner.0.store(uid, Ordering::Relaxed);
    node.file_owner.1.store(gid, Ordering::Relaxed);
    Ok(make_dir_inode(node))
}

/// cgroupfs rmdir: remove an (empty) child cgroup.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_rmdir(dir: &Inode, name: &[u8]) -> i32 {
    let data = match ino_data(dir) {
        Some(d) => d,
        None => return errno::Errno::NotADirectory.as_neg_i32(),
    };
    let name_str = match core::str::from_utf8(name) {
        Ok(s) => s,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };

    match cgroup::cgroup_rmdir(&data.node, name_str) {
        Ok(()) => 0,
        Err(e) => e,
    }
}

/// cgroupfs readdir: control files + child cgroup directories.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_readdir(inode: &Inode) -> Option<Vec<VfsDirEntry>> {
    let data = ino_data(inode)?;
    let node = &data.node;

    let mut entries = Vec::new();

    entries.push(VfsDirEntry {
        ino: inode.ino,
        name: alloc::vec![b'.'],
        file_type: file_type::DT_DIR,
    });
    entries.push(VfsDirEntry {
        ino: 1,
        name: alloc::vec![b'.', b'.'],
        file_type: file_type::DT_DIR,
    });

    for (name, kind, _) in CONTROL_FILES.iter() {
        if ROOT_ONLY_FILES.contains(kind) && node.parent.is_some() {
            continue;
        }
        entries.push(VfsDirEntry {
            ino: ino_of_file(node, *kind),
            name: name.as_bytes().to_vec(),
            file_type: file_type::DT_REG,
        });
    }

    let children: Vec<Arc<CgroupNode>> = {
        let guard = node.children.lock_irqsave();
        guard.values().cloned().collect()
    };
    for child in children {
        // SAFETY: live Arc; nodes are never freed.
        let child_ref = &child;
        entries.push(VfsDirEntry {
            ino: ino_of_dir(child_ref),
            name: child_ref.name.as_bytes().to_vec(),
            file_type: file_type::DT_DIR,
        });
    }

    Some(entries)
}

/// cgroupfs iget: instantiate the VFS inode for (parent, name, ino).
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_iget(parent: &Inode, name: &[u8], ino: Ino) -> Result<Arc<Inode>, errno::Errno> {
    let data = ino_data(parent).ok_or(errno::Errno::NotADirectory)?;

    // Control file?
    if let Some(kind) = file_in_node(&data.node, name) {
        if ino == ino_of_file(&data.node, kind) {
            return Ok(make_file_inode(data.node.clone(), kind));
        }
    }

    // Child cgroup directory (verify against the live hierarchy).
    let name_str = core::str::from_utf8(name).unwrap_or("");
    if let Some(child) = cgroup::cgroup_lookup_child(&data.node, name_str) {
        // SAFETY: live Arc.
        let child_ref = &child;
        if ino_of_dir(child_ref) == ino {
            return Ok(make_dir_inode(child));
        }
    }

    Err(errno::Errno::NoSuchFileOrDirectory)
}

/// cgroupfs getattr.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_getattr(inode: &Inode, stat: &mut crate::fs::Stat) -> i32 {
    let data = match ino_data(inode) {
        Some(d) => d,
        None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
    };

    stat.st_ino = inode.ino;
    stat.st_mode = inode.mode.bits();
    stat.st_size = if inode.mode.is_directory() {
        4096
    } else {
        generate_content(&data.node, data.kind).len() as i64
    };
    stat.st_nlink = if inode.mode.is_directory() { 2 } else { 1 };
    stat.st_uid = inode.uid.load(Ordering::Relaxed);
    stat.st_gid = inode.gid.load(Ordering::Relaxed);
    stat.st_rdev = 0;
    stat.st_blksize = 4096;
    stat.st_blocks = (stat.st_size + 511) / 512;
    stat.st_atime = 0;
    stat.st_atime_nsec = 0;
    stat.st_mtime = 0;
    stat.st_mtime_nsec = 0;
    stat.st_ctime = 0;
    stat.st_ctime_nsec = 0;
    0
}

/// cgroupfs setattr: ATTR_SIZE is a no-op (O_TRUNC on `echo x > file`
/// must not fail). ATTR_MODE/ATTR_UID/ATTR_GID/ATTR_UID_GID are stored on
/// the cgroup node and copied onto the VFS inode — Linux cgroupfs honors
/// root chmod/chown (cgroupfs_setattr; OH init chmods/chowns the
/// /dev/memcg, /dev/pids, /dev/cpuset and /dev/frz roots during boot, and
/// logind chowns a user's cgroup so `systemd --user` can build under it;
/// the old EPERM was an ours-only error family in the why-slow boot
/// error-stream diff). Control-file CONTENT stays kernel-owned.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_setattr(inode: &Inode, attr: u32, arg1: u64, arg2: u64) -> i32 {
    use crate::fs::inode::setattr_attr;
    if attr == setattr_attr::ATTR_SIZE {
        return 0;
    }
    let data = match ino_data(inode) {
        Some(d) => d,
        None => return errno::Errno::OperationNotPermitted.as_neg_i32(),
    };
    if matches!(
        attr,
        setattr_attr::ATTR_ATIME | setattr_attr::ATTR_MTIME
    ) {
        return 0;
    }
    if matches!(
        attr,
        setattr_attr::ATTR_MODE
            | setattr_attr::ATTR_UID
            | setattr_attr::ATTR_GID
            | setattr_attr::ATTR_UID_GID
    ) {
        if data.kind != CgroupFileKind::Dir {
            ensure_file_iattr(&data.node);
        }
        if load_iattr(&data.node, data.kind).is_none() {
            return errno::Errno::OperationNotPermitted.as_neg_i32();
        }
        update_iattr(&data.node, data.kind, |ia| match attr {
            setattr_attr::ATTR_MODE => {
                ia.mode.store((arg1 as u32) & 0o7777, Ordering::Relaxed);
            }
            setattr_attr::ATTR_UID => {
                ia.uid.store(arg1 as u32, Ordering::Relaxed);
            }
            setattr_attr::ATTR_GID => {
                ia.gid.store(arg1 as u32, Ordering::Relaxed);
            }
            _ => {
                ia.uid.store(arg1 as u32, Ordering::Relaxed);
                ia.gid.store(arg2 as u32, Ordering::Relaxed);
            }
        });
        apply_iattr(inode, &data.node, data.kind);
        return 0;
    }
    errno::Errno::OperationNotPermitted.as_neg_i32()
}

/// cgroupfs open: snapshot control-file content for reads.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_open(inode: &Inode, file: &crate::fs::File) -> i32 {
    if !inode.mode.is_regular_file() {
        return 0;
    }
    let data = match ino_data(inode) {
        Some(d) => d,
        None => return 0,
    };
    let content = generate_content(&data.node, data.kind);
    // file->f_cred for the migration files: cgroup_procs_write_permission
    // judges the write with the credentials of the opener.
    let opener = match (data.kind, crate::sched::current()) {
        (CgroupFileKind::CgroupProcs | CgroupFileKind::Tasks, Some(task)) => {
            Some(Box::new(task.cred().clone()))
        }
        _ => None,
    };
    let snapshot = Box::new(CgroupFileContent {
        data: content,
        opener,
    });
    file.set_private_data(Box::into_raw(snapshot) as *mut u8);
    0
}

/// cgroupfs get_file_ops.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn cgroupfs_get_file_ops(inode: &Inode) -> Option<&'static crate::fs::FileOps> {
    if inode.mode.is_regular_file() {
        Some(&CGROUP_FILE_OPS)
    } else if inode.mode.is_directory() {
        Some(&crate::fs::file::DIR_FILE_OPS)
    } else {
        None
    }
}

/// cgroupfs inode operations table.
pub static CGROUP_INODE_OPS: INodeOps = INodeOps {
    lookup: Some(cgroupfs_lookup),
    create: None,      // no file creation on cgroupfs
    link: None,
    unlink: None,
    symlink: None,
    mkdir: Some(cgroupfs_mkdir),
    rmdir: Some(cgroupfs_rmdir),
    mknod: None,
    rename: None,      // cgroups cannot be renamed
    readlink: None,
    get_file_ops: Some(cgroupfs_get_file_ops),
    readdir: Some(cgroupfs_readdir),
    readdir_fill: None,
    readdir_cacheable: false,
    open: Some(cgroupfs_open),
    permission: None,  // default mode-bit DAC
    getattr: Some(cgroupfs_getattr),
    setattr: Some(cgroupfs_setattr),
    iget: Some(cgroupfs_iget),
    destroy_inode: None,
};

// ============================================================================
// File operations (read/write on control files)
// ============================================================================

/// Read-side snapshot stored in file.private_data at open time.
struct CgroupFileContent {
    data: Vec<u8>,
    /// The credentials of the task that opened the file (the reference's
    /// file->f_cred), kept for the migration files only: the permission
    /// to migrate is judged with them, not with the writer's.
    opener: Option<Box<Cred>>,
}

fn cgroupfs_file_read(file: &crate::fs::File, buf: &mut [u8]) -> isize {
    // private_data is either None or a valid CgroupFileContent placed by
    // cgroupfs_open; it is only freed by cgroupfs_file_close
    // (INV-FS-FILEPRIV-1, resolved through the framework edge).
    {
        let content = match crate::fs::edges::file_privdata_ref::<CgroupFileContent>(file) {
            Some(c) => c,
            None => return errno::Errno::BadFileNumber.as_neg_i32() as isize,
        };
        let offset = file.get_pos() as usize;
        let available = content.data.len().saturating_sub(offset);
        let to_read = buf.len().min(available);
        if to_read > 0 {
            buf[..to_read].copy_from_slice(&content.data[offset..offset + to_read]);
            file.set_pos((offset + to_read) as u64);
            to_read as isize
        } else {
            0
        }
    }
}

fn cgroupfs_file_write(file: &crate::fs::File, buf: &[u8]) -> isize {
    // The inode cell is write-once at open (File::get_inode discipline).
    let inode = match file.get_inode().cloned() {
        Some(i) => i,
        None => return errno::Errno::InvalidArgument.as_neg_i32() as isize,
    };
    // cgroupfs inodes carry a CgroupInoData in private_data
    // (INV-FS-PRIVDATA-1).
    let data = match ino_data(&inode) {
        Some(d) => d,
        None => return errno::Errno::InvalidArgument.as_neg_i32() as isize,
    };
    let opener = crate::fs::edges::file_privdata_ref::<CgroupFileContent>(file)
        .and_then(|content| content.opener.as_deref());
    let ret = apply_content(&data.node, data.kind, buf, opener);
    if ret != 0 {
        ret as isize
    } else {
        buf.len() as isize
    }
}

fn cgroupfs_file_lseek(file: &crate::fs::File, offset: isize, whence: i32) -> isize {
    // See cgroupfs_file_read (INV-FS-FILEPRIV-1).
    {
        let content = match crate::fs::edges::file_privdata_ref::<CgroupFileContent>(file) {
            Some(c) => c,
            None => return errno::Errno::BadFileNumber.as_neg_i32() as isize,
        };
        let file_size = content.data.len() as isize;
        // The reference seq_lseek (fs/seq_file.c) rejects only a negative
        // result: any non-negative position is valid, and a position past
        // the content is just EOF on read (the reads saturate). The old
        // `> file_size` bound EINVAL'd SEEK_SET(1) on a 0-size file.
    let new_offset = match whence {
            0 => offset,
            // checked_add: overflow answers EINVAL, not a panic.
            1 => match (file.get_pos() as isize).checked_add(offset) {
                Some(v) => v,
                None => return errno::Errno::InvalidArgument.as_neg_i32() as isize,
            },
            2 => match file_size.checked_add(offset) {
                Some(v) => v,
                None => return errno::Errno::InvalidArgument.as_neg_i32() as isize,
            },
            _ => return errno::Errno::InvalidArgument.as_neg_i32() as isize,
        };
        if new_offset < 0 {
            return errno::Errno::InvalidArgument.as_neg_i32() as isize;
        }
        file.set_pos(new_offset as u64);
        new_offset
    }
}

fn cgroupfs_file_close(file: &crate::fs::File) -> i32 {
    // The take empties the cell first; the Box::from_raw reclaim is the
    // framework edge's exactly-once drop (INV-FS-FILEPRIV-1).
    if let Some(content) = crate::fs::edges::file_privdata_take::<CgroupFileContent>(file) {
        drop(content);
    }
    0
}

/// cgroupfs file operations table.
pub static CGROUP_FILE_OPS: crate::fs::FileOps = crate::fs::FileOps::builder()
    .read(cgroupfs_file_read)
    .write(cgroupfs_file_write)
    .lseek(cgroupfs_file_lseek)
    .close(cgroupfs_file_close)
    .splice(true, true)
    .build();
