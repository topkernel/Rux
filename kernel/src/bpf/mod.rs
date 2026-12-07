//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF subsystem (Phase 1 of the reference-shaped bring-up — user
//! directive 2026-11-29: eBPF is unsupported today and MUST be
//! supported; the reference kernel's design is the template).
//!
//! Phase-1 surface (kernel/bpf/*.c reference shape):
//! - bpf(2) syscall, cmds BPF_MAP_CREATE / MAP_LOOKUP_ELEM /
//!   MAP_UPDATE_ELEM / MAP_DELETE_ELEM / MAP_GET_NEXT_KEY /
//!   BPF_PROG_LOAD, the union'd bpf_attr with the reference's member
//!   offsets and tail-zero forward-compatibility rule.
//! - BPF_MAP_TYPE_HASH + BPF_MAP_TYPE_ARRAY (one Spinlock per map,
//!   storage allocate-once — see map.rs INV notes).
//! - Interpreter over the reference ISA subset (64-bit regs, ALU
//!   32/64, unsigned JMP family + ja/jset/call/exit, mem 1/2/4/8,
//!   LDDW) — interp.rs.
//! - Verifier (register state, per-access bounds, div/mod-zero
//!   protection, back-edge rejection + complexity budget, dead code,
//!   read_ok tracking) — verify.rs. Soundness is the hard constraint:
//!   the interpreter only ever runs programs that passed it
//!   (INV-BPF-VERIFIED-1).
//! - BPF_PROG_TYPE_TRACEPOINT attached through perf_event_open(
//!   PERF_TYPE_TRACEPOINT) + PERF_EVENT_IOC_SET_BPF + ENABLE, firing
//!   from trace::record() — tp.rs.
//!
//! Privilege model: `kernel.unprivileged_bpf_disabled=2` semantics —
//! every bpf(2) command requires CAP_BPF or CAP_SYS_ADMIN (the
//! reference's default since 5.x for all but socket_filter, which this
//! port does not have). Unprivileged callers get EPERM. The
//! /proc/sys/kernel/unprivileged_bpf_disabled file serves the constant
//! 2 (disabled AND locked — the honest self-description of this fixed
//! policy) and refuses writes.
//!
//! Release gating: eBPF is a NORMAL subsystem, not debug-gated (the
//! reference's CONFIG_BPF is default-y); Kernel.toml [features]
//! enable_bpf carries the switch and the syscall answers ENOSYS when
//! it is off — the same behavior as a kernel built without CONFIG_BPF.
//!
//! v1 simplifications (each documented in docs/architecture/bpf.md):
//! registry entries live for the kernel's lifetime (the reference
//! frees on last-fd-close; the fixed-size registry bounds the leak at
//! MAX_MAPS/MAX_PROGS entries), objects carry no fd back-reference
//! tracking, and there is no idr-based BPF_OBJ_GET/PIN surface.

#![allow(clippy::module_inception)]
#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::errno::constants as errno;
use crate::fs::file::{get_file_fd, get_file_fd_install, File, FileFlags, FileOps};
use crate::sync::spinlock::Spinlock;

pub mod interp;
pub mod kprobe;
pub mod map;
pub mod prog;
pub mod tp;
pub mod uapi;
pub mod verify;


use map::BpfMap;
use prog::BpfProg;

// ==================== kernel.bpf_stats_enabled ====================
//
// The reference's runtime-stats toggle (kernel/bpf/syscall.c
// bpf_stats_enabled_handler, static key BPF_PROG_RUN_STATS): when on,
// every program run counts {run_cnt, run_time_ns} into the program
// object (prog::BpfProgStats, accumulated at the interp entry). Off =
// one relaxed load at the interp entry, no accounting. The readout is
// the reference's BPF_OBJ_GET_INFO_BY_FD run-stats block, which is
// Phase 3 surface (the counters accumulate now; the info-by-fd command
// exposing them is not part of this port yet — documented delta).

static STATS_ENABLED: AtomicBool = AtomicBool::new(false);

/// Is per-program run accounting on?
pub fn stats_enabled() -> bool {
    STATS_ENABLED.load(Ordering::Relaxed)
}

/// Set the per-program run accounting (the sysctl write).
pub fn set_stats_enabled(v: bool) {
    STATS_ENABLED.store(v, Ordering::Relaxed);
}

