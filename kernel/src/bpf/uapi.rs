//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF UAPI shapes — the reference include/uapi/linux/bpf.h subset this
//! kernel speaks on bpf(2).
//!
//! Every constant here is the reference's numeric value verbatim: the
//! ABI contract of bpf(2) is that a program built against Linux headers
//! works byte-for-byte on this kernel. Anything NOT in this file is
//! unsupported by construction — the verifier and the syscall layer
//! reject what they do not know (sound over permissive).

#![forbid(unsafe_code)]

// ==================== bpf_cmd ====================

/// BPF_MAP_CREATE — create a map, returns a map fd.
pub const BPF_MAP_CREATE: u32 = 0;
/// BPF_MAP_LOOKUP_ELEM — key in, value out (copy_to_user).
pub const BPF_MAP_LOOKUP_ELEM: u32 = 1;
/// BPF_MAP_UPDATE_ELEM — key + value in, flags BPF_{ANY,NOEXIST,EXIST}.
pub const BPF_MAP_UPDATE_ELEM: u32 = 2;
/// BPF_MAP_DELETE_ELEM — key in.
pub const BPF_MAP_DELETE_ELEM: u32 = 3;
/// BPF_MAP_GET_NEXT_KEY — key in (NULL = first), next key out.
pub const BPF_MAP_GET_NEXT_KEY: u32 = 4;
/// BPF_PROG_LOAD — verify + install an eBPF program, returns a prog fd.
pub const BPF_PROG_LOAD: u32 = 5;

/// Highest cmd this kernel implements. Everything above is EINVAL
/// (the reference returns EINVAL for unknown cmds, not ENOSYS — the
/// syscall itself exists whenever CONFIG_BPF=y).
pub const BPF_CMD_MAX_IMPL: u32 = BPF_PROG_LOAD;

// ==================== bpf_map_type ====================

pub const BPF_MAP_TYPE_UNSPEC: u32 = 0;
pub const BPF_MAP_TYPE_HASH: u32 = 1;
pub const BPF_MAP_TYPE_ARRAY: u32 = 2;
/// BPF_MAP_TYPE_PROG_ARRAY — numbering reserved (unsupported).
pub const BPF_MAP_TYPE_PROG_ARRAY: u32 = 3;
/// BPF_MAP_TYPE_PERF_EVENT_ARRAY (Phase 2): per-CPU table of pinned
/// perf_event fds; bpf_perf_event_output writes raw samples into the
/// pinned event's mmap ring.
pub const BPF_MAP_TYPE_PERF_EVENT_ARRAY: u32 = 4;
/// First map type this kernel does NOT implement (kept in sync with the
/// reference numbering: PERCPU_HASH is type 5 there).
pub const BPF_MAP_TYPE_FIRST_UNSUPPORTED: u32 = 5;

// ==================== bpf_prog_type ====================

pub const BPF_PROG_TYPE_UNSPEC: u32 = 0;
/// BPF_PROG_TYPE_SOCKET_FILTER — numbering reserved (unsupported v1).
pub const BPF_PROG_TYPE_SOCKET_FILTER: u32 = 1;
/// BPF_PROG_TYPE_KPROBE (Phase 2): ctx = the arch's struct pt_regs
/// blob (see bpf/kprobe.rs — the per-arch ctx-size table and the
/// argument-register offsets).
pub const BPF_PROG_TYPE_KPROBE: u32 = 2;
/// BPF_PROG_TYPE_TRACEPOINT — the one program type this kernel runs;
/// ctx = the trace event's data blob (common fields first, exactly the
/// offsets the event's tracefs "format" file declares).
pub const BPF_PROG_TYPE_TRACEPOINT: u32 = 3;
pub const BPF_PROG_TYPE_FIRST_UNSUPPORTED: u32 = 4;

// ==================== map update flags ====================

pub const BPF_ANY: u64 = 0;
pub const BPF_NOEXIST: u64 = 1;
pub const BPF_EXIST: u64 = 2;

