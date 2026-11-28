//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF verifier — the Phase-1 security heart (kernel/bpf/verifier.c
//! reference model, subsetted but sound-by-construction).
//!
//! Soundness contract (the Phase-1 hard constraint): every program the
//! interpreter runs passed this walk. The rules implemented:
//!
//! V1. Register state tracking — every register is NeverInit, Unknown
//!     scalar, known Const scalar, Ranged scalar, StackPtr, CtxPtr,
//!     MapPtr, MapValPtr or known-Null. Pointer arithmetic only moves
//!     a pointer by a PROVEN-CONST scalar inside its region; pointer +
//!     unknown scalar poisons to Unknown (any later deref rejected).
//!     MOV preserves pointer kinds (ctx save/restore verifies).
//! V2. Bounds check on EVERY load/store — the source register must be
//!     a pointer kind (never a raw scalar), the offset must be provably
//!     constant, and [off, off+size) must lie inside the region.
//!     Maybe-null map-value pointers are rejected until a JEQ/JNE-0
//!     branch proves them non-null.
//! V3. div/mod-by-zero — immediate 0 → EINVAL (the reference's
//!     check_alu_op); register divisor not PROVEN >= 1 (Const >= 1 or
//!     a JEQ/JNE-0 guard refined the range) → EACCES.
//! V4. Loop termination — every back-edge (target <= pc) rejected with
//!     EACCES ("back-edge", the pre-loop-support reference rule); the
//!     whole walk is additionally bounded by the reference complexity
//!     budget (E2BIG) and a per-pc revisit cap (E2BIG) so crafted DAGs
//!     cannot make the walk itself unbounded.
//! V5. Load-size agreement — access size class must be 1/2/4/8 and
//!     the [off, off+size) window must fit the region; loads of
//!     uninitialized stack bytes are rejected; LDX/STX must carry the
//!     BPF_MEM mode (the atomic family is not supported).
//! V6. CFG discipline — no jump into an LDDW continuation, no jump
//!     outside the program, no fall-through past the last insn, r0
//!     initialized at every EXIT, unwritten registers unreadable
//!     ("!read_ok"), unreachable insns rejected (dead-code rule).
//!
//! Null/refinement support: JEQ/JNE against immediate 0 refines
//! MapValPtr(maybe_null) to Null / proven-non-null on each arm and
//! narrows scalar ranges — the canonical `if (ptr == 0) exit;` and
//! `if (n == 0) exit;` guard patterns verify. JGT/JGE/JLT/JLE vs imm
//! narrow [umin, umax] on each arm.
//!
//! This port is STRICTER than the modern reference in two documented
//! places: no loops at all (the reference allows bounded ones since
//! 5.3) and no register-divisor runtime fixup (the reference rewrites
//! possibly-zero divisors to yield 0; we reject at load). Both fail
//! closed.

#![forbid(unsafe_code)]

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::errno::constants as errno;

use super::map::BpfMap;
use super::prog::{access_size, BpfProg, Insn, InsnAux};
use super::uapi;

/// The verifier's per-register knowledge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reg {
    /// Never written (reference: "!read_ok").
    NeverInit,
    /// Scalar with fully unknown value (but written).
    Unknown,
    /// Known-constant scalar (folded imms).
    Const(u64),
    /// Scalar with a proven range [umin, umax].
    Ranged { umin: u64, umax: u64 },
    /// Frame pointer family: constant offset from the frame base;
    /// region is [-BPF_STACK_SIZE, 0) relative to the base (r10).
    StackPtr { off: i32 },
    /// The program's ctx argument (the tracepoint data blob).
    CtxPtr,
    /// A whole map (only ever passed to helpers; never dereferenced).
    MapPtr { map_idx: usize },
    /// Pointer into a map value (from bpf_map_lookup_elem); deref
    /// bounds [off, off + value_size).
    MapValPtr {
        map_idx: usize,
        off: i32,
        maybe_null: bool,
    },
    /// A scalar/pointer proven to be 0 (JEQ-0-taken refinement).
    Null,
}

/// Byte-initialized map of the 512-byte stack frame (bitset).
#[derive(Clone)]
struct StackInit {
    bits: [u64; uapi::BPF_STACK_SIZE / 64],
}

impl StackInit {
    const fn new() -> Self {
        StackInit {
            bits: [0; uapi::BPF_STACK_SIZE / 64],
        }
    }
    fn mark(&mut self, start: usize, len: usize) {
        for i in start..(start + len).min(uapi::BPF_STACK_SIZE) {
            self.bits[i / 64] |= 1u64 << (i % 64);
        }
    }
    fn all_marked(&self, start: usize, len: usize) -> bool {
        if start + len > uapi::BPF_STACK_SIZE {
            return false;
        }
        (start..start + len).all(|i| self.bits[i / 64] & (1u64 << (i % 64)) != 0)
    }
}

#[derive(Clone)]
struct State {
    regs: [Reg; 11],
    stack: StackInit,
}