// ==================== kernel.unprivileged_bpf_disabled ====================
//
// The privilege policy the bpf(2) gate enforces is FIXED ON: every
// command requires CAP_BPF or CAP_SYS_ADMIN (see sys_bpf — the
// reference's default since 5.x for everything but socket_filter,
// which this port does not have). Value 2 is the reference's shape for
// a policy that is both disabled-and-locked: unprivileged calls
// refused AND the knob itself no longer writable. The sysctl file
// serves this constant and refuses writes with EPERM — the honest
// self-description of the code's actual policy.

static UNPRIVILEGED_BPF_DISABLED: AtomicU32 = AtomicU32::new(2);

/// The effective unprivileged_bpf_disabled value (always 2 — the policy
/// is fixed on and locked; see the module privilege-model doc).
pub fn unprivileged_bpf_disabled() -> u32 {
    UNPRIVILEGED_BPF_DISABLED.load(Ordering::Relaxed)
}

// ==================== registry ====================
//
// Fixed-size slot tables (uapi::MAX_MAPS / MAX_PROGS). Entries live
// for the kernel lifetime in v1 — the fd close does not free (the
// tag-in-private-data fd carries no reference; see fd_file docs
// below).

struct MapCell {
    taken: bool,
    map: Option<Arc<BpfMap>>,
}

struct ProgCell {
    taken: bool,
    prog: Option<Arc<BpfProg>>,
}

struct Registry {
    maps: [MapCell; uapi::MAX_MAPS],
    progs: [ProgCell; uapi::MAX_PROGS],
}

impl Registry {
    const fn new() -> Self {
        Registry {
            maps: [const { MapCell { taken: false, map: None } }; uapi::MAX_MAPS],
            progs: [const { ProgCell { taken: false, prog: None } }; uapi::MAX_PROGS],
        }
    }
}

static REG: Spinlock<Registry> = Spinlock::new(Registry::new());

/// Reserve a map slot (id). ENOSPC when the table is full — the
/// reference answers ENOSPC/ENOMEM from its memlock accounting at the
/// same boundary; the port's table size is the account.
pub(super) fn registry_alloc_slot() -> Result<usize, i32> {
    let mut reg = REG.lock();
    for (i, cell) in reg.maps.iter_mut().enumerate() {
        if !cell.taken {
            cell.taken = true;
            return Ok(i);
        }
    }
    Err(-(errno::ENOSPC as i32))
}

pub(super) fn registry_free_slot(id: usize) {
    let mut reg = REG.lock();
    if let Some(cell) = reg.maps.get_mut(id) {
        cell.taken = false;
    }
}

fn registry_set_map(id: usize, m: Arc<BpfMap>) {
    let mut reg = REG.lock();
    if let Some(cell) = reg.maps.get_mut(id) {
        cell.map = Some(m);
    }
}

fn registry_set_prog(id: usize, p: Arc<BpfProg>) {
    let mut reg = REG.lock();
    if let Some(cell) = reg.progs.get_mut(id) {
        cell.taken = true;
        cell.prog = Some(p);
    }
}

pub(super) fn registry_alloc_prog_slot() -> Result<usize, i32> {
    let mut reg = REG.lock();
    for (i, cell) in reg.progs.iter_mut().enumerate() {
        if !cell.taken {
            return Ok(i);
        }
    }
    Err(-(errno::ENOSPC as i32))
}

fn map_from_slot(id: usize) -> Option<Arc<BpfMap>> {
    let reg = REG.lock();
    reg.maps.get(id).and_then(|c| c.map.clone())
}

fn prog_from_slot(id: usize) -> Option<Arc<BpfProg>> {
    let reg = REG.lock();
    reg.progs.get(id).and_then(|c| c.prog.clone())
}

// ==================== fd files ====================
//
// Map/prog fds are anon files (the reference's anon_inode
// bpf-map/bpf-prog files). The fd carries a compact tag in
// private_data — ((idx << 1) | kind) + 1, never null — and no
// operations beyond the ops identity itself: read/write answer the
// generic no-op errors, close reclaims nothing (v1 registry entries
// are permanent). This avoids per-fd Boxes entirely (the reference
// frees the object on last close; the v1 divergence is documented).

pub static BPF_MAP_OPS: FileOps = FileOps::builder().build();
pub static BPF_PROG_OPS: FileOps = FileOps::builder().build();

const TAG_MAP: usize = 0;
const TAG_PROG: usize = 1;

fn tag_encode(idx: usize, kind: usize) -> *mut u8 {
    (((idx << 1) | kind) + 1) as *mut u8
}

fn tag_decode(p: *mut u8) -> Option<(usize, usize)> {
    let v = p as usize;
    if v == 0 {
        return None;
    }
    let v = v - 1;
    Some((v >> 1, v & 1))
}

