//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF interpreter — the reference's kernel/bpf/core.c
//! ___bpf_prog_run shape (verify-then-run; no runtime re-derivation of
//! what the verifier proved, PLUS a belt-and-suspenders window check
//! on every memory access: each pointer register carries a shadow
//! (base, size) pair and every load/store re-checks its window. The
//! reference interpreter/JIT trust the verifier alone; the extra check
//! is the Phase-1 "keep the check" mandate — one compare per access,
//! and no hot kernel path reaches this code).
//!
//! Only verified programs run (INV-BPF-VERIFIED-1): `run` bails when
//! the flag is unset, and the flag is set ONLY by verify.rs on a
//! successful walk.
//!
//! The whole path is allocation-free (INV-BPF-NOALLOC-1) so programs
//! may attach to allocator-internal tracepoints (kmem:kmalloc):
//! registers/shadow/stack are frame locals, key staging is a bounded
//! stack buffer, and map updates stream value bytes through bounded
//! stack chunks (BpfMap::update_from).
//!
//! Semantics pinned to the reference:
//! - ALU64 ops sign-extend their immediate source; ALU32 ops operate
//!   on the low 32 bits and zero-extend the result.
//! - Register shifts mask the amount to the operation width (the
//!   reference's shift-fixup semantics; matches RISC-V/x86 hardware;
//!   verify.rs's const-fold uses the same masking).
//! - div by zero yields 0, mod by zero yields the dividend (the
//!   reference's divisor-fixup semantics). The verifier rejects
//!   unproven divisors at load — this is defense in depth, and it
//!   keeps the const-fold in verify.rs consistent with runtime.
//! - r10 is the frame pointer (top of the 512-byte frame); a call
//!   clobbers r1..r5; r0 carries the return value at EXIT.

#![forbid(unsafe_code)]

use alloc::sync::Arc;

use super::map::BpfMap;
use super::prog::{access_size, BpfProg};
use super::uapi;
use crate::bpf_edges as unsafe_edge;

/// Shadow pointer carried alongside each register value (the runtime
/// belt of the two-layer soundness model).
#[derive(Clone, Copy)]
enum Shadow {
    /// Scalar (no deref allowed).
    None,
    /// (base, size) window — stack frame / ctx blob / map value blob.
    Window(usize, usize),
    /// Whole-map handle (index into prog.maps; helpers only).
    Map(usize),
}

/// Total instruction-step budget (a verified program cannot loop, so
/// this never binds; it bounds damage if a verify bug ever slipped).
const RUN_STEP_BUDGET: u64 = uapi::BPF_COMPLEXITY_LIMIT_INSNS as u64;

/// bpf_perf_event_output payload cap. The verifier only proves sizes
/// out of the stack frame (≤512) or the ctx blob; the runtime cap
/// mirrors the static bound (reference: record sizes are bounded by
/// the u16 perf_event_header size field).
const PERF_OUTPUT_MAX: usize = uapi::BPF_STACK_SIZE;

/// Helper errno return as an r0 word (negative errno, two's
/// complement — the reference helpers return -errno in r0).
fn err0(e: i32) -> u64 {
    (-(e as i64)) as u64
}

/// Helper outcome: an internal fault (post-verify impossible, kills
/// the run), a scalar return value for r0, or "r0/shadow already set"
/// (the lookup pointer case).
enum HelperOut {
    Fault,
    Reg0(u64),
    Set,
}

/// Run a VERIFIED program. Returns r0 at EXIT (0 on any internal
/// inconsistency). `ctx` is the program-type's context blob.
pub fn run(prog: &BpfProg, ctx: &[u8]) -> u64 {
    if !prog.verified {
        crate::pr_warn!("bpf: refusing to run unverified prog {}", prog.id);
        return 0;
    }
    // kernel.bpf_stats_enabled: two clock reads + two relaxed adds per
    // measured run, gated by one relaxed load — the reference's
    // static-key enter/exit pair. The knob is off (and the cost is the
    // single load) on every default build.
    if super::stats_enabled() {
        let t0 = crate::drivers::timer::monotonic_ns_since_boot();
        let r = run_verified(prog, ctx, &prog.maps);
        let t1 = crate::drivers::timer::monotonic_ns_since_boot();
        prog.stats.record_run(t1.saturating_sub(t0));
        return r;
    }
    run_verified(prog, ctx, &prog.maps)
}