impl State {
    fn reg(&self, r: usize) -> Reg {
        self.regs[r]
    }
    fn entry(ctx_ptr: bool) -> Self {
        let mut regs = [Reg::NeverInit; 11];
        if ctx_ptr {
            regs[1] = Reg::CtxPtr;
        }
        regs[10] = Reg::StackPtr { off: 0 };
        State {
            regs,
            stack: StackInit::new(),
        }
    }
}

/// Verifier failure: errno (what the syscall returns) + message (what
/// lands in the caller's log_buf when requested).
pub struct VerifyError {
    pub errno: i32,
    pub msg: alloc::string::String,
}

fn verr(errno: i32, msg: &str) -> VerifyError {
    VerifyError {
        errno: -(errno as i32),
        msg: alloc::string::String::from(msg),
    }
}

const E_INVAL: i32 = errno::EINVAL;
const E_ACCES: i32 = errno::EACCES;
const E_2BIG: i32 = errno::E2BIG;

/// Per-pc revisit cap (bounds crafted-DAG walks; the reference's
/// complexity limit covers the same threat at a coarser grain).
const PER_PC_VISIT_CAP: u32 = 1024;

/// pc is the second half of an LDDW pair?
fn is_lddw_continuation(insns: &[Insn], pc: usize) -> bool {
    pc > 0 && pc < insns.len() && insns[pc - 1].code == uapi::BPF_LD_IMM64_RAW
}

enum MemSrc {
    Stack(i32),
    Ctx,
    MapVal { map_idx: usize, off: i32 },
}

struct Walker<'a> {
    prog: &'a mut BpfProg,
    ctx_size: usize,
    reached: Vec<bool>,
    visits: Vec<u32>,
    budget: u32,
}

impl<'a> Walker<'a> {
    /// V2/V5 window check: constant offset + size inside [0, region).
    fn check_window(&self, off: i64, size: usize, region: usize, what: &str) -> Result<(), VerifyError> {
        if off < 0 || (off as u128) + (size as u128) > region as u128 {
            return Err(verr(
                E_ACCES,
                alloc::format!(
                    "access offset {} size {} outside {} bounds {}",
                    off, size, what, region
                )
                .as_str(),
            ));
        }
        Ok(())
    }

    fn map_of(&self, map_idx: usize) -> Result<&Arc<BpfMap>, VerifyError> {
        self.prog
            .maps
            .get(map_idx)
            .ok_or_else(|| verr(E_ACCES, "bad map reference"))
    }

    fn map_value_size(&self, map_idx: usize) -> Result<usize, VerifyError> {
        Ok(self.map_of(map_idx)?.value_size as usize)
    }

    fn map_key_size(&self, map_idx: usize) -> Result<usize, VerifyError> {
        Ok(self.map_of(map_idx)?.key_size as usize)
    }

    fn step_cond(&mut self, pc: usize, st: State) -> Result<(), VerifyError> {
        if pc >= self.prog.insns.len() {
            return Err(verr(E_ACCES, "fell off program end without exit"));
        }
        self.step(pc, st)
    }

    /// One walk step over `pc` with state `st`.
    fn step(&mut self, pc: usize, st: State) -> Result<(), VerifyError> {
        if self.budget == 0 {
            return Err(verr(E_2BIG, "verifier complexity limit"));
        }
        self.budget -= 1;
        if self.visits[pc] >= PER_PC_VISIT_CAP {
            return Err(verr(E_2BIG, "per-instruction revisit cap"));
        }
        self.visits[pc] += 1;
        self.reached[pc] = true;

        let ins = self.prog.insns[pc];
        let code = ins.code;

        // --- LDDW (16-byte pseudo instruction) ---
        if code == uapi::BPF_LD_IMM64_RAW {
            if pc + 1 >= self.prog.insns.len() {
                return Err(verr(E_ACCES, "truncated ld_imm64"));
            }
            match ins.src {
                0 => {
                    let mut st = st;
                    st.regs[ins.dst as usize] = Reg::Const(self.prog.ld_imm64(pc));
                    return self.step_cond(pc + 2, st);
                }
                uapi::BPF_PSEUDO_MAP_FD => {
                    let fd = self.prog.insns[pc + 1].imm as u32;
                    let map = match super::map_from_fd_raw(fd) {
                        Some(m) => m,
                        None => return Err(verr(E_ACCES, "ld_imm64: bad map fd")),
                    };
                    let map_idx = self.prog.maps.len();
                    self.prog.maps.push(map);
                    let aux = InsnAux {
                        map_idx: map_idx as u16,
                    };
                    self.prog.aux[pc] = aux;
                    self.prog.aux[pc + 1] = aux;
                    let mut st = st;
                    st.regs[ins.dst as usize] = Reg::MapPtr { map_idx };
                    return self.step_cond(pc + 2, st);
                }
                _ => {
                    return Err(verr(
                        E_ACCES,
                        "ld_imm64: unsupported src_reg pseudo type",
                    ))
                }
            }
        }

        match code & 0x07 {
            uapi::BPF_ALU64 | uapi::BPF_ALU => self.alu(pc, st),
            uapi::BPF_JMP => self.jmp(pc, st),
            uapi::BPF_LDX => self.ldx(pc, st),
            uapi::BPF_ST | uapi::BPF_STX => self.store(pc, st),
            uapi::BPF_LD => {
                // Legacy cBPF-style LD classes are not eBPF; reject.
                Err(verr(E_ACCES, "legacy BPF_LD class in eBPF program"))
            }
            _ => Err(verr(E_ACCES, "unknown instruction class")),
        }
    }