fn install_tag_fd(idx: usize, kind: usize, ops: &'static FileOps) -> Result<usize, i32> {
    let file = Arc::new(File::new(FileFlags::new(FileFlags::O_RDWR)));
    file.set_ops(ops);
    file.set_private_data(tag_encode(idx, kind));
    let fd = get_file_fd_install(Arc::clone(&file))
        .ok_or(-(errno::EMFILE as i32))?;
    Ok(fd)
}

/// fd → map (the syscall's fdget edge). EBADF on a dead fd, EINVAL on
/// an fd that is not a bpf map — the reference's exact contract.
fn map_from_fd(fd: u32) -> Result<Arc<BpfMap>, i32> {
    let file = get_file_fd(fd as usize).ok_or(-(errno::EBADF as i32))?;
    let ops = file.get_ops().ok_or(-(errno::EINVAL as i32))?;
    if !core::ptr::eq(ops, &BPF_MAP_OPS) {
        return Err(-(errno::EINVAL as i32));
    }
    let Some((idx, kind)) = file.private_data_ptr().and_then(tag_decode) else {
        return Err(-(errno::EINVAL as i32));
    };
    if kind != TAG_MAP {
        return Err(-(errno::EINVAL as i32));
    }
    map_from_slot(idx).ok_or(-(errno::EINVAL as i32))
}

/// Raw-map-lookup half used by the verifier during PROG_LOAD (resolving
/// LDDW pseudo-map-fd). None on any mismatch.
pub(super) fn map_from_fd_raw(fd: u32) -> Option<Arc<BpfMap>> {
    map_from_fd(fd).ok()
}

/// fd → prog (the perf SET_BPF edge).
pub fn prog_from_fd(fd: u32) -> Result<Arc<BpfProg>, i32> {
    let file = get_file_fd(fd as usize).ok_or(-(errno::EBADF as i32))?;
    let ops = file.get_ops().ok_or(-(errno::EINVAL as i32))?;
    if !core::ptr::eq(ops, &BPF_PROG_OPS) {
        return Err(-(errno::EINVAL as i32));
    }
    let Some((idx, kind)) = file.private_data_ptr().and_then(tag_decode) else {
        return Err(-(errno::EINVAL as i32));
    };
    if kind != TAG_PROG {
        return Err(-(errno::EINVAL as i32));
    }
    prog_from_slot(idx).ok_or(-(errno::EINVAL as i32))
}

// ==================== bpf(2) syscall ====================

/// sys_bpf(cmd, uattr, size) — the syscall surface. Reference dispatch:
/// unknown cmd → EINVAL; the attr is copied once into a staging buffer
/// and decoded by the uapi offset table.
pub fn sys_bpf(args: crate::syscall::SyscallArgs) -> i64 {
    // Feature gate: ENOSYS when built without eBPF (reference
    // CONFIG_BPF=n behavior — the syscall does not exist).
    if !crate::config::ENABLE_BPF {
        return -(errno::ENOSYS as i64);
    }
    let cmd = args[0] as u32;
    let uattr = args[1] as usize;
    let size = args[2] as usize;

    // Privilege gate: unprivileged_bpf_disabled=1 semantics.
    if !crate::security::capable(crate::security::CAP_BPF)
        && !crate::security::capable(crate::security::CAP_SYS_ADMIN)
    {
        return -(errno::EPERM as i64);
    }

    // Attr staging: the reference's bpf_check_uarg_tail_zero contract —
    // sizes above PAGE_SIZE are E2BIG up front; a size larger than the
    // known union must carry zero tail bytes; the staging buffer bounds
    // every later field read (EFAULT on the copy).
    if size > uapi::ATTR_MAX_SIZE {
        return -(errno::E2BIG as i64);
    }
    let mut attr = [0u8; uapi::ATTR_KNOWN_SIZE];
    if size > 0 {
        if uattr == 0 {
            return -(errno::EFAULT as i64);
        }
        let known = size.min(uapi::ATTR_KNOWN_SIZE);
        let copied = crate::arch::uaccess::copy_from_user(
            attr.as_mut_ptr(),
            uattr as *const u8,
            known,
        );
        if copied != 0 {
            return -(errno::EFAULT as i64);
        }
        if size > uapi::ATTR_KNOWN_SIZE {
            // Tail-zero check, page-wise like the reference.
            let mut off = uapi::ATTR_KNOWN_SIZE;
            let mut tail = [0u8; 64];
            while off < size {
                let n = (size - off).min(tail.len());
                let copied = crate::arch::uaccess::copy_from_user(
                    tail.as_mut_ptr(),
                    (uattr + off) as *const u8,
                    n,
                );
                if copied != 0 {
                    return -(errno::EFAULT as i64);
                }
                if tail[..n].iter().any(|&b| b != 0) {
                    return -(errno::E2BIG as i64);
                }
                off += n;
            }
        }
    }

    let r = match cmd {
        uapi::BPF_MAP_CREATE => map_create(&attr),
        uapi::BPF_MAP_LOOKUP_ELEM => map_lookup_elem(&attr),
        uapi::BPF_MAP_UPDATE_ELEM => map_update_elem(&attr),
        uapi::BPF_MAP_DELETE_ELEM => map_delete_elem(&attr),
        uapi::BPF_MAP_GET_NEXT_KEY => map_get_next_key(&attr),
        uapi::BPF_PROG_LOAD => prog_load(&attr),
        _ => -(errno::EINVAL as i64),
    };
    r
}