// ==================== bpf_attr layout ====================
//
// The reference union's three implemented members, decoded by
// (offset, size) rather than a #[repr(C)] union: the syscall copies the
// user bytes once into a fixed-size staging buffer and every field read
// is a bounds-checked slice out of it. All offsets are the REFERENCE
// union member offsets verbatim (the bpf_attr ABI), so a libbpf-built
// attr decodes correctly. Larger user sizes are accepted when the tail
// is zero (bpf_check_uarg_tail_zero, E2BIG otherwise), matching the
// reference's forward-compatibility rule.

/// Size this kernel's union member set actually occupies (the prog_load
/// member ends at prog_name + 16 = 64).
pub const ATTR_KNOWN_SIZE: usize = 64;
/// The reference rejects attr sizes above PAGE_SIZE up front (E2BIG).
pub const ATTR_MAX_SIZE: usize = 4096;

// --- BPF_MAP_CREATE member ---
pub const OFF_MAP_TYPE: usize = 0; // u32
pub const OFF_KEY_SIZE: usize = 4; // u32
pub const OFF_VALUE_SIZE: usize = 8; // u32
pub const OFF_MAX_ENTRIES: usize = 12; // u32
pub const OFF_MAP_FLAGS: usize = 16; // u32
pub const OFF_MAP_NAME: usize = 28; // char[16] (after inner_map_fd@20,
// numa_node@24 — slots this port ignores but keeps in place).

// --- BPF_MAP_*_ELEM member ---
pub const OFF_MAP_FD: usize = 0; // u32
pub const OFF_KEY_PTR: usize = 8; // aligned_u64
pub const OFF_VALUE_PTR: usize = 16; // aligned_u64 (union: next_key)
pub const OFF_FLAGS: usize = 24; // u64

// --- BPF_PROG_LOAD member ---
pub const OFF_PROG_TYPE: usize = 0; // u32
pub const OFF_INSN_CNT: usize = 4; // u32
pub const OFF_INSNS_PTR: usize = 8; // aligned_u64
pub const OFF_LICENSE_PTR: usize = 16; // aligned_u64
pub const OFF_LOG_LEVEL: usize = 24; // u32
pub const OFF_LOG_SIZE: usize = 28; // u32
pub const OFF_LOG_BUF: usize = 32; // aligned_u64
pub const OFF_PROG_NAME: usize = 48; // char[16] (after kern_version@40,
// prog_flags@44 — slots this port ignores but keeps in place).

/// BPF_OBJ_NAME_LEN.
pub const OBJ_NAME_LEN: usize = 16;

// ==================== instruction encoding ====================
// include/uapi/linux/bpf.h bpf_insn:
//   u8 code; u8 dst_reg:4 | src_reg:4; s16 off; s32 imm;

/// BPF_ALU64 (class 7).
pub const BPF_ALU64: u8 = 0x07;
/// BPF_ALU — 32-bit ALU (class 4).
pub const BPF_ALU: u8 = 0x04;
/// BPF_JMP (class 5).
pub const BPF_JMP: u8 = 0x05;
/// BPF_JMP32 — 32-bit jumps (class 6). Unsupported v1: the verifier
/// rejects the class outright (sound).
pub const BPF_JMP32: u8 = 0x06;
/// BPF_LDX (class 1) — load from memory into register.
pub const BPF_LDX: u8 = 0x01;
/// BPF_ST (class 2) — store immediate to memory.
pub const BPF_ST: u8 = 0x02;
/// BPF_STX (class 3) — store register to memory.
pub const BPF_STX: u8 = 0x03;
/// BPF_LD (class 0) — special: imm64 (LDDW) only in this kernel.
pub const BPF_LD: u8 = 0x00;

// ALU/JMP operations (low nibble of the op byte).
pub const BPF_ADD: u8 = 0x00;
pub const BPF_SUB: u8 = 0x10;
pub const BPF_MUL: u8 = 0x20;
pub const BPF_DIV: u8 = 0x30;
pub const BPF_OR: u8 = 0x40;
pub const BPF_AND: u8 = 0x50;
pub const BPF_LSH: u8 = 0x60;
pub const BPF_RSH: u8 = 0x70;
pub const BPF_NEG: u8 = 0x80;
pub const BPF_MOD: u8 = 0x90;
pub const BPF_XOR: u8 = 0xa0;
pub const BPF_MOV: u8 = 0xb0;
pub const BPF_ARSH: u8 = 0xc0;