    /// Scalar operand value when statically known (None = unknown).
    fn src_val(&self, st: &State, ins: &Insn) -> Result<Option<u64>, VerifyError> {
        if ins.code & 0x08 == uapi::BPF_X {
            let r = st.reg(ins.src as usize);
            match r {
                Reg::NeverInit => Err(verr(
                    E_ACCES,
                    alloc::format!("R{} !read_ok", ins.src).as_str(),
                )),
                Reg::Const(v) => Ok(Some(v)),
                Reg::Null => Ok(Some(0)),
                _ => Ok(None),
            }
        } else {
            // Immediate source, sign-extended for ALU64 (reference
            // composes s32 imm into the 64-bit op).
            Ok(Some(ins.imm as i64 as u64))
        }
    }

    fn alu(&mut self, pc: usize, mut st: State) -> Result<(), VerifyError> {
        let ins = self.prog.insns[pc];
        let op = ins.code & 0xf0;
        let dst = ins.dst as usize;
        if dst == 10 {
            return Err(verr(E_ACCES, "R10 is read-only"));
        }
        // NOTE: the DESTINATION may be unwritten (first write to a
        // register is exactly what ALU does); only SOURCES carry the
        // !read_ok rule (src_val / the MOV X arm below).
        let cur = st.reg(dst);
        let is64 = ins.code & 0x07 == uapi::BPF_ALU64;

        // MOV: copy the operand (register copies keep pointer kinds —
        // the ctx-save `mov r6 = r1` pattern must survive).
        if op == uapi::BPF_MOV {
            if ins.code & 0x08 == uapi::BPF_X {
                let src = st.reg(ins.src as usize);
                if src == Reg::NeverInit {
                    return Err(verr(
                        E_ACCES,
                        alloc::format!("R{} !read_ok", ins.src).as_str(),
                    ));
                }
                // 32-bit MOV truncates — pointers lose their kind
                // (reference poisons the same way).
                st.regs[dst] = if is64 {
                    src
                } else if matches!(src, Reg::Const(_) | Reg::Null) {
                    match src {
                        Reg::Const(v) => Reg::Const(v & 0xffff_ffff),
                        _ => Reg::Const(0),
                    }
                } else {
                    Reg::Unknown
                };
            } else {
                let v = ins.imm as i64 as u64;
                st.regs[dst] = if is64 {
                    Reg::Const(v)
                } else {
                    Reg::Const(v & 0xffff_ffff)
                };
            }
            return self.step_cond(pc + 1, st);
        }

        // Pointer arithmetic: only ALU64 ADD/SUB by a scalar operand.
        let srcv = self.src_val(&st, &ins)?;
        let is_ptr = matches!(
            cur,
            Reg::StackPtr { .. } | Reg::MapValPtr { .. }
        );
        if is_ptr {
            if !(op == uapi::BPF_ADD || op == uapi::BPF_SUB) || !is64 {
                // Any other ALU op on a pointer poisons it to Unknown
                // (sound: later derefs fail V2).
                st.regs[dst] = Reg::Unknown;
                return self.step_cond(pc + 1, st);
            }
            let delta = match srcv {
                Some(v) => v as i64,
                None => {
                    // Pointer + unknown scalar → poison (V1).
                    st.regs[dst] = Reg::Unknown;
                    return self.step_cond(pc + 1, st);
                }
            };
            match cur {
                Reg::StackPtr { off } => {
                    let noff = if op == uapi::BPF_ADD {
                        off + delta as i32
                    } else {
                        off - delta as i32
                    };
                    // Frame window [-512, 0].
                    if noff < -(uapi::BPF_STACK_SIZE as i32) || noff > 0 {
                        return Err(verr(E_ACCES, "stack pointer out of frame"));
                    }
                    st.regs[dst] = Reg::StackPtr { off: noff };
                }
                Reg::MapValPtr {
                    map_idx,
                    off,
                    maybe_null,
                } => {
                    if maybe_null {
                        return Err(verr(
                            E_ACCES,
                            "arithmetic on maybe-null map value",
                        ));
                    }
                    let noff = if op == uapi::BPF_ADD {
                        off + delta as i32
                    } else {
                        off - delta as i32
                    };
                    let vsize = self.map_value_size(map_idx)? as i64;
                    if (noff as i64) < 0 || (noff as i64) > vsize {
                        return Err(verr(E_ACCES, "map value pointer out of bounds"));
                    }
                    st.regs[dst] = Reg::MapValPtr {
                        map_idx,
                        off: noff,
                        maybe_null: false,
                    };
                }
                _ => unreachable!(),
            }
            return self.step_cond(pc + 1, st);
        }

        // Pointer SOURCE operand on a scalar destination: poison
        // (reference rejects outright; the poison keeps us sound).
        if matches!(
            cur,
            Reg::CtxPtr | Reg::MapPtr { .. }
        ) {
            st.regs[dst] = Reg::Unknown;
            return self.step_cond(pc + 1, st);
        }

        // NEG: no source operand.
        if op == uapi::BPF_NEG {
            st.regs[dst] = match cur {
                Reg::Const(x) => Reg::Const(x.wrapping_neg()),
                _ => Reg::Unknown,
            };
            return self.step_cond(pc + 1, st);
        }

        // DIV/MOD by zero (V3).
        if op == uapi::BPF_DIV || op == uapi::BPF_MOD {
            if ins.code & 0x08 == uapi::BPF_K && ins.imm == 0 {
                return Err(verr(E_INVAL, "div by zero"));
            }
            if ins.code & 0x08 == uapi::BPF_X {
                // Register divisor must be PROVEN nonzero.
                match st.reg(ins.src as usize) {
                    Reg::Const(v) if v >= 1 => {}
                    Reg::Ranged { umin, .. } if umin >= 1 => {}
                    _ => {
                        return Err(verr(
                            E_ACCES,
                            alloc::format!(
                                "R{} unproven division by possible zero",
                                ins.src
                            )
                            .as_str(),
                        ))
                    }
                }
            }
        }

        // Shifts: immediate >= width rejected (the reference's
        // "shift by >= width is undefined" rule); register shifts keep
        // the result Unknown (hardware masks the amount — sound).
        if op == uapi::BPF_LSH || op == uapi::BPF_RSH || op == uapi::BPF_ARSH {
            if ins.code & 0x08 == uapi::BPF_K {
                let w: u64 = if is64 { 64 } else { 32 };
                if (ins.imm as u64) >= w {
                    return Err(verr(E_ACCES, "shift out of width"));
                }
            }
        }

        // Generic scalar ALU, const-folded when both operands are
        // known.
        let a = match cur {
            Reg::Const(x) => Some(x),
            Reg::Null => Some(0),
            _ => None,
        };
        st.regs[dst] = match (a, srcv) {
            (Some(a), Some(b)) => match scalar_alu(op, a, b, is64) {
                Some(v) => Reg::Const(v),
                None => Reg::Unknown,
            },
            _ => Reg::Unknown,
        };
        self.step_cond(pc + 1, st)
    }