// ---- attr field decoders (bounds-checked slices of the staging
// buffer; the copy above zero-fills short sizes, so a short attr reads
// as zeros — the reference's behavior for trailing fields). ----

fn attr_u32(attr: &[u8], off: usize) -> u32 {
    let mut b = [0u8; 4];
    for (i, slot) in b.iter_mut().enumerate() {
        *slot = attr.get(off + i).copied().unwrap_or(0);
    }
    u32::from_le_bytes(b)
}

fn attr_u64(attr: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    for (i, slot) in b.iter_mut().enumerate() {
        *slot = attr.get(off + i).copied().unwrap_or(0);
    }
    u64::from_le_bytes(b)
}

fn attr_name(attr: &[u8], off: usize) -> [u8; uapi::OBJ_NAME_LEN] {
    let mut b = [0u8; uapi::OBJ_NAME_LEN];
    for (i, slot) in b.iter_mut().enumerate() {
        *slot = attr.get(off + i).copied().unwrap_or(0);
    }
    b
}

fn user_copy_in(len: usize, src: u64) -> Result<Vec<u8>, i32> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if src == 0 {
        return Err(-(errno::EFAULT as i32));
    }
    let mut buf = vec![0u8; len];
    let copied = crate::arch::uaccess::copy_from_user(
        buf.as_mut_ptr(),
        src as *const u8,
        len,
    );
    if copied != 0 {
        return Err(-(errno::EFAULT as i32));
    }
    Ok(buf)
}

fn user_copy_out(dst: u64, src: &[u8]) -> Result<(), i32> {
    if dst == 0 {
        return Err(-(errno::EFAULT as i32));
    }
    let copied =
        crate::arch::uaccess::copy_to_user(dst as *mut u8, src.as_ptr(), src.len());
    if copied != 0 {
        return Err(-(errno::EFAULT as i32));
    }
    Ok(())
}

/// BPF_MAP_CREATE. Name field optional (zeros when absent).
fn map_create(attr: &[u8]) -> i64 {
    let map_type = attr_u32(attr, uapi::OFF_MAP_TYPE);
    let key_size = attr_u32(attr, uapi::OFF_KEY_SIZE);
    let value_size = attr_u32(attr, uapi::OFF_VALUE_SIZE);
    let max_entries = attr_u32(attr, uapi::OFF_MAX_ENTRIES);
    let name = attr_name(attr, uapi::OFF_MAP_NAME);
    let name: &[u8] = {
        let end = name.iter().position(|&b| b == 0).unwrap_or(name.len());
        &name[..end]
    };
    match BpfMap::create(map_type, key_size, value_size, max_entries, name) {
        Ok(m) => {
            let id = m.id;
            registry_set_map(id, m);
            match install_tag_fd(id, TAG_MAP, &BPF_MAP_OPS) {
                Ok(fd) => fd as i64,
                Err(e) => {
                    registry_free_slot(id);
                    e as i64
                }
            }
        }
        Err(e) => e as i64,
    }
}

/// Shared elem-op shape: map fd + key pointer (+ value/next pointer).
struct ElemAttr {
    map: Arc<BpfMap>,
    key_ptr: u64,
    val_ptr: u64,
    flags: u64,
}