/// Test-only driver used by kernel/src/tests/bpf.rs: runs a program
/// with explicit map ownership (bypasses the verified-flag gate is NOT
/// possible — the test programs pass verify first).
#[cfg(feature = "unit-test")]
pub fn run_with_maps(prog: &BpfProg, ctx: &[u8], maps: &[Arc<BpfMap>]) -> u64 {
    if !prog.verified {
        crate::pr_warn!("bpf: refusing to run unverified prog {}", prog.id);
        return 0;
    }
    run_verified(prog, ctx, maps)
}

fn run_verified(prog: &BpfProg, ctx: &[u8], maps: &[Arc<BpfMap>]) -> u64 {
    let mut regs = [0u64; 11];
    let mut shadow = [Shadow::None; 11];
    let mut stack = [0u8; uapi::BPF_STACK_SIZE];

    // Entry ABI: r1 = ctx, r10 = frame pointer (top of frame).
    regs[1] = ctx.as_ptr() as u64;
    shadow[1] = Shadow::Window(ctx.as_ptr() as usize, ctx.len());
    regs[10] = (stack.as_ptr() as u64) + uapi::BPF_STACK_SIZE as u64;
    shadow[10] = Shadow::Window(stack.as_ptr() as usize, uapi::BPF_STACK_SIZE);

    let n = prog.insns.len();
    let mut pc: usize = 0;
    let mut steps = RUN_STEP_BUDGET;

    loop {
        if steps == 0 || pc >= n {
            return 0;
        }
        steps -= 1;
        let ins = prog.insns[pc];

        // LDDW pseudo instruction.
        if ins.code == uapi::BPF_LD_IMM64_RAW {
            match ins.src {
                0 => {
                    regs[ins.dst as usize] = prog.ld_imm64(pc);
                    shadow[ins.dst as usize] = Shadow::None;
                }
                uapi::BPF_PSEUDO_MAP_FD => {
                    let mi = prog.aux[pc].map_idx as usize;
                    regs[ins.dst as usize] = mi as u64;
                    shadow[ins.dst as usize] = Shadow::Map(mi);
                }
                _ => return 0,
            }
            pc += 2;
            continue;
        }

        match ins.code & 0x07 {
            uapi::BPF_ALU64 | uapi::BPF_ALU => {
                let dst = ins.dst as usize;
                if dst == 10 {
                    return 0;
                }
                let op = ins.code & 0xf0;
                let is64 = ins.code & 0x07 == uapi::BPF_ALU64;
                let srcv: u64 = if ins.code & 0x08 == uapi::BPF_X {
                    regs[ins.src as usize]
                } else if is64 {
                    ins.imm as i64 as u64
                } else {
                    ins.imm as u32 as u64
                };
                let a = regs[dst];
                regs[dst] = if is64 {
                    alu64(op, a, srcv)
                } else {
                    alu32(op, a, srcv)
                };
                // Shadow propagation: MOV copies the SOURCE's window
                // (register pointer copies carry it); arithmetic keeps
                // the DESTINATION's window (the verifier only lets
                // pointer regs do ADD/SUB, and the window travels with
                // the pointer). Scalars keep None.
                shadow[dst] = if op == uapi::BPF_MOV && ins.code & 0x08 == uapi::BPF_X {
                    shadow[ins.src as usize]
                } else {
                    shadow[dst]
                };
                pc += 1;
            }
            uapi::BPF_JMP => {
                let op = ins.code & 0xf0;
                if op == uapi::BPF_EXIT {
                    return regs[0];
                }
                if op == uapi::BPF_CALL {
                    match call_helper(ins.imm as u32, &mut regs, &mut shadow, maps) {
                        HelperOut::Fault => return 0,
                        // Scalar-returning helpers: r0 = value.
                        HelperOut::Reg0(v) => {
                            regs[0] = v;
                            shadow[0] = Shadow::None;
                        }
                        // bpf_map_lookup_elem already wrote the value
                        // POINTER into r0 (0 = miss, shadow None) — the
                        // call site must not stomp it.
                        HelperOut::Set => {}
                    }
                    for r in 1..6 {
                        regs[r] = 0;
                        shadow[r] = Shadow::None;
                    }
                    pc += 1;
                    continue;
                }
                let a = regs[ins.dst as usize];
                let b: u64 = if ins.code & 0x08 == uapi::BPF_X {
                    regs[ins.src as usize]
                } else {
                    ins.imm as i64 as u64
                };
                let taken = match op {
                    uapi::BPF_JA => true,
                    uapi::BPF_JEQ => a == b,
                    uapi::BPF_JNE => a != b,
                    uapi::BPF_JGT => a > b,
                    uapi::BPF_JGE => a >= b,
                    uapi::BPF_JLT => a < b,
                    uapi::BPF_JLE => a <= b,
                    uapi::BPF_JSET => a & b != 0,
                    _ => return 0, // signed compares: unsupported op
                };
                pc = if taken {
                    (pc as i64 + 1 + ins.off as i64) as usize
                } else {
                    pc + 1
                };
            }
            uapi::BPF_LDX => {
                let size = match access_size(ins.code) {
                    Some(s) => s,
                    None => return 0,
                };
                let src = ins.src as usize;
                let addr = regs[src].wrapping_add(ins.off as i64 as u64) as usize;
                if !window_allows(shadow[src], addr, size) {
                    return 0;
                }
                regs[ins.dst as usize] =
                    // SAFETY (delegated): window_allows proved the
                    // access inside the shadow window — the
                    // INV-BPF-MEMACCESS-1 precondition.
                    unsafe_edge::mem_read(addr as *const u8, size);
                shadow[ins.dst as usize] = Shadow::None;
                pc += 1;
            }
            uapi::BPF_ST | uapi::BPF_STX => {
                let size = match access_size(ins.code) {
                    Some(s) => s,
                    None => return 0,
                };
                let dst = ins.dst as usize;
                let addr = regs[dst].wrapping_add(ins.off as i64 as u64) as usize;
                if !window_allows(shadow[dst], addr, size) {
                    return 0;
                }
                let val: u64 = if ins.code & 0x07 == uapi::BPF_STX {
                    regs[ins.src as usize]
                } else {
                    ins.imm as i64 as u64
                };
                // SAFETY (delegated): window_allows as above.
                unsafe_edge::mem_write(addr as *mut u8, size, val);
                pc += 1;
            }
            _ => return 0,
        }
    }
}