    /// V2: the memory source register MUST be a pointer kind.
    fn mem_src(&self, st: &State, reg: usize) -> Result<MemSrc, VerifyError> {
        match st.reg(reg) {
            Reg::NeverInit => Err(verr(
                E_ACCES,
                alloc::format!("R{} !read_ok", reg).as_str(),
            )),
            Reg::StackPtr { off } => Ok(MemSrc::Stack(off)),
            Reg::CtxPtr => Ok(MemSrc::Ctx),
            Reg::MapValPtr {
                map_idx,
                off,
                maybe_null,
            } => {
                if maybe_null {
                    return Err(verr(
                        E_ACCES,
                        alloc::format!(
                            "R{} maybe-null map value access",
                            reg
                        )
                        .as_str(),
                    ));
                }
                Ok(MemSrc::MapVal { map_idx, off })
            }
            _ => Err(verr(
                E_ACCES,
                alloc::format!("R{} is not a pointer", reg).as_str(),
            )),
        }
    }

    fn ldx(&mut self, pc: usize, mut st: State) -> Result<(), VerifyError> {
        let ins = self.prog.insns[pc];
        // LDX must be BPF_MEM mode.
        if ins.code & 0xe0 != 0x60 {
            return Err(verr(E_ACCES, "unsupported LDX mode"));
        }
        let size = access_size(ins.code).ok_or_else(|| verr(E_ACCES, "bad access size"))?;
        let src = ins.src as usize;
        let eff = ins.off as i64;
        match self.mem_src(&st, src)? {
            MemSrc::Stack(base) => {
                let lo = base as i64 + eff;
                if lo < -(uapi::BPF_STACK_SIZE as i64) || lo + size as i64 > 0 {
                    return Err(verr(E_ACCES, "stack load out of frame"));
                }
                let idx = (lo + uapi::BPF_STACK_SIZE as i64) as usize;
                if !st.stack.all_marked(idx, size) {
                    return Err(verr(E_ACCES, "load of uninitialized stack"));
                }
                st.regs[ins.dst as usize] = Reg::Unknown;
            }
            MemSrc::Ctx => {
                self.check_window(eff, size, self.ctx_size, "ctx")?;
                st.regs[ins.dst as usize] = Reg::Unknown;
            }
            MemSrc::MapVal { map_idx, off: base } => {
                let vs = self.map_value_size(map_idx)?;
                let lo = base as i64 + eff;
                self.check_window(lo, size, vs, "map value")?;
                st.regs[ins.dst as usize] = Reg::Unknown;
            }
        }
        self.step_cond(pc + 1, st)
    }