fn elem_attr(attr: &[u8]) -> Result<ElemAttr, i32> {
    let fd = attr_u32(attr, uapi::OFF_MAP_FD);
    let map = map_from_fd(fd)?;
    Ok(ElemAttr {
        map,
        key_ptr: attr_u64(attr, uapi::OFF_KEY_PTR),
        val_ptr: attr_u64(attr, uapi::OFF_VALUE_PTR),
        flags: attr_u64(attr, uapi::OFF_FLAGS),
    })
}

/// BPF_MAP_LOOKUP_ELEM — value copied out on hit, ENOENT on miss.
fn map_lookup_elem(attr: &[u8]) -> i64 {
    let el = match elem_attr(attr) {
        Ok(el) => el,
        Err(e) => return e as i64,
    };
    let vs = el.map.value_size as usize;
    let mut value = vec![0u8; vs];
    let key = match user_copy_in(el.map.key_size as usize, el.key_ptr) {
        Ok(k) => k,
        Err(e) => return e as i64,
    };
    let r = el.map.lookup(&key, &mut value);
    if r != 0 {
        return r as i64;
    }
    match user_copy_out(el.val_ptr, &value) {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// BPF_MAP_UPDATE_ELEM.
fn map_update_elem(attr: &[u8]) -> i64 {
    let el = match elem_attr(attr) {
        Ok(el) => el,
        Err(e) => return e as i64,
    };
    let key = match user_copy_in(el.map.key_size as usize, el.key_ptr) {
        Ok(k) => k,
        Err(e) => return e as i64,
    };
    let value = match user_copy_in(el.map.value_size as usize, el.val_ptr) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };
    el.map.update(&key, &value, el.flags) as i64
}

/// BPF_MAP_DELETE_ELEM.
fn map_delete_elem(attr: &[u8]) -> i64 {
    let el = match elem_attr(attr) {
        Ok(el) => el,
        Err(e) => return e as i64,
    };
    let key = match user_copy_in(el.map.key_size as usize, el.key_ptr) {
        Ok(k) => k,
        Err(e) => return e as i64,
    };
    el.map.delete(&key) as i64
}

/// BPF_MAP_GET_NEXT_KEY — NULL key → first key; end → ENOENT (the
/// reference also zeroes next_key on the no-more case? No: it leaves
/// it untouched and returns -ENOENT — callers detect the end by
/// errno).
fn map_get_next_key(attr: &[u8]) -> i64 {
    let el = match elem_attr(attr) {
        Ok(el) => el,
        Err(e) => return e as i64,
    };
    let ks = el.map.key_size as usize;
    let key = if el.key_ptr == 0 {
        None
    } else {
        match user_copy_in(ks, el.key_ptr) {
            Ok(k) => Some(k),
            Err(e) => return e as i64,
        }
    };
    let mut next = vec![0u8; ks];
    let r = el.map.get_next_key(key.as_deref(), &mut next);
    if r != 0 {
        return r as i64;
    }
    match user_copy_out(el.val_ptr, &next) {
        Ok(()) => 0,
        Err(e) => e as i64,
    }
}

/// BPF_PROG_LOAD — decode, resolve LDDW map fds, VERIFY, install.
/// Verifier rejections carry their reference errno (EACCES for
/// semantic violations, EINVAL for shape errors, E2BIG for size
/// limits); log_level>0 copies the verifier message into log_buf.
fn prog_load(attr: &[u8]) -> i64 {
    let prog_type = attr_u32(attr, uapi::OFF_PROG_TYPE);
    let insn_cnt = attr_u32(attr, uapi::OFF_INSN_CNT);
    let insns_ptr = attr_u64(attr, uapi::OFF_INSNS_PTR);
    let license_ptr = attr_u64(attr, uapi::OFF_LICENSE_PTR);
    let log_level = attr_u32(attr, uapi::OFF_LOG_LEVEL);
    let log_size = attr_u32(attr, uapi::OFF_LOG_SIZE);
    let log_buf = attr_u64(attr, uapi::OFF_LOG_BUF);
    let name = attr_name(attr, uapi::OFF_PROG_NAME);

    // Reference shape checks (bpf_prog_load).
    if prog_type == uapi::BPF_PROG_TYPE_UNSPEC
        || prog_type >= uapi::BPF_PROG_TYPE_FIRST_UNSUPPORTED
    {
        return -(errno::EINVAL as i64);
    }
    if insn_cnt == 0 || insn_cnt > uapi::BPF_MAXINSNS {
        return -(errno::EINVAL as i64);
    }
    if insns_ptr == 0 || license_ptr == 0 {
        return -(errno::EINVAL as i64);
    }
    // License must be a readable string; the reference caps it at 128
    // bytes. GPL-gating of gpl_only helpers is moot: every helper this
    // port registers is GPL-compatible.
    let lic = match user_copy_in(128, license_ptr) {
        Ok(l) => l,
        Err(e) => return e as i64,
    };
    let lic_end = lic.iter().position(|&b| b == 0).unwrap_or(lic.len());
    if lic_end == 0 {
        return -(errno::EINVAL as i64);
    }

    // Instructions: bounded copy (the 8-byte records), then decode.
    let raw_len = insn_cnt as usize * 8;
    let raw = match user_copy_in(raw_len, insns_ptr) {
        Ok(r) => r,
        Err(e) => return e as i64,
    };
    let insns = match prog::decode_insns(&raw, insn_cnt as usize) {
        Ok(v) => v,
        Err(e) => return e as i64,
    };

    let id = match registry_alloc_prog_slot() {
        Ok(i) => i,
        Err(e) => return e as i64,
    };
    let mut p = BpfProg {
        id,
        prog_type,
        name,
        aux: alloc::vec![prog::InsnAux::default(); insns.len()],
        insns,
        maps: Vec::new(),
        verified: false,
        stats: prog::BpfProgStats::new(),
    };

    // ctx extent per program type (the reference's per-type ctx-size
    // table): tracepoint = the event-layout max; kprobe = the arch's
    // struct pt_regs blob (bpf/kprobe.rs layout table).
    let ctx_size = match prog_type {
        uapi::BPF_PROG_TYPE_TRACEPOINT => 8 + 8 * crate::trace::TRACE_ARGS,
        uapi::BPF_PROG_TYPE_KPROBE => kprobe::layout::CTX_SIZE,
        _ => 0,
    };

    match verify::verify(&mut p, ctx_size) {
        Ok(()) => {}
        Err(e) => {
            registry_free_prog_slot(id);
            if log_level > 0 && log_buf != 0 && log_size > 0 {
                let msg = e.msg.as_bytes();
                let n = msg.len().min(log_size as usize);
                let _ = crate::arch::uaccess::copy_to_user(
                    log_buf as *mut u8,
                    msg.as_ptr(),
                    n,
                );
            }
            crate::pr_debug!("bpf: prog rejected: {}", e.msg);
            return e.errno as i64;
        }
    }

    registry_set_prog(id, alloc::sync::Arc::new(p));
    match install_tag_fd(id, TAG_PROG, &BPF_PROG_OPS) {
        Ok(fd) => fd as i64,
        Err(e) => e as i64,
    }
}

/// Unit-test bridge: install a registry map + its tag fd without the
/// syscall layer (the in-kernel suite drives verify/interp at API
/// level but still exercises the real LDDW fd-resolution edge).
#[cfg(feature = "unit-test")]
pub(crate) fn test_install_map_fd(m: Arc<BpfMap>) -> Result<usize, i32> {
    let id = m.id;
    registry_set_map(id, m);
    install_tag_fd(id, TAG_MAP, &BPF_MAP_OPS)
}

/// Unit-test bridge: build a program object the way PROG_LOAD does
/// (decode + registry slot), so tests can run verify on it.
#[cfg(feature = "unit-test")]
pub(crate) fn test_make_prog(insns: Vec<prog::Insn>) -> Result<BpfProg, i32> {
    test_make_prog_typed(insns, uapi::BPF_PROG_TYPE_TRACEPOINT)
}

/// Typed variant (Phase 2: the kprobe suite builds BPF_PROG_TYPE_KPROBE
/// programs).
#[cfg(feature = "unit-test")]
pub(crate) fn test_make_prog_typed(
    insns: Vec<prog::Insn>,
    prog_type: u32,
) -> Result<BpfProg, i32> {
    let id = registry_alloc_prog_slot()?;
    Ok(BpfProg {
        id,
        prog_type,
        name: [0u8; uapi::OBJ_NAME_LEN],
        aux: alloc::vec![prog::InsnAux::default(); insns.len()],
        insns,
        maps: Vec::new(),
        verified: false,
        stats: prog::BpfProgStats::new(),
    })
}

/// Unit-test bridge: free a program slot a failed verify left taken.
#[cfg(feature = "unit-test")]
pub(crate) fn test_free_prog_slot(id: usize) {
    registry_free_prog_slot(id);
}

fn registry_free_prog_slot(id: usize) {
    let mut reg = REG.lock();
    if let Some(cell) = reg.progs.get_mut(id) {
        cell.taken = false;
        cell.prog = None;
    }
}
