//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF maps — BPF_MAP_TYPE_HASH and BPF_MAP_TYPE_ARRAY, the Phase-1
//! reference subset (kernel/bpf/hashtab.c + kernel/bpf/arraymap.c
//! shapes).
//!
//! Locking model (INV-BPF-MAPLOCK-1): ONE Spinlock per map guards the
//! map op metadata (probe states, used count, key/value bytes). Every
//! public op takes the lock for its duration; the interpreter's
//! helpers call these public ops (lock per helper call).
//!
//! Storage stability (INV-BPF-STORAGE-1): all key/value bytes are
//! allocated ONCE at CREATE time and never move or get freed — the v1
//! registry keeps maps for the kernel's lifetime (uapi::MAX_MAPS caps
//! the total). Consequently a bpf_map_lookup_elem pointer stays valid
//! for the whole program run without holding the lock: concurrent
//! updates overwrite bytes IN PLACE (a racing read may tear across
//! value_size — exactly the reference's RCU-lookup behavior for
//! non-atomic reads), deletes only tombstone the slot state, and
//! nothing is ever reallocated. This is also what makes the fire path
//! allocation-free (INV-BPF-NOALLOC-1): no map op ever allocates, so
//! attaching to allocator-internal tracepoints (kmem:kmalloc) cannot
//! re-enter the allocator through a bpf program.
//!
//! Hash shape: open addressing with linear probing + tombstones (the
//! classic single-table shape; the reference's per-bucket locks + RCU
//! are a concurrency refinement this port does not need at its
//! registry caps — documented divergence, docs/architecture/bpf.md).

#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use crate::errno::constants as errno;
use crate::sync::spinlock::Spinlock;

use super::uapi;

/// Open-addressing slot states.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Empty,
    Used,
    Tomb,
}

/// One eBPF map. `id` is the registry index (stable, creation-ordered).
pub struct BpfMap {
    pub id: usize,
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub name: [u8; uapi::OBJ_NAME_LEN],
    inner: Spinlock<MapInner>,
}

enum MapInner {
    /// Flat slot table: states + keys + values, all fixed-size.
    Hash {
        states: Vec<SlotState>,
        keys: Vec<u8>,
        values: Vec<u8>,
        used: u32,
    },
    /// Contiguous value blob, key = u32 index.
    Array { values: Vec<u8> },
    /// BPF_MAP_TYPE_PERF_EVENT_ARRAY: per-CPU slots of PINNED perf
    /// event pointers (usize = 0 when empty; see BpfMap::create and
    /// perf::pin_event_from_fd — the pin keeps the event alive after
    /// its fd closes, the port's stand-in for the reference's
    /// bpf_event_entry refcount).
    PerfArray { ptrs: Vec<usize> },
}

// Port resource limits (the reference bounds these through
// RLIMIT_MEMLOCK + per-map-type checks; this port fixes its own caps —
// documented divergence, docs/architecture/bpf.md).
pub(super) const MAX_KEY_SIZE: usize = 512; // BPF_MAX_STACK-sized keys
const MAX_VALUE_SIZE: u32 = 64 * 1024;
const MAX_ENTRIES: u32 = 1 << 20;
/// Per-map total storage cap.
const MAX_MAP_BYTES: usize = 16 * 1024 * 1024;

