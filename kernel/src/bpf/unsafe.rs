//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! The bpf subsystem's ONE audited unsafe file (mainline minimal-first
//! consolidation): every raw-memory edge the interpreter takes lives
//! here. mod.rs / map.rs / prog.rs / verify.rs / interp.rs / tp.rs are
//! `#![forbid(unsafe_code)]` safe code over these edges.
//!
//! INV-BPF-MEMACCESS-1: every address handed to [`mem_read`] /
//! [`mem_write`] was bounds-checked TWICE — statically by the verifier
//! (V2: pointer-kind + constant-offset + window inside region) and
//! dynamically by the interpreter's per-access window check against
//! the shadow pointer (base, size) carried in the register. The
//! underlying regions live for the whole run: the ctx blob and stack
//! frame are run-local, and map-value storage is pinned by the fire
//! path holding the map's spinlock for the whole program run
//! (INV-BPF-MAPLOCK-1). A failed precondition here is a verifier bug,
//! not a user-controllable path: programs only reach the interpreter
//! through PROG_LOAD + verify (INV-BPF-VERIFIED-1).

/// Little-endian read of 1/2/4/8 bytes at `ptr`. Safe wrapper — the
/// raw edge lives here, not in the forbid(unsafe) callers.
///
/// INV-BPF-MEMACCESS-1: the CALLER (interp.rs) runs the runtime window
/// check against the register's shadow pointer immediately before this
/// call; sizes come only from the instruction's access-size class (V5).
pub(crate) fn mem_read(ptr: *const u8, size: usize) -> u64 {
    // SAFETY: INV-BPF-MEMACCESS-1 above.
    let mut v: u64 = 0;
    unsafe {
        core::ptr::copy_nonoverlapping(ptr, (&mut v as *mut u64) as *mut u8, size);
    }
    v
}

/// Little-endian write of 1/2/4/8 bytes at `ptr`. Safe wrapper with
/// the same INV-BPF-MEMACCESS-1 caller contract as [`mem_read`].
pub(crate) fn mem_write(ptr: *mut u8, size: usize, val: u64) {
    // SAFETY: INV-BPF-MEMACCESS-1 above.
    unsafe {
        core::ptr::copy_nonoverlapping((&val as *const u64) as *const u8, ptr, size);
    }
}

/// Copy `n` bytes from `src` into `dst` (helper key/value staging and
/// the map-update chunk reader). Safe wrapper,
/// INV-BPF-MEMACCESS-1 caller contract.
pub(crate) fn mem_copy(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: INV-BPF-MEMACCESS-1 above.
    unsafe {
        core::ptr::copy_nonoverlapping(src, dst, n);
    }
}

/// The interpreter's bpf_map_update_elem edge: stream the value bytes
/// straight out of the program's window into the map slot (bounded
/// chunks under the map lock; no value-sized staging buffer —
/// INV-BPF-NOALLOC-1). Returns 0 or the negative errno
/// (BpfMap::update contract).
///
/// Safe wrapper — the raw edge lives here, not in the forbid(unsafe)
/// callers. INV-BPF-MEMACCESS-1: `value_addr..+value_len` was
/// window-checked against the program's shadow pointer by the caller
/// (interp::call_helper) before this call.
pub(crate) fn map_update_from(
    map: &crate::bpf::map::BpfMap,
    key: &[u8],
    value_addr: usize,
    value_len: usize,
    flags: u64,
) -> i32 {
    map.update_from(key, value_len, flags, |off, out| {
        // SAFETY: INV-BPF-MEMACCESS-1 (see fn doc).
        unsafe { mem_copy(out.as_mut_ptr(), (value_addr + off) as *const u8, out.len()) }
    })
}

// ------------------------------------------------------------------
// Tracepoint-slot Arc edges (INV-BPF-SLOTARC-1)
// ------------------------------------------------------------------
//
// TP_SLOTS (bpf/tp.rs) stores Arc::into_raw pointers. The slot owns
// its Arc for the whole kernel lifetime in v1 (the registry never
// frees; tp_detach's drop is the only from_raw and it clears the slot
// first, so a concurrent fire can never hold a stale pointer past the
// drop — the swap-before-drop in tp_detach + the Acquire load in
// tp_fire are the pairing).

/// Shared view of the slot's program (the slot's Arc keeps the
/// pointee alive; the registry never drops it in v1). Safe wrapper —
/// the raw edge lives here, not in the forbid(unsafe) callers.
///
/// INV-BPF-SLOTARC-1: `ptr` is an Arc::into_raw pointer currently
/// stored in a TP_SLOTS slot (tp_attach), not yet taken by tp_detach.
pub(crate) fn slot_prog_ref(ptr: usize) -> &'static crate::bpf::prog::BpfProg {
    // SAFETY: INV-BPF-SLOTARC-1 above.
    unsafe { &*(ptr as *const crate::bpf::prog::BpfProg) }
}

/// Take ownership of the slot's Arc (detach path; the caller swapped
/// the slot word out first, so no new reader can reach this pointer).
/// Safe wrapper for the same INV-BPF-SLOTARC-1 edge.
pub(crate) fn slot_prog_take(ptr: usize) -> alloc::sync::Arc<crate::bpf::prog::BpfProg> {
    // SAFETY: INV-BPF-SLOTARC-1 above (single-owner take).
    unsafe { alloc::sync::Arc::from_raw(ptr as *const crate::bpf::prog::BpfProg) }
}

// ------------------------------------------------------------------
// bpf_perf_event_output edges
// ------------------------------------------------------------------
//
// The perf-array map stores PINNED perf event pointers
// (INV-PERF-EVENTREF-2). The interpreter calls this edge under the
// OWNING MAP's lock (bpf::map::BpfMap::with_perf_event) — the lock is
// the grace period against a concurrent update's unpin, so the event
// pointer is live for the whole call.

/// Write one raw sample (`data`) into the pinned event's ring. The
/// event deref edge lives on the perf side
/// (perf::bpf_emit_raw → perf/unsafe.rs pinned_event_ref); this
/// wrapper exists so every raw-edge CALL the interpreter makes stays
/// in this one audited file (INV-BPF-MEMACCESS-1's file discipline).
pub(crate) fn perf_array_output(map: &crate::bpf::map::BpfMap, idx: u64, data: &[u8]) -> i32 {
    map.with_perf_event(idx, |ptr| crate::perf::bpf_emit_raw(ptr, data))
}