    fn store(&mut self, pc: usize, mut st: State) -> Result<(), VerifyError> {
        let ins = self.prog.insns[pc];
        if ins.code & 0xe0 != 0x60 {
            return Err(verr(E_ACCES, "unsupported ST/STX mode (atomics unsupported)"));
        }
        let size = access_size(ins.code).ok_or_else(|| verr(E_ACCES, "bad access size"))?;
        // NOTE: ins.dst here is the POINTER register — r10-base stores
        // are the standard stack pattern (the reference forbids R10 as
        // an ALU destination only; alu() keeps that check).
        // STX stores the src register — it must be written.
        if ins.code & 0x07 == uapi::BPF_STX && st.reg(ins.src as usize) == Reg::NeverInit {
            return Err(verr(
                E_ACCES,
                alloc::format!("R{} !read_ok", ins.src).as_str(),
            ));
        }
        let src = ins.dst as usize;
        let eff = ins.off as i64;
        match self.mem_src(&st, src)? {
            MemSrc::Stack(base) => {
                let lo = base as i64 + eff;
                if lo < -(uapi::BPF_STACK_SIZE as i64) || lo + size as i64 > 0 {
                    return Err(verr(E_ACCES, "stack store out of frame"));
                }
                let idx = (lo + uapi::BPF_STACK_SIZE as i64) as usize;
                st.stack.mark(idx, size);
            }
            MemSrc::Ctx => {
                // The tracepoint ctx is read-only for BPF (the
                // reference marks ctx program-type-read-only).
                return Err(verr(E_ACCES, "ctx is read-only"));
            }
            MemSrc::MapVal { map_idx, off: base } => {
                let vs = self.map_value_size(map_idx)?;
                let lo = base as i64 + eff;
                self.check_window(lo, size, vs, "map value")?;
            }
        }
        self.step_cond(pc + 1, st)
    }

    fn jmp(&mut self, pc: usize, st: State) -> Result<(), VerifyError> {
        let ins = self.prog.insns[pc];
        let op = ins.code & 0xf0;

        if op == uapi::BPF_CALL {
            if ins.code & 0x08 != uapi::BPF_K {
                return Err(verr(E_ACCES, "pseudo calls (tail calls) unsupported"));
            }
            return self.call(pc, st);
        }
        if op == uapi::BPF_EXIT {
            if st.regs[0] == Reg::NeverInit {
                return Err(verr(E_ACCES, "R0 !read_ok at exit"));
            }
            return Ok(());
        }

        // Branch: two successor states.
        let dst = ins.dst as usize;
        let cur = st.reg(dst);
        if cur == Reg::NeverInit {
            return Err(verr(
                E_ACCES,
                alloc::format!("R{} !read_ok", dst).as_str(),
            ));
        }
        let cmp_reg = ins.code & 0x08 == uapi::BPF_X;
        let cmp_val = if cmp_reg {
            let r = st.reg(ins.src as usize);
            match r {
                Reg::NeverInit => {
                    return Err(verr(
                        E_ACCES,
                        alloc::format!("R{} !read_ok", ins.src).as_str(),
                    ))
                }
                Reg::Const(v) => Some(v),
                Reg::Null => Some(0),
                _ => None,
            }
        } else {
            Some(ins.imm as i64 as u64)
        };

        let mut taken = st.clone();
        let mut fall = st.clone();
        let imm0 = cmp_val == Some(0) && !cmp_reg;

        match op {
            uapi::BPF_JEQ if imm0 => {
                // Taken: value IS 0.
                if let Reg::MapValPtr { maybe_null: true, .. } = cur {
                    taken.regs[dst] = Reg::Null;
                }
                if let Reg::Ranged { umax, .. } = cur {
                    if umax == 0 {
                        taken.regs[dst] = Reg::Null;
                    }
                }
                // Fall-through: value != 0.
                match cur {
                    Reg::MapValPtr { map_idx, off, .. } => {
                        fall.regs[dst] = Reg::MapValPtr {
                            map_idx,
                            off,
                            maybe_null: false,
                        };
                    }
                    Reg::Const(0) => {
                        fall.regs[dst] = Reg::Null;
                    }
                    Reg::Ranged { umin, umax: 0 } => {
                        fall.regs[dst] = Reg::Null;
                    }
                    Reg::Ranged { umin, umax } => {
                        fall.regs[dst] = Reg::Ranged {
                            umin: umin.max(1),
                            umax,
                        };
                    }
                    Reg::Unknown => {
                        fall.regs[dst] = Reg::Ranged {
                            umin: 1,
                            umax: u64::MAX,
                        };
                    }
                    _ => {}
                }
            }
            uapi::BPF_JNE if imm0 => {
                // Taken: value != 0.
                match cur {
                    Reg::MapValPtr { map_idx, off, .. } => {
                        taken.regs[dst] = Reg::MapValPtr {
                            map_idx,
                            off,
                            maybe_null: false,
                        };
                    }
                    Reg::Const(0) => {
                        taken.regs[dst] = Reg::Null;
                    }
                    Reg::Ranged { umin, umax } => {
                        taken.regs[dst] = Reg::Ranged {
                            umin: umin.max(1),
                            umax,
                        };
                    }
                    Reg::Unknown => {
                        taken.regs[dst] = Reg::Ranged {
                            umin: 1,
                            umax: u64::MAX,
                        };
                    }
                    // Pointer kinds (non-map-value) can never be 0 —
                    // keep them intact (the `if ctx != 0` pattern).
                    _ => {}
                }
                // Fall-through: value IS 0.
                if let Reg::MapValPtr { maybe_null: true, .. } = cur {
                    fall.regs[dst] = Reg::Null;
                }
                if let Reg::Ranged { umax: 0, .. } = cur {
                    fall.regs[dst] = Reg::Null;
                }
            }
            uapi::BPF_JGT if !cmp_reg => {
                if let Some(v) = cmp_val {
                    refine(&mut taken, cur, dst, v.saturating_add(1), u64::MAX);
                    refine(&mut fall, cur, dst, 0, v);
                }
            }
            uapi::BPF_JGE if !cmp_reg => {
                if let Some(v) = cmp_val {
                    refine(&mut taken, cur, dst, v, u64::MAX);
                    refine(&mut fall, cur, dst, 0, v.saturating_sub(1));
                }
            }
            uapi::BPF_JLT if !cmp_reg => {
                if let Some(v) = cmp_val {
                    refine(&mut taken, cur, dst, 0, v.saturating_sub(1));
                    refine(&mut fall, cur, dst, v, u64::MAX);
                }
            }
            uapi::BPF_JLE if !cmp_reg => {
                if let Some(v) = cmp_val {
                    refine(&mut taken, cur, dst, 0, v);
                    refine(&mut fall, cur, dst, v.saturating_add(1), u64::MAX);
                }
            }
            _ => {}
        }

        // Jump target discipline (V4/V6).
        let tpc = pc as i64 + 1 + ins.off as i64;
        if tpc < 0 || tpc as usize > self.prog.insns.len() {
            return Err(verr(E_ACCES, "jump out of program"));
        }
        let tpc = tpc as usize;
        if is_lddw_continuation(&self.prog.insns, tpc) {
            return Err(verr(E_ACCES, "jump into ld_imm64 continuation"));
        }
        if tpc <= pc {
            return Err(verr(E_ACCES, "back-edge (loops unsupported)"));
        }
        if tpc < self.prog.insns.len() {
            self.step(tpc, taken)?;
        }
        // Fall-through successor — must not land on an LDDW
        // continuation (only LDDW itself consumes that slot).
        let fpc = pc + 1;
        if is_lddw_continuation(&self.prog.insns, fpc) {
            return Err(verr(E_ACCES, "branch falls into ld_imm64 continuation"));
        }
        self.step_cond(fpc, fall)
    }