/// FNV-1a over the key bytes (deterministic, allocation-free; the
/// reference uses jhash — hash quality only affects probe lengths).
fn key_hash(key: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in key {
        h ^= b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

impl BpfMap {
    /// BPF_MAP_CREATE's alloc half (the syscall layer has validated
    /// the attr shape; this checks the type-specific contracts and
    /// builds the storage). Reference errno contracts:
    /// - unknown/unsupported type → EINVAL
    /// - zero sizes / zero entries → EINVAL
    /// - array with key_size != 4 → EINVAL (array_map_alloc_check)
    /// - storage over the port cap → ENOMEM
    pub fn create(
        map_type: u32,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        name: &[u8],
    ) -> Result<Arc<Self>, i32> {
        if map_type == uapi::BPF_MAP_TYPE_UNSPEC
            || map_type >= uapi::BPF_MAP_TYPE_FIRST_UNSUPPORTED
        {
            return Err(-(errno::EINVAL as i32));
        }
        if key_size == 0 || value_size == 0 || max_entries == 0 {
            return Err(-(errno::EINVAL as i32));
        }
        if key_size as usize > MAX_KEY_SIZE
            || value_size > MAX_VALUE_SIZE
            || max_entries > MAX_ENTRIES
        {
            return Err(-(errno::EINVAL as i32));
        }
        let id = match super::registry_alloc_slot() {
            Ok(id) => id,
            Err(e) => return Err(e),
        };
        let mut name_buf = [0u8; uapi::OBJ_NAME_LEN];
        let n = name.len().min(uapi::OBJ_NAME_LEN);
        name_buf[..n].copy_from_slice(&name[..n]);

        let inner = match map_type {
            uapi::BPF_MAP_TYPE_ARRAY => {
                // Reference array_map_alloc_check: key_size MUST be 4
                // (the key is the index).
                if key_size != 4 {
                    super::registry_free_slot(id);
                    return Err(-(errno::EINVAL as i32));
                }
                let total = max_entries as usize * value_size as usize;
                if total > MAX_MAP_BYTES {
                    super::registry_free_slot(id);
                    return Err(-(errno::ENOMEM as i32));
                }
                MapInner::Array {
                    values: vec![0u8; total],
                }
            }
            uapi::BPF_MAP_TYPE_PERF_EVENT_ARRAY => {
                // Reference perf_event_array_map_alloc_check shape:
                // key AND value are both exactly 4 bytes (cpu index /
                // perf fd), and the table is per-CPU only —
                // max_entries > possible cpus is E2BIG there.
                if key_size != 4 || value_size != 4 {
                    super::registry_free_slot(id);
                    return Err(-(errno::EINVAL as i32));
                }
                if max_entries as usize > crate::config::MAX_CPUS {
                    super::registry_free_slot(id);
                    return Err(-(errno::E2BIG as i32));
                }
                MapInner::PerfArray {
                    ptrs: vec![0usize; max_entries as usize],
                }
            }
            _ => {
                // HASH: preallocate every slot's key+value bytes
                // (INV-BPF-STORAGE-1 / INV-BPF-NOALLOC-1).
                let total_k = max_entries as usize * key_size as usize;
                let total_v = max_entries as usize * value_size as usize;
                if total_k.saturating_add(total_v) > MAX_MAP_BYTES {
                    super::registry_free_slot(id);
                    return Err(-(errno::ENOMEM as i32));
                }
                MapInner::Hash {
                    states: vec![SlotState::Empty; max_entries as usize],
                    keys: vec![0u8; total_k],
                    values: vec![0u8; total_v],
                    used: 0,
                }
            }
        };

        Ok(Arc::new(BpfMap {
            id,
            map_type,
            key_size,
            value_size,
            max_entries,
            name: name_buf,
            inner: Spinlock::new(inner),
        }))
    }

    // ==================== hash cores (lock held) ====================

    fn hash_find_slot(&self, states: &[SlotState], keys: &[u8], key: &[u8]) -> Option<usize> {
        let n = self.max_entries as usize;
        let mut probe = (key_hash(key) as usize) % n;
        for _ in 0..n {
            match states[probe] {
                SlotState::Empty => return None,
                SlotState::Used => {
                    if self.kslice(keys, probe) == key {
                        return Some(probe);
                    }
                }
                SlotState::Tomb => {}
            }
            probe = (probe + 1) % n;
        }
        None
    }

    /// First free (Empty or Tomb) slot along the probe chain; None
    /// when the table is full (caller answers E2BIG like the
    /// reference's htab_map_update_elem on a full table).
    fn hash_free_slot(&self, states: &[SlotState], key: &[u8]) -> Option<usize> {
        let n = self.max_entries as usize;
        let mut probe = (key_hash(key) as usize) % n;
        for _ in 0..n {
            if states[probe] != SlotState::Used {
                return Some(probe);
            }
            probe = (probe + 1) % n;
        }
        None
    }

    fn kslice<'a>(&self, keys: &'a [u8], slot: usize) -> &'a [u8] {
        let a = slot * self.key_size as usize;
        &keys[a..a + self.key_size as usize]
    }

    fn array_idx(&self, key: &[u8]) -> usize {
        u32::from_le_bytes([
            key[0],
            key.get(1).copied().unwrap_or(0),
            key.get(2).copied().unwrap_or(0),
            key.get(3).copied().unwrap_or(0),
        ]) as usize
    }

    // ==================== public ops (lock per op) ====================

    /// Lookup: fills `out` (value_size bytes) on hit. 0 on hit,
    /// -ENOENT on miss (reference htab/array_map_lookup_elem).
    pub fn lookup(&self, key: &[u8], out: &mut [u8]) -> i32 {
        match &mut *self.inner.lock() {
            MapInner::Hash { states, keys, values, .. } => {
                match self.hash_find_slot(states, keys, key) {
                    Some(slot) => {
                        let a = slot * self.value_size as usize;
                        out[..self.value_size as usize]
                            .copy_from_slice(&values[a..a + self.value_size as usize]);
                        0
                    }
                    None => -(errno::ENOENT as i32),
                }
            }
            MapInner::Array { values } => {
                let idx = self.array_idx(key);
                if idx >= self.max_entries as usize {
                    return -(errno::ENOENT as i32);
                }
                let vs = self.value_size as usize;
                out[..vs].copy_from_slice(&values[idx * vs..idx * vs + vs]);
                0
            }
            // Reference perf_event_array_map_lookup_elem returns NULL
            // (pointer-array: the value is a kernel-internal event
            // pointer, not user-visible bytes) — the syscall surfaces
            // that as ENOENT.
            MapInner::PerfArray { .. } => -(errno::ENOENT as i32),
        }
    }

    /// Pointer to the value slot on hit (the interpreter's
    /// bpf_map_lookup_elem half). INV-BPF-STORAGE-1 keeps the pointee
    /// valid for the program run without the lock.
    pub fn value_ptr(&self, key: &[u8]) -> Option<*mut u8> {
        match &mut *self.inner.lock() {
            MapInner::Hash { states, keys, values, .. } => {
                match self.hash_find_slot(states, keys, key) {
                    Some(slot) => {
                        let a = slot * self.value_size as usize;
                        Some(values[a..].as_mut_ptr())
                    }
                    None => None,
                }
            }
            MapInner::Array { values } => {
                let idx = self.array_idx(key);
                if idx >= self.max_entries as usize {
                    return None;
                }
                let vs = self.value_size as usize;
                Some(values[idx * vs..idx * vs + vs].as_mut_ptr())
            }
            // Pointer-array: no dereferenceable value slot (the
            // verifier rejects elem ops on this map type; unreachable
            // at runtime).
            MapInner::PerfArray { .. } => None,
        }
    }

    /// Update. Reference contracts: BPF_NOEXIST on existing key →
    /// EEXIST; BPF_EXIST on missing key → ENOENT; hash full → E2BIG;
    /// array index >= max_entries → E2BIG; BPF_NOEXIST on array →
    /// EINVAL (array_map_update_elem).
    pub fn update(&self, key: &[u8], value: &[u8], flags: u64) -> i32 {
        self.update_impl(key, flags, |off, out| {
            out.copy_from_slice(&value[off..off + out.len()]);
        })
    }

    /// Update whose value bytes are read in bounded chunks by `read`
    /// (the interpreter's helper path: the value lives in the running
    /// program's window; chunking keeps the whole path allocation-free
    /// — INV-BPF-NOALLOC-1). `len` must equal value_size.
    pub fn update_from(&self, key: &[u8], len: usize, flags: u64, read: impl Fn(usize, &mut [u8])) -> i32 {
        self.update_impl(key, flags, read)
    }

    fn update_impl(
        &self,
        key: &[u8],
        flags: u64,
        read: impl Fn(usize, &mut [u8]),
    ) -> i32 {
        match &mut *self.inner.lock() {
            MapInner::Hash { states, keys, values, used } => {
                if flags > uapi::BPF_EXIST {
                    return -(errno::EINVAL as i32);
                }
                let existing = self.hash_find_slot(states, keys, key);
                match (flags, existing) {
                    (f, _) if f == uapi::BPF_NOEXIST && existing.is_some() => {
                        return -(errno::EEXIST as i32)
                    }
                    (f, None) if f == uapi::BPF_EXIST => return -(errno::ENOENT as i32),
                    _ => {}
                }
                let slot = match existing {
                    Some(s) => s,
                    None => match self.hash_free_slot(states, key) {
                        Some(s) => s,
                        None => return -(errno::E2BIG as i32),
                    },
                };
                let fresh = states[slot] != SlotState::Used;
                if fresh {
                    let ka = slot * self.key_size as usize;
                    keys[ka..ka + self.key_size as usize]
                        .copy_from_slice(&key[..self.key_size as usize]);
                    states[slot] = SlotState::Used;
                    *used += 1;
                }
                let va = slot * self.value_size as usize;
                let vs = self.value_size as usize;
                copy_in_chunks(&mut values[va..va + vs], read);
                0
            }
            MapInner::Array { values } => {
                if flags > uapi::BPF_EXIST {
                    return -(errno::EINVAL as i32);
                }
                if flags == uapi::BPF_NOEXIST {
                    return -(errno::EINVAL as i32);
                }
                let idx = self.array_idx(key);
                if idx >= self.max_entries as usize {
                    return -(errno::E2BIG as i32);
                }
                let vs = self.value_size as usize;
                copy_in_chunks(&mut values[idx * vs..idx * vs + vs], read);
                0
            }
            MapInner::PerfArray { ptrs } => {
                if flags > uapi::BPF_EXIST {
                    return -(errno::EINVAL as i32);
                }
                if flags == uapi::BPF_NOEXIST {
                    return -(errno::EINVAL as i32);
                }
                let idx = self.array_idx(key);
                if idx >= ptrs.len() {
                    return -(errno::E2BIG as i32);
                }
                // The stored "value" is a perf fd: resolve + pin it
                // (the reference's perf_event_array_map_update_elem
                // fdget + bpf_event_entry; a non-perf fd is EINVAL).
                let mut fdb = [0u8; 4];
                read(0, &mut fdb);
                let fd = u32::from_le_bytes(fdb);
                let ptr = match crate::perf::pin_event_from_fd(fd) {
                    Some(p) => p,
                    None => return -(errno::EINVAL as i32),
                };
                let old = ptrs[idx];
                ptrs[idx] = ptr;
                if old != 0 {
                    // Overwrite: release the replaced event's pin
                    // (the reference frees the old bpf_event_entry
                    // here; ours drops the pin, freeing the event if
                    // its fd is already closed).
                    crate::perf::unpin_event(old);
                }
                0
            }
        }
    }

    /// Delete. Reference contracts: hash miss → ENOENT; array delete
    /// → EINVAL (array has no delete: array_map_delete_elem).
    pub fn delete(&self, key: &[u8]) -> i32 {
        match &mut *self.inner.lock() {
            MapInner::Hash { states, keys, used, .. } => {
                match self.hash_find_slot(states, keys, key) {
                    Some(slot) => {
                        states[slot] = SlotState::Tomb;
                        *used -= 1;
                        0
                    }
                    None => -(errno::ENOENT as i32),
                }
            }
            MapInner::Array { .. } => -(errno::EINVAL as i32),
            // Reference perf_event_array_map_delete_elem: no delete
            // (array semantics — the entry is replaced by update).
            MapInner::PerfArray { .. } => -(errno::EINVAL as i32),
        }
    }

    /// get_next_key: `key` None → first key; else the key after
    /// `key`. Reference contracts: key not present → ENOENT; no
    /// further key → ENOENT; array wraps from the last index to 0.
    pub fn get_next_key(&self, key: Option<&[u8]>, out: &mut [u8]) -> i32 {
        match &*self.inner.lock() {
            MapInner::Hash { states, keys, .. } => {
                let next = match key {
                    None => states.iter().position(|&s| s == SlotState::Used),
                    Some(k) => match self.hash_find_slot(states, keys, k) {
                        Some(slot) => states[slot + 1..]
                            .iter()
                            .position(|&s| s == SlotState::Used)
                            .map(|p| p + slot + 1),
                        None => return -(errno::ENOENT as i32),
                    },
                };
                match next {
                    Some(slot) => {
                        out[..self.key_size as usize]
                            .copy_from_slice(self.kslice(keys, slot));
                        0
                    }
                    None => -(errno::ENOENT as i32),
                }
            }
            MapInner::Array { .. } => {
                let ks = self.key_size as usize;
                let cur = key.map(|k| self.array_idx(k));
                let next = match cur {
                    None => 0usize,
                    Some(c) => {
                        if c >= self.max_entries as usize {
                            return -(errno::ENOENT as i32);
                        }
                        // Wrap: last entry → 0 (reference
                        // array_map_get_next_key).
                        (c + 1) % self.max_entries as usize
                    }
                };
                let b = (next as u32).to_le_bytes();
                out[0] = b[0];
                if ks > 1 {
                    out[1] = b[1];
                }
                if ks > 2 {
                    out[2] = b[2];
                }
                if ks > 3 {
                    out[3] = b[3];
                }
                0
            }
            // Perf array next-key walks ALL indices (empty slots
            // included) exactly like the reference's array walker.
            MapInner::PerfArray { ptrs } => {
                let cur = key.map(|k| self.array_idx(k));
                let next = match cur {
                    None => 0usize,
                    Some(c) => {
                        if c >= ptrs.len() {
                            return -(errno::ENOENT as i32);
                        }
                        (c + 1) % ptrs.len()
                    }
                };
                let b = (next as u32).to_le_bytes();
                out[0] = b[0];
                out[1] = b[1];
                out[2] = b[2];
                out[3] = b[3];
                0
            }
        }
    }
}