/// Runtime window check — the belt over the verifier's proof. The
/// offset addends are i16 (verifier-bounded constants) so the wrapping
/// arithmetic cannot wrap into a false pass.
fn window_allows(sh: Shadow, addr: usize, size: usize) -> bool {
    match sh {
        Shadow::Window(base, len) => addr >= base && (addr - base) + size <= len,
        _ => false,
    }
}

fn alu64(op: u8, a: u64, b: u64) -> u64 {
    match op {
        uapi::BPF_ADD => a.wrapping_add(b),
        uapi::BPF_SUB => a.wrapping_sub(b),
        uapi::BPF_MUL => a.wrapping_mul(b),
        uapi::BPF_DIV => {
            if b == 0 {
                0
            } else {
                a / b
            }
        }
        uapi::BPF_MOD => {
            if b == 0 {
                a
            } else {
                a % b
            }
        }
        uapi::BPF_OR => a | b,
        uapi::BPF_AND => a & b,
        uapi::BPF_XOR => a ^ b,
        uapi::BPF_LSH => a.wrapping_shl((b & 63) as u32),
        uapi::BPF_RSH => a.wrapping_shr((b & 63) as u32),
        uapi::BPF_ARSH => (a as i64).wrapping_shr((b & 63) as u32) as u64,
        uapi::BPF_MOV => b,
        uapi::BPF_NEG => a.wrapping_neg(),
        _ => 0,
    }
}