    fn call(&mut self, pc: usize, mut st: State) -> Result<(), VerifyError> {
        let ins = self.prog.insns[pc];
        let fid = ins.imm as u32;

        // Per-program-type helper scoping (the reference's per-type
        // func_proto tables). Unknown helpers fail closed here too.
        if !helper_allowed(self.prog.prog_type, fid) {
            return Err(verr(
                E_ACCES,
                alloc::format!("helper {} not allowed for prog type {}", fid, self.prog.prog_type)
                    .as_str(),
            ));
        }

        // Map-type ↔ helper compatibility (reference
        // check_map_func_compatibility): the element ops do not apply
        // to pointer-array maps.
        if matches!(
            fid,
            uapi::BPF_FUNC_MAP_LOOKUP_ELEM
                | uapi::BPF_FUNC_MAP_UPDATE_ELEM
                | uapi::BPF_FUNC_MAP_DELETE_ELEM
        ) {
            if let Reg::MapPtr { map_idx } = st.reg(1) {
                if let Ok(m) = self.map_of(map_idx) {
                    if m.map_type == uapi::BPF_MAP_TYPE_PERF_EVENT_ARRAY {
                        return Err(verr(
                            E_INVAL,
                            "elem ops unsupported on perf_event_array maps",
                        ));
                    }
                }
            }
        }

        match fid {
            uapi::BPF_FUNC_MAP_LOOKUP_ELEM => {
                let mi = self.expect_map_reg(&st, 1)?;
                let ks = self.map_key_size(mi)?;
                self.expect_stack_window(&st, 2, ks, "key")?;
                st.regs[0] = Reg::MapValPtr {
                    map_idx: mi,
                    off: 0,
                    maybe_null: true,
                };
            }
            uapi::BPF_FUNC_MAP_UPDATE_ELEM => {
                let mi = self.expect_map_reg(&st, 1)?;
                let ks = self.map_key_size(mi)?;
                let vs = self.map_value_size(mi)?;
                self.expect_stack_window(&st, 2, ks, "key")?;
                self.expect_stack_window(&st, 3, vs, "value")?;
                match st.reg(4) {
                    Reg::Const(v) if v <= uapi::BPF_EXIST => {}
                    _ => {
                        return Err(verr(
                            E_ACCES,
                            "R4 update flags must be const BPF_ANY/NOEXIST/EXIST",
                        ))
                    }
                }
                st.regs[0] = Reg::Const(0);
            }
            uapi::BPF_FUNC_MAP_DELETE_ELEM => {
                let mi = self.expect_map_reg(&st, 1)?;
                let ks = self.map_key_size(mi)?;
                self.expect_stack_window(&st, 2, ks, "key")?;
                st.regs[0] = Reg::Const(0);
            }
            uapi::BPF_FUNC_KTIME_GET_NS
            | uapi::BPF_FUNC_GET_SMP_PROCESSOR_ID
            | uapi::BPF_FUNC_GET_CURRENT_PID_TGID => {
                st.regs[0] = Reg::Unknown;
            }
            uapi::BPF_FUNC_PERF_EVENT_OUTPUT => {
                // bpf_perf_event_output(map, flags, data, size).
                // r1: a PERF_EVENT_ARRAY map (the reference scopes the
                // helper to that map type).
                let mi = self.expect_map_reg(&st, 1)?;
                let m = self.map_of(mi)?;
                if m.map_type != uapi::BPF_MAP_TYPE_PERF_EVENT_ARRAY {
                    return Err(verr(
                        E_INVAL,
                        "helper perf_event_output requires a perf_event_array map",
                    ));
                }
                // r2 (flags): ARG_ANYTHING — any scalar (runtime
                // checks the high-word-zero / CURRENT_CPU contract).
                match st.reg(2) {
                    Reg::NeverInit => {
                        return Err(verr(E_ACCES, "R2 !read_ok"));
                    }
                    _ => {}
                }
                // r4 (size): ARG_CONST_SIZE_OR_ZERO.
                let size = match st.reg(4) {
                    Reg::Const(v) => v as usize,
                    Reg::Null => 0usize,
                    _ => {
                        return Err(verr(
                            E_ACCES,
                            "R4 perf_event_output size must be const",
                        ))
                    }
                };
                if size > uapi::BPF_STACK_SIZE {
                    return Err(verr(E_ACCES, "perf_event_output size over cap"));
                }
                // r3 (data): ARG_PTR_TO_MEM — a stack frame window or
                // the ctx blob (CtxPtr arithmetic is untracked, so
                // only the unoffset ctx pointer reaches here).
                match st.reg(3) {
                    Reg::StackPtr { .. } => {
                        self.expect_stack_window(&st, 3, size, "data")?;
                    }
                    Reg::CtxPtr => {
                        self.check_window(0, size, self.ctx_size, "ctx")?;
                    }
                    _ => {
                        return Err(verr(
                            E_ACCES,
                            "R3 perf_event_output data must be stack or ctx",
                        ))
                    }
                }
                st.regs[0] = Reg::Const(0);
            }
            _ => {
                return Err(verr(
                    E_ACCES,
                    alloc::format!("unknown helper {}", fid).as_str(),
                ))
            }
        }
        // r1..r5 are clobbered by the call (reference ABI) — readable
        // but unknown afterwards.
        for r in 1..6 {
            st.regs[r] = Reg::Unknown;
        }
        self.step_cond(pc + 1, st)
    }