pub const BPF_JA: u8 = 0x00;
pub const BPF_JEQ: u8 = 0x10;
pub const BPF_JGT: u8 = 0x20;
pub const BPF_JGE: u8 = 0x30;
pub const BPF_JSET: u8 = 0x40;
pub const BPF_JNE: u8 = 0x50;
pub const BPF_JLT: u8 = 0xa0;
pub const BPF_JLE: u8 = 0xb0;
pub const BPF_CALL: u8 = 0x80;
pub const BPF_EXIT: u8 = 0x90;

/// Source operand: immediate (bit 3 of the op byte clear).
pub const BPF_K: u8 = 0x00;
/// Source operand: register (bit 3 of the op byte set).
pub const BPF_X: u8 = 0x08;

// Access sizes.
pub const BPF_W: u8 = 0x00; // 4 bytes
pub const BPF_H: u8 = 0x08; // 2 bytes
pub const BPF_B: u8 = 0x10; // 1 byte
pub const BPF_DW: u8 = 0x18; // 8 bytes

/// BPF_LD | BPF_IMM | BPF_DW — the 16-byte LDDW pseudo instruction.
pub const BPF_LD_IMM64_RAW: u8 = 0x18;
/// LDDW src_reg marker: map fd in the following insn's imm.
pub const BPF_PSEUDO_MAP_FD: u8 = 1;
/// LDDW src_reg marker: map value pointer + offset.
pub const BPF_PSEUDO_MAP_VALUE: u8 = 2;

// ==================== helper ids (enum bpf_func_id) ====================

pub const BPF_FUNC_UNSPEC: u32 = 0;
pub const BPF_FUNC_MAP_LOOKUP_ELEM: u32 = 1;
pub const BPF_FUNC_MAP_UPDATE_ELEM: u32 = 2;
pub const BPF_FUNC_MAP_DELETE_ELEM: u32 = 3;
pub const BPF_FUNC_KTIME_GET_NS: u32 = 5;
pub const BPF_FUNC_GET_SMP_PROCESSOR_ID: u32 = 8;
pub const BPF_FUNC_GET_CURRENT_PID_TGID: u32 = 14;
/// BPF_FUNC_perf_event_output — write a raw sample into the pinned
/// perf event's ring (the reference's helper id 23 verbatim).
pub const BPF_FUNC_PERF_EVENT_OUTPUT: u32 = 23;

/// BPF_F_INDEX_MASK — the low 32 bits of perf_event_output's flags
/// carry the target cpu index.
pub const BPF_F_INDEX_MASK: u64 = 0xffff_ffff;
/// BPF_F_CURRENT_CPU — flags value meaning "this cpu's ring".
pub const BPF_F_CURRENT_CPU: u64 = 0xffff_ffff;

// ==================== limits ====================

/// BPF_MAXINSNS — the reference load-time instruction cap (1M since
/// 4.15; the complexity limit is the real binding constraint, this is
/// the allocation bound).
pub const BPF_MAXINSNS: u32 = 1_000_000;
/// BPF_MAX_STACK — the per-program stack frame (512 bytes, as the
/// reference's BPF_STACK_SIZE(512)).
pub const BPF_STACK_SIZE: usize = 512;
/// The reference verifier complexity budget (1M processed insns across
/// the whole walk; E2BIG past it).
pub const BPF_COMPLEXITY_LIMIT_INSNS: u32 = 1_000_000;
/// This port's registry bounds (see mod.rs docs — the reference bounds
/// maps/progs via RLIMIT_MEMLOCK; this port uses fixed table sizes so
/// the v1 registry cannot grow unbounded).
pub const MAX_MAPS: usize = 64;
pub const MAX_PROGS: usize = 64;