fn alu32(op: u8, a: u64, b: u64) -> u64 {
    let (a, b) = (a as u32, b as u32);
    let r: u32 = match op {
        uapi::BPF_ADD => a.wrapping_add(b),
        uapi::BPF_SUB => a.wrapping_sub(b),
        uapi::BPF_MUL => a.wrapping_mul(b),
        uapi::BPF_DIV => {
            if b == 0 {
                0
            } else {
                a / b
            }
        }
        uapi::BPF_MOD => {
            if b == 0 {
                a
            } else {
                a % b
            }
        }
        uapi::BPF_OR => a | b,
        uapi::BPF_AND => a & b,
        uapi::BPF_XOR => a ^ b,
        uapi::BPF_LSH => a.wrapping_shl(b & 31),
        uapi::BPF_RSH => a.wrapping_shr(b & 31),
        uapi::BPF_ARSH => (a as i32).wrapping_shr(b & 31) as u32,
        uapi::BPF_MOV => b,
        uapi::BPF_NEG => a.wrapping_neg(),
        _ => 0,
    };
    r as u64
}

/// Copy `out.len()` bytes through a register's shadow window.
fn window_copy(regs: &[u64; 11], shadow: &[Shadow; 11], reg: usize, out: &mut [u8]) -> bool {
    let (base, len) = match shadow[reg] {
        Shadow::Window(base, len) => (base, len),
        _ => return false,
    };
    let addr = regs[reg];
    if addr < base as u64 || (addr - base as u64) + out.len() as u64 > len as u64 {
        return false;
    }
    // SAFETY (delegated): the window check above is the
    // INV-BPF-MEMACCESS-1 precondition.
    unsafe_edge::mem_copy(out.as_mut_ptr(), addr as *const u8, out.len());
    true
}