    fn expect_map_reg(&self, st: &State, r: usize) -> Result<usize, VerifyError> {
        match st.reg(r) {
            Reg::MapPtr { map_idx } => Ok(map_idx),
            _ => Err(verr(
                E_ACCES,
                alloc::format!("R{} expected map pointer", r).as_str(),
            )),
        }
    }

    fn expect_stack_window(
        &self,
        st: &State,
        r: usize,
        size: usize,
        what: &str,
    ) -> Result<(), VerifyError> {
        match st.reg(r) {
            Reg::StackPtr { off } => {
                let lo = off as i64;
                if lo < -(uapi::BPF_STACK_SIZE as i64) || lo + size as i64 > 0 {
                    return Err(verr(
                        E_ACCES,
                        alloc::format!("R{} {} window out of frame", r, what).as_str(),
                    ));
                }
                let idx = (lo + uapi::BPF_STACK_SIZE as i64) as usize;
                if !st.stack.all_marked(idx, size) {
                    return Err(verr(
                        E_ACCES,
                        alloc::format!("R{} {} not initialized", r, what).as_str(),
                    ));
                }
                Ok(())
            }
            _ => Err(verr(
                E_ACCES,
                alloc::format!("R{} expected stack pointer ({})", r, what).as_str(),
            )),
        }
    }
}

/// Narrow [umin, umax] on `taken`'s register (the reference's range
/// refinement); a Const keeps its exact value when the range still
/// contains it (lost precision only when contradictory-branch).
fn refine(st: &mut State, cur: Reg, dst: usize, umin: u64, umax: u64) {    let (lo, hi) = match cur {
        Reg::Const(v) => (v, v),
        Reg::Null => (0, 0),
        Reg::Ranged { umin, umax } => (umin, umax),
        _ => (umin, umax),
    };
    let lo = lo.max(umin);
    let hi = hi.min(umax);
    st.regs[dst] = if lo == hi {
        Reg::Const(lo)
    } else {
        Reg::Ranged {
            umin: lo,
            umax: hi,
        }
    };
}