/// Copy `dst.len()` bytes into dst via `read` in bounded chunks (the
/// chunk buffer keeps no allocation and bounds the closure's window).
fn copy_in_chunks(dst: &mut [u8], read: impl Fn(usize, &mut [u8])) {
    let mut chunk = [0u8; 256];
    let mut off = 0usize;
    while off < dst.len() {
        let n = (dst.len() - off).min(chunk.len());
        read(off, &mut chunk[..n]);
        dst[off..off + n].copy_from_slice(&chunk[..n]);
        off += n;
    }
}

impl BpfMap {
    /// Fire-path access to a pinned perf event slot (the interpreter's
    /// bpf_perf_event_output edge). Runs `f` with the raw pinned-event
    /// pointer under the map lock — the lock pins the slot against a
    /// concurrent update's unpin (no RCU in this port: the lock is the
    /// grace period, INV-BPF-MAPLOCK-1). `f` returns the helper's
    /// errno contract value (0 or negative errno). `idx` >= max
    /// entries → E2BIG, empty slot → ENOENT (reference
    /// bpf_perf_event_output on an unpopulated cpu).
    pub fn with_perf_event(
        &self,
        idx: u64,
        f: impl FnOnce(usize) -> i32,
    ) -> i32 {
        let mut guard = self.inner.lock();
        let ptrs = match &mut *guard {
            MapInner::PerfArray { ptrs } => ptrs,
            _ => return -(errno::EINVAL as i32),
        };
        if idx as usize >= ptrs.len() {
            return -(errno::E2BIG as i32);
        }
        let p = ptrs[idx as usize];
        if p == 0 {
            return -(errno::ENOENT as i32);
        }
        f(p)
    }

    /// Test bridge: install a pinned event pointer directly (the unit
    /// suite builds events through perf's test bridge, which has no
    /// fd). Must be an event that stays alive for the kernel lifetime
    /// (the test registry discipline).
    #[cfg(feature = "unit-test")]
    pub fn test_set_perf_event(&self, idx: usize, ptr: usize) -> i32 {
        let mut guard = self.inner.lock();
        match &mut *guard {
            MapInner::PerfArray { ptrs } => {
                if idx >= ptrs.len() {
                    return -(errno::E2BIG as i32);
                }
                let old = ptrs[idx];
                ptrs[idx] = ptr;
                if old != 0 {
                    crate::perf::unpin_event(old);
                }
                0
            }
            _ => -(errno::EINVAL as i32),
        }
    }
}