fn call_helper(
    fid: u32,
    regs: &mut [u64; 11],
    shadow: &mut [Shadow; 11],
    maps: &[Arc<BpfMap>],
) -> HelperOut {
    match fid {
        uapi::BPF_FUNC_MAP_LOOKUP_ELEM => {
            let (map, mi) = match shadow[1] {
                Shadow::Map(mi) => match maps.get(mi) {
                    Some(m) => (m, mi),
                    None => return HelperOut::Fault,
                },
                _ => return HelperOut::Fault,
            };
            let ks = map.key_size as usize;
            if ks > super::map::MAX_KEY_SIZE {
                return HelperOut::Fault;
            }
            let mut key = [0u8; super::map::MAX_KEY_SIZE];
            if !window_copy(regs, shadow, 2, &mut key[..ks]) {
                return HelperOut::Fault;
            }
            match map.value_ptr(&key[..ks]) {
                Some(ptr) => {
                    let base = ptr as usize;
                    regs[0] = base as u64;
                    shadow[0] = Shadow::Window(base, map.value_size as usize);
                }
                None => {
                    regs[0] = 0;
                    shadow[0] = Shadow::None;
                }
            }
            let _ = mi;
            HelperOut::Set
        }
        uapi::BPF_FUNC_MAP_UPDATE_ELEM => {
            let map = match shadow[1] {
                Shadow::Map(mi) => match maps.get(mi) {
                    Some(m) => m,
                    None => return HelperOut::Fault,
                },
                _ => return HelperOut::Fault,
            };
            let ks = map.key_size as usize;
            if ks > super::map::MAX_KEY_SIZE {
                return HelperOut::Fault;
            }
            let mut key = [0u8; super::map::MAX_KEY_SIZE];
            if !window_copy(regs, shadow, 2, &mut key[..ks]) {
                return HelperOut::Fault;
            }
            // The value streams straight out of the program's window
            // in bounded chunks — no value-sized staging buffer
            // (INV-BPF-NOALLOC-1).
            let (vbase, vlen) = match shadow[3] {
                Shadow::Window(base, len) => (base, len),
                _ => return HelperOut::Fault,
            };
            let vs = map.value_size as usize;
            let vaddr = regs[3];
            if vaddr < vbase as u64 || (vaddr - vbase as u64) + vs as u64 > vlen as u64 {
                return HelperOut::Fault;
            }
            let flags = regs[4];
            // Reference helper contract: update returns 0 or the
            // negative errno.
            let r = unsafe_edge::map_update_from(map, &key[..ks], vaddr as usize, vs, flags);
            HelperOut::Reg0(if r == 0 { 0 } else { (-r) as u64 })
        }
        uapi::BPF_FUNC_MAP_DELETE_ELEM => {
            let map = match shadow[1] {
                Shadow::Map(mi) => match maps.get(mi) {
                    Some(m) => m,
                    None => return HelperOut::Fault,
                },
                _ => return HelperOut::Fault,
            };
            let ks = map.key_size as usize;
            if ks > super::map::MAX_KEY_SIZE {
                return HelperOut::Fault;
            }
            let mut key = [0u8; super::map::MAX_KEY_SIZE];
            if !window_copy(regs, shadow, 2, &mut key[..ks]) {
                return HelperOut::Fault;
            }
            let r = map.delete(&key[..ks]);
            HelperOut::Reg0(if r == 0 { 0 } else { (-r) as u64 })
        }
        uapi::BPF_FUNC_KTIME_GET_NS => {
            HelperOut::Reg0(crate::drivers::timer::monotonic_ns_since_boot())
        }
        uapi::BPF_FUNC_GET_SMP_PROCESSOR_ID => {
            HelperOut::Reg0(crate::arch::cpu_id() as u64)
        }
        uapi::BPF_FUNC_GET_CURRENT_PID_TGID => {
            // High 32 = tgid (pid), low 32 = tid — the reference's
            // composition; this kernel has no thread groups yet, so
            // both halves carry the task pid.
            let pid = crate::sched::current().map(|t| t.pid() as u64).unwrap_or(0);
            HelperOut::Reg0((pid << 32) | (pid & 0xffff_ffff))
        }
        uapi::BPF_FUNC_PERF_EVENT_OUTPUT => {
            // bpf_perf_event_output(map, flags, data, size): write a
            // raw sample into the pinned perf event's ring. r1 = map
            // (PERF_EVENT_ARRAY only — the verifier scoped it), r2 =
            // flags (low 32 = cpu index or BPF_F_CURRENT_CPU, high 32
            // must be 0 — the reference's flag contract), r3/r4 =
            // data window (stack or ctx — verifier-checked; the
            // runtime re-checks the shadow window like every access).
            let map = match shadow[1] {
                Shadow::Map(mi) => match maps.get(mi) {
                    Some(m) => m,
                    None => return HelperOut::Fault,
                },
                _ => return HelperOut::Fault,
            };
            if map.map_type != uapi::BPF_MAP_TYPE_PERF_EVENT_ARRAY {
                return HelperOut::Fault;
            }
            let flags = regs[2];
            if flags >> 32 != 0 {
                return HelperOut::Reg0(err0(crate::errno::constants::EINVAL));
            }
            let idx = if flags & uapi::BPF_F_INDEX_MASK == uapi::BPF_F_CURRENT_CPU {
                crate::arch::cpu_id() as u64
            } else {
                flags & uapi::BPF_F_INDEX_MASK
            };
            let size = regs[4] as usize;
            if size > PERF_OUTPUT_MAX {
                return HelperOut::Reg0(err0(crate::errno::constants::EINVAL));
            }
            if size == 0 {
                return HelperOut::Reg0(0);
            }
            let mut buf = [0u8; PERF_OUTPUT_MAX];
            if !window_copy(regs, shadow, 3, &mut buf[..size]) {
                return HelperOut::Fault;
            }
            let r = unsafe_edge::perf_array_output(map, idx, &buf[..size]);
            HelperOut::Reg0(if r == 0 { 0 } else { (-r) as u64 })
        }
        _ => HelperOut::Fault,
    }
}