/// Per-program-type helper allowlists — the port's shape of the
/// reference's per-type func_proto tables (bpf_base_func_proto +
/// tracepoint/kprobe_prog_func_proto). Every id NOT listed for a type
/// fails closed (EACCES), including reference ids this port has not
/// implemented (get_stackid / get_func_ip / trace_printk…).
///
/// BASE is the bpf_base_func_proto surface (map element ops + the
/// epoch/cpu/pid scalars). PERF_EVENT_OUTPUT rides the tracepoint and
/// kprobe tables exactly as in the reference (both proto sets carry
/// it); the two tables coincide today because their differing members
/// in the reference are all unimplemented here — the table mechanism
/// is what Phase 2 adds (documented in docs/architecture/bpf.md).
fn helper_allowed(prog_type: u32, fid: u32) -> bool {
    const BASE: &[u32] = &[
        uapi::BPF_FUNC_MAP_LOOKUP_ELEM,
        uapi::BPF_FUNC_MAP_UPDATE_ELEM,
        uapi::BPF_FUNC_MAP_DELETE_ELEM,
        uapi::BPF_FUNC_KTIME_GET_NS,
        uapi::BPF_FUNC_GET_SMP_PROCESSOR_ID,
        uapi::BPF_FUNC_GET_CURRENT_PID_TGID,
    ];
    if BASE.contains(&fid) {
        return true;
    }
    let tp_or_kp = prog_type == uapi::BPF_PROG_TYPE_TRACEPOINT
        || prog_type == uapi::BPF_PROG_TYPE_KPROBE;
    tp_or_kp && fid == uapi::BPF_FUNC_PERF_EVENT_OUTPUT
}

/// Const-fold a scalar ALU op; None = not foldable.
fn scalar_alu(op: u8, a: u64, b: u64, is64: bool) -> Option<u64> {
    if !is64 {
        let (a, b) = (a as u32 as u64, b as u32 as u64);
        let r = match op {
            uapi::BPF_ADD => a.wrapping_add(b),
            uapi::BPF_SUB => a.wrapping_sub(b),
            uapi::BPF_MUL => a.wrapping_mul(b),
            uapi::BPF_DIV => {
                if b == 0 {
                    return Some(0); // defined zero (runtime matches)
                } else {
                    a / b
                }
            }
            uapi::BPF_MOD => {
                if b == 0 {
                    return Some(a);
                } else {
                    a % b
                }
            }
            uapi::BPF_OR => a | b,
            uapi::BPF_AND => a & b,
            uapi::BPF_XOR => a ^ b,
            uapi::BPF_LSH => (a << (b & 31)) & 0xffff_ffff,
            uapi::BPF_RSH => a >> (b & 31),
            uapi::BPF_ARSH => ((a as u32 as i32) >> (b & 31)) as u32 as u64,
            uapi::BPF_MOV => a,
            _ => return None,
        };
        return Some(r & 0xffff_ffff);
    }
    match op {
        uapi::BPF_ADD => Some(a.wrapping_add(b)),
        uapi::BPF_SUB => Some(a.wrapping_sub(b)),
        uapi::BPF_MUL => Some(a.wrapping_mul(b)),
        uapi::BPF_DIV => {
            if b == 0 {
                Some(0)
            } else {
                Some(a / b)
            }
        }
        uapi::BPF_MOD => {
            if b == 0 {
                Some(a)
            } else {
                Some(a % b)
            }
        }
        uapi::BPF_OR => Some(a | b),
        uapi::BPF_AND => Some(a & b),
        uapi::BPF_XOR => Some(a ^ b),
        uapi::BPF_LSH => Some(a << (b & 63)),
        uapi::BPF_RSH => Some(a >> (b & 63)),
        uapi::BPF_ARSH => Some((a as i64 >> (b & 63)) as u64),
        uapi::BPF_MOV => Some(a),
        _ => None,
    }
}

/// Verify a fully-decoded program. On success the program is marked
/// verified (INV-BPF-VERIFIED-1 — the interpreter's license to run)
/// and its LDDW map references are resolved into `maps`. `ctx_size`
/// is the program-type's ctx extent (the tracepoint layout size for
/// BPF_PROG_TYPE_TRACEPOINT).
pub fn verify(prog: &mut BpfProg, ctx_size: usize) -> Result<(), VerifyError> {
    if prog.insns.is_empty() {
        return Err(verr(E_INVAL, "empty program"));
    }
    let n = prog.insns.len();
    let mut walker = Walker {
        prog,
        ctx_size,
        reached: alloc::vec![false; n],
        visits: alloc::vec![0; n],
        budget: uapi::BPF_COMPLEXITY_LIMIT_INSNS,
    };
    if is_lddw_continuation(&walker.prog.insns, 0) {
        return Err(verr(E_ACCES, "program starts mid-ld_imm64"));
    }
    let entry = State::entry(
        walker.prog.prog_type == uapi::BPF_PROG_TYPE_TRACEPOINT
            || walker.prog.prog_type == uapi::BPF_PROG_TYPE_KPROBE,
    );
    walker.step(0, entry)?;
    // V6: unreachable instructions rejected (the reference's
    // dead-code rule). LDDW continuations share their pair head's
    // reachability.
    for pc in 0..n {
        if !walker.reached[pc] && !is_lddw_continuation(&walker.prog.insns, pc) {
            return Err(verr(
                E_ACCES,
                alloc::format!("unreachable insn {}", pc).as_str(),
            ));
        }
    }
    walker.prog.verified = true;
    Ok(())
}
