//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF programs — instruction representation and the loaded-program
//! object (the reference's bpf_prog / bpf_insn subset this port runs).

#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use super::map::BpfMap;
use super::uapi;

/// Per-program run statistics, accumulated while
/// `kernel.bpf_stats_enabled` is on — the reference's bpf_prog::stats
/// {run_time_ns, run_cnt} pair (its static-branch-gated enter/exit
/// accounting; Rux measures with two clock reads + two relaxed adds per
/// run, gated by one relaxed load of the knob at the interp entry).
pub struct BpfProgStats {
    /// How many times the program ran while stats were enabled.
    pub run_cnt: AtomicU64,
    /// Cumulative interpreter time across those runs, in ns.
    pub run_time_ns: AtomicU64,
}

impl BpfProgStats {
    pub const fn new() -> Self {
        Self {
            run_cnt: AtomicU64::new(0),
            run_time_ns: AtomicU64::new(0),
        }
    }

    /// Account one execution (called by interp::run only while stats
    /// are enabled — the knob is the gate, the reference's static key).
    #[inline]
    pub fn record_run(&self, elapsed_ns: u64) {
        self.run_cnt.fetch_add(1, Ordering::Relaxed);
        self.run_time_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
    }
}

/// One decoded eBPF instruction (uapi bpf_insn, byte layout
/// code/dst:src/off/imm, little-endian).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Insn {
    pub code: u8,
    /// dst_reg (low nibble of byte 1).
    pub dst: u8,
    /// src_reg (high nibble of byte 1).
    pub src: u8,
    pub off: i16,
    pub imm: i32,
}

/// Size class of a memory access instruction (B/B/H/W/DW → 1/2/4/8).
pub fn access_size(code: u8) -> Option<usize> {
    match code & 0x18 {
        uapi::BPF_B => Some(1),
        uapi::BPF_H => Some(2),
        uapi::BPF_W => Some(4),
        uapi::BPF_DW => Some(8),
        _ => None,
    }
}

/// Per-instruction auxiliary data the verifier resolves at load time.
#[derive(Clone, Copy, Default)]
pub struct InsnAux {
    /// For LDDW pseudo-map-fd insns: index into `maps` of the
    /// referenced map.
    pub map_idx: u16,
}

/// A loaded program. `verified == true` is the interpreter's license to
/// run (set ONLY by a successful `verify` — the gate the Phase-1 hard
/// constraint hangs on; INV-BPF-VERIFIED-1).
pub struct BpfProg {
    pub id: usize,
    pub prog_type: u32,
    pub name: [u8; uapi::OBJ_NAME_LEN],
    pub insns: Vec<Insn>,
    pub aux: Vec<InsnAux>,
    /// Every map an LDDW pseudo-fd referenced, in first-reference
    /// order. The fire path pre-locks these (id order) — INV-BPF-1.
    pub maps: Vec<Arc<BpfMap>>,
    pub verified: bool,
    /// Run statistics (kernel.bpf_stats_enabled) — zero-cost until the
    /// knob is on (interp::run skips the accounting entirely when off).
    pub stats: BpfProgStats,
}

impl BpfProg {
    /// Compose the 64-bit immediate of an LDDW pair (reference shape:
    /// low u32 from insn[0], high u32 from insn[1]).
    pub fn ld_imm64(&self, pc: usize) -> u64 {
        (self.insns[pc].imm as u32 as u64) | ((self.insns[pc + 1].imm as u32 as u64) << 32)
    }
}

/// Decode raw 8-byte instruction records (user bytes) into `out`.
/// Malformed register fields (>10) are rejected here with EINVAL —
/// the reference's decode-stage check before any semantic walk.
pub fn decode_insns(raw: &[u8], insn_cnt: usize) -> Result<Vec<Insn>, i32> {
    if raw.len() < insn_cnt * 8 {
        return Err(-(crate::errno::constants::EFAULT as i32));
    }
    let mut out = Vec::with_capacity(insn_cnt);
    for i in 0..insn_cnt {
        let b = &raw[i * 8..i * 8 + 8];
        let dst = b[1] & 0x0f;
        let src = b[1] >> 4;
        if dst > 10 || src > 10 {
            return Err(-(crate::errno::constants::EINVAL as i32));
        }
        out.push(Insn {
            code: b[0],
            dst,
            src,
            off: i16::from_le_bytes([b[2], b[3]]),
            imm: i32::from_le_bytes([b[4], b[5], b[6], b[7]]),
        });
    }
    Ok(out)
}
