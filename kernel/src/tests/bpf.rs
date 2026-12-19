//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF Phase-1 unit tests: map op contracts, verifier accept/reject
//! matrix, interpreter semantics, tracepoint fire end-to-end.
//!
//! Kernel layer policy: Safe Rust over the bpf public API (the suite
//! drives the same verify/run edges the syscall and fire paths use —
//! no private unsafe).

#![forbid(unsafe_code)]

use super::{test_fail, test_group_start, test_pass};
use crate::bpf::interp;
use crate::bpf::map::BpfMap;
use crate::bpf::prog::{decode_insns, Insn};
use crate::bpf::uapi as U;
use crate::bpf::verify;
use crate::errno::constants as errno;
use alloc::vec;
use alloc::vec::Vec;

/// Build an Insn from raw parts (dst/src packed into byte 1).
fn i(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Insn {
    Insn {
        code,
        dst,
        src,
        off,
        imm,
    }
}

fn imm64(dst: u8, src: u8, lo: i32, hi: i32) -> [Insn; 2] {
    [i(U::BPF_LD_IMM64_RAW, dst, src, 0, lo), i(0, 0, 0, 0, hi)]
}

/// Encode + decode raw 8-byte records (keeps the decode stage in the
/// loop like PROG_LOAD does).
fn enc(insns: &[Insn]) -> Vec<Insn> {
    let mut raw = alloc::vec![0u8; insns.len() * 8];
    for (n, ins) in insns.iter().enumerate() {
        let b = &mut raw[n * 8..n * 8 + 8];
        b[0] = ins.code;
        b[1] = (ins.src << 4) | ins.dst;
        b[2..4].copy_from_slice(&ins.off.to_le_bytes());
        b[4..8].copy_from_slice(&ins.imm.to_le_bytes());
    }
    decode_insns(&raw, insns.len()).expect("decode")
}

/// Patch every pseudo-map-fd LDDW pair's high word to `fd` (the
/// loader's job; enc() carried the placeholder).
fn patch_map_fd(insns: &mut [Insn], fd: i32) {
    let mut n = 0;
    while n + 1 < insns.len() {
        if insns[n].code == U::BPF_LD_IMM64_RAW && insns[n].src == U::BPF_PSEUDO_MAP_FD {
            insns[n + 1].imm = fd;
        }
        n += 1;
    }
}

/// Shared test map fd for programs with pseudo-map-fd references
/// (patched into the LDDW pairs before verify, like a real loader).
static TEST_MAP_FD: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(-1);

/// Verify a program against the tracepoint ctx extent; returns the
/// errno the syscall would return (positive, 0 on accept) plus the
/// verifier message ("" on accept).
fn try_verify2(insns: &[Insn]) -> (i32, alloc::string::String) {
    let mut insns = enc(insns);
    let fd = TEST_MAP_FD.load(core::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        patch_map_fd(&mut insns, fd);
    }
    let mut p = match crate::bpf::test_make_prog(insns) {
        Ok(p) => p,
        Err(e) => return (-e, alloc::string::String::from("decode")),
    };
    let id = p.id;
    let (r, msg) = match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
        Ok(()) => (0, alloc::string::String::new()),
        Err(e) => (-e.errno, e.msg),
    };
    crate::bpf::test_free_prog_slot(id);
    (r, msg)
}

/// Assert a verifier verdict with the message on mismatch.
fn expect_verify(insns: &[Insn], want: i32, name: &str) {
    let (got, msg) = try_verify2(insns);
    if got == want {
        test_pass(name);
    } else {
        test_fail(
            name,
            alloc::format!("errno={} want={} msg='{}'", got, want, msg).as_str(),
        );
    }
}

/// Close a test fd (the suite's boot-task fdtable is shared with the
/// ioctl/fd tests that run later — leaked numbers change their
/// observable behavior).
fn close_test_fd(fd: i32) {
    if fd >= 0 {
        if let Some(t) = crate::sched::get_current_fdtable() {
            let _ = t.close_fd(fd as usize);
        }
    }
}

/// Verify + return the program (maps resolved through real fds).
fn verify_ok(insns: &[Insn], map_fd: i32) -> crate::bpf::prog::BpfProg {
    let mut insns = enc(insns);
    if map_fd >= 0 {
        patch_map_fd(&mut insns, map_fd);
    }
    let mut p = crate::bpf::test_make_prog(insns).expect("prog slot");
    let id = p.id;
    match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
        Ok(()) => {
            // Free the registry reservation (tests run the returned
            // local object; the registry entry shape is exercised by
            // the guest loader test).
            crate::bpf::test_free_prog_slot(id);
            p
        }
        Err(e) => {
            crate::bpf::test_free_prog_slot(id);
            panic!("verify rejected a should-pass program: {} ({})", e.msg, e.errno);
        }
    }
}

/// The canonical tracepoint counter program:
///   r6 = map; key u32 0 at [r10-8]; r0 = lookup(map, key);
///   if r0 == 0 exit; r1 = *(u64*)(r0+0); r1 += 1; store back; exit 0.
fn counter_prog() -> Vec<Insn> {
    let mut v: Vec<Insn> = Vec::new();
    v.extend_from_slice(&imm64(6, U::BPF_PSEUDO_MAP_FD, 0, 0));
    v.push(i(U::BPF_ST | U::BPF_DW | 0x60, 10, 0, -8, 0)); // *(u64*)(r10-8) = 0
    v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 1, 6, 0, 0)); // mov r1, r6
    v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0)); // mov r2, r10
    v.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8)); // add r2, -8
    v.push(i(
        U::BPF_JMP | U::BPF_CALL,
        0,
        0,
        0,
        U::BPF_FUNC_MAP_LOOKUP_ELEM as i32,
    ));
    v.push(i(U::BPF_JMP | U::BPF_JEQ | U::BPF_K, 0, 0, 4, 0)); // if r0 == 0 goto exit
    v.push(i(U::BPF_LDX | U::BPF_DW | 0x60, 1, 0, 0, 0)); // r1 = *(u64*)(r0)
    v.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 1, 0, 0, 1)); // r1 += 1
    v.push(i(U::BPF_STX | U::BPF_DW | 0x60, 0, 1, 0, 0)); // *(u64*)(r0) = r1
    v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0)); // r0 = 0
    v.push(i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0)); // exit
    v
}

pub fn test_bpf() {
    test_group_start("bpf");

    // One shared array map whose fd patches pseudo-map-fd references
    // in verify-matrix programs (the loader's job in real flows).
    {
        let m = BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 1, b"vmap")
            .expect("vmap");
        let fd = crate::bpf::test_install_map_fd(m).expect("vmap fd");
        TEST_MAP_FD.store(fd as i32, core::sync::atomic::Ordering::Relaxed);
    }

    // ==================== maps: hash contracts ====================
    let h = BpfMap::create(U::BPF_MAP_TYPE_HASH, 8, 16, 4, b"htest").expect("hash create");

    let mut vbuf = [0u8; 16];
    test_assert_eq!(
        h.lookup(&[1u8; 8], &mut vbuf),
        -(errno::ENOENT as i32),
        "bpf: hash lookup miss ENOENT"
    );
    test_assert_eq!(h.update(&[1u8; 8], &[7u8; 16], U::BPF_ANY), 0, "bpf: hash update ANY");
    test_assert_eq!(
        h.update(&[1u8; 8], &[7u8; 16], U::BPF_NOEXIST),
        -(errno::EEXIST as i32),
        "bpf: hash NOEXIST EEXIST"
    );
    test_assert_eq!(
        h.update(&[2u8; 8], &[7u8; 16], U::BPF_EXIST),
        -(errno::ENOENT as i32),
        "bpf: hash EXIST ENOENT"
    );
    assert_eq!(h.lookup(&[1u8; 8], &mut vbuf), 0);
    test_assert_eq!(vbuf, [7u8; 16], "bpf: hash lookup value");
    h.update(&[2u8; 8], &[2u8; 16], U::BPF_ANY);
    h.update(&[3u8; 8], &[3u8; 16], U::BPF_ANY);
    h.update(&[4u8; 8], &[4u8; 16], U::BPF_ANY);
    test_assert_eq!(
        h.update(&[5u8; 8], &[5u8; 16], U::BPF_ANY),
        -(errno::E2BIG as i32),
        "bpf: hash full E2BIG"
    );
    test_assert_eq!(h.delete(&[2u8; 8]), 0, "bpf: hash delete");
    test_assert_eq!(
        h.delete(&[2u8; 8]),
        -(errno::ENOENT as i32),
        "bpf: hash double-delete ENOENT"
    );
    test_assert_eq!(
        h.update(&[6u8; 8], &[6u8; 16], U::BPF_ANY),
        0,
        "bpf: hash reinsert after tomb"
    );
    let mut kbuf = [0u8; 8];
    let mut count = 0;
    let mut cur: Option<[u8; 8]> = None;
    loop {
        let r = match cur {
            None => h.get_next_key(None, &mut kbuf),
            Some(ref k) => h.get_next_key(Some(k), &mut kbuf),
        };
        if r != 0 {
            test_assert_eq!(r, -(errno::ENOENT as i32), "bpf: hash next-key end ENOENT");
            break;
        }
        cur = Some(kbuf);
        count += 1;
        if count > 10 {
            break;
        }
    }
    test_assert_eq!(count, 4, "bpf: hash next-key walk count");
    test_assert_eq!(
        h.get_next_key(Some(&[99u8; 8]), &mut kbuf),
        -(errno::ENOENT as i32),
        "bpf: hash next-key missing ENOENT"
    );

    // ==================== maps: array contracts ====================
    test_assert_eq!(
        BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 8, 8, 4, b"a")
            .err()
            .map(|e| -e),
        Some(errno::EINVAL as i32),
        "bpf: array key_size!=4 EINVAL"
    );
    let a = BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 2, b"atest").expect("array create");
    test_assert_eq!(
        a.lookup(&100u32.to_le_bytes(), &mut vbuf[..8]),
        -(errno::ENOENT as i32),
        "bpf: array OOB lookup ENOENT"
    );
    test_assert_eq!(
        a.update(&100u32.to_le_bytes(), &[0u8; 8], U::BPF_ANY),
        -(errno::E2BIG as i32),
        "bpf: array OOB update E2BIG"
    );
    test_assert_eq!(
        a.update(&0u32.to_le_bytes(), &[0u8; 8], U::BPF_NOEXIST),
        -(errno::EINVAL as i32),
        "bpf: array NOEXIST EINVAL"
    );
    test_assert_eq!(
        a.delete(&0u32.to_le_bytes()),
        -(errno::EINVAL as i32),
        "bpf: array delete EINVAL"
    );
    a.update(&1u32.to_le_bytes(), &42u64.to_le_bytes(), U::BPF_ANY);
    assert_eq!(a.lookup(&1u32.to_le_bytes(), &mut vbuf[..8]), 0);
    test_assert_eq!(vbuf[..8], 42u64.to_le_bytes(), "bpf: array update+lookup");
    test_assert_eq!(
        a.get_next_key(Some(&1u32.to_le_bytes()), &mut kbuf[..4]),
        0,
        "bpf: array wrap next-key"
    );
    test_assert_eq!(kbuf[..4], 0u32.to_le_bytes(), "bpf: array wraps to 0");

    // ==================== verifier: accept cases ====================
    expect_verify(&counter_prog(), 0, "bpf: verify accepts counter prog");

    // Guarded division (the div-guard pattern).
    let guarded_div: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_W | 0x60, 2, 1, 0, 0), // r2 = *(u32*)(r1+0)
        i(U::BPF_JMP | U::BPF_JEQ | U::BPF_K, 2, 0, 2, 0), // if r2 == 0 goto r0=0
        i(U::BPF_ALU64 | U::BPF_DIV | U::BPF_X, 0, 2, 0, 0), // r0 = r1 / r2
        i(U::BPF_JMP | U::BPF_JA, 0, 0, 1, 0), // goto exit
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0), // r0 = 0 (exit epilogue)
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&guarded_div, 0, "bpf: verify accepts guarded div");

    // ==================== verifier: reject matrix ====================
    let oob_ctx: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 1, 4096, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&oob_ctx, errno::EACCES as i32, "bpf: verify rejects OOB ctx load (EACCES)");

    let ctx_store: Vec<Insn> = vec![
        i(U::BPF_ST | U::BPF_W | 0x60, 1, 0, 0, 5),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&ctx_store, errno::EACCES as i32, "bpf: verify rejects ctx store");

    let div0: Vec<Insn> = vec![
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 10),
        i(U::BPF_ALU64 | U::BPF_DIV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&div0, errno::EINVAL as i32, "bpf: verify rejects div-by-zero imm (EINVAL)");

    let div_reg: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_W | 0x60, 2, 1, 0, 0),
        i(U::BPF_ALU64 | U::BPF_DIV | U::BPF_X, 0, 2, 0, 0),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&div_reg, errno::EACCES as i32, "bpf: verify rejects unproven div divisor (EACCES)");

    let loop_prog: Vec<Insn> = vec![
        i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 0, 0, 0, 1),
        i(U::BPF_JMP | U::BPF_JA, 0, 0, -2, 0), // goto 0 — back edge
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&loop_prog, errno::EACCES as i32, "bpf: verify rejects back-edge loop (EACCES)");

    let jmp_oob: Vec<Insn> = vec![
        i(U::BPF_JMP | U::BPF_JA, 0, 0, 100, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&jmp_oob, errno::EACCES as i32, "bpf: verify rejects out-of-range jump");

    let stack_oob: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 10, -600, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&stack_oob, errno::EACCES as i32, "bpf: verify rejects OOB stack load");

    let uninit: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 10, -8, 0),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&uninit, errno::EACCES as i32, "bpf: verify rejects uninitialized stack load");

    let maybe_null: Vec<Insn> = {
        let mut v: Vec<Insn> = Vec::new();
        v.extend_from_slice(&imm64(6, U::BPF_PSEUDO_MAP_FD, 0, 0));
        v.push(i(U::BPF_ST | U::BPF_DW | 0x60, 10, 0, -8, 0));
        v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 1, 6, 0, 0));
        v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0));
        v.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8));
        v.push(i(
            U::BPF_JMP | U::BPF_CALL,
            0,
            0,
            0,
            U::BPF_FUNC_MAP_LOOKUP_ELEM as i32,
        ));
        v.push(i(U::BPF_LDX | U::BPF_DW | 0x60, 1, 0, 0, 0)); // no null check
        v.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0));
        v.push(i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0));
        v
    };
    expect_verify(&maybe_null, errno::EACCES as i32, "bpf: verify rejects maybe-null deref (EACCES)");

    let scalar_deref: Vec<Insn> = vec![
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 1, 0, 0, 4096),
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 1, 0, 0),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&scalar_deref, errno::EACCES as i32, "bpf: verify rejects scalar deref");

    let bad_helper: Vec<Insn> = vec![
        i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, 9999),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&bad_helper, errno::EACCES as i32, "bpf: verify rejects unknown helper");

    let dead: Vec<Insn> = vec![
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 1),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&dead, errno::EACCES as i32, "bpf: verify rejects unreachable insns");

    let no_exit: Vec<Insn> = vec![i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0)];
    expect_verify(&no_exit, errno::EACCES as i32, "bpf: verify rejects missing exit");

    let alu32_ptr: Vec<Insn> = vec![
        i(U::BPF_ALU | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0), // 32-bit mov of fp
        i(U::BPF_ALU | U::BPF_ADD | U::BPF_K, 2, 0, 0, 4),
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 2, -8, 0),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    expect_verify(&alu32_ptr, errno::EACCES as i32, "bpf: verify rejects ALU32 pointer-poisoning deref");

    let mut bad_raw = alloc::vec![0u8; 8];
    bad_raw[0] = U::BPF_ALU64 | U::BPF_MOV | U::BPF_K;
    bad_raw[1] = 0x0b; // dst = 11 — invalid (regs are 0..=10)
    test_assert_eq!(
        decode_insns(&bad_raw, 1).err().map(|e| -e),
        Some(errno::EINVAL as i32),
        "bpf: decode rejects bad dst register (EINVAL)"
    );

    // Free the matrix's shared map fd before the interpreter block.
    close_test_fd(TEST_MAP_FD.load(core::sync::atomic::Ordering::Relaxed));

    // ==================== interpreter ====================
    {
        let insns: Vec<Insn> = vec![
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 6),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 1, 0, 0, 7),
            i(U::BPF_ALU64 | U::BPF_MUL | U::BPF_X, 0, 1, 0, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ];
        let p = verify_ok(&insns, -1);
        let r = interp::run(&p, &[0u8; 8]);
        test_assert_eq!(r, 42, "bpf: interp 6*7==42");
    }

    {
        let insns: Vec<Insn> = vec![
            i(U::BPF_ST | U::BPF_W | 0x60, 10, 0, -8, 0x0102_0304u32 as i32),
            i(U::BPF_LDX | U::BPF_W | 0x60, 0, 10, -8, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ];
        let p = verify_ok(&insns, -1);
        let r = interp::run(&p, &[0u8; 8]);
        test_assert_eq!(r, 0x0102_0304, "bpf: interp stack round-trip (32-bit zero-ext)");
    }

    {
        // ALU32 truncation: (0x1_0000_0002 + 3) & 0xffffffff == 5.
        let insns: Vec<Insn> = vec![
            i(U::BPF_LD_IMM64_RAW, 1, 0, 0, 2),
            i(0, 0, 0, 0, 1), // r1 = 0x1_0000_0002
            i(U::BPF_ALU | U::BPF_ADD | U::BPF_K, 1, 0, 0, 3),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 0, 1, 0, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ];
        let p = verify_ok(&insns, -1);
        let r = interp::run(&p, &[0u8; 8]);
        test_assert_eq!(r, 5, "bpf: interp ALU32 zero-extends result");
    }

    // End-to-end counter program: array map, pre-initialized cell,
    // run twice → counter 2.
    {
        let map = BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 1, b"cnt").expect("cnt map");
        map.update(&0u32.to_le_bytes(), &0u64.to_le_bytes(), U::BPF_ANY);
        let fd = crate::bpf::test_install_map_fd(map.clone()).expect("fd");
        let p = verify_ok(&counter_prog(), fd as i32);
        close_test_fd(fd as i32);
        let ctx: [u8; 8 + 8 * crate::trace::TRACE_ARGS] = [0; 8 + 8 * crate::trace::TRACE_ARGS];
        let r1 = interp::run(&p, &ctx);
        let r2 = interp::run(&p, &ctx);
        let mut out = [0u8; 8];
        assert_eq!(map.lookup(&0u32.to_le_bytes(), &mut out), 0);
        test_assert_eq!(u64::from_le_bytes(out), 2, "bpf: counter prog increments to 2");
        test_assert_eq!(r1, 0, "bpf: counter prog r0==0");
        test_assert_eq!(r2, 0, "bpf: counter prog r0==0 (2nd run)");
    }

    // Helper write path: update via the program (value from stack).
    {
        let map = BpfMap::create(U::BPF_MAP_TYPE_HASH, 8, 8, 4, b"hset").expect("hset map");
        let fd = crate::bpf::test_install_map_fd(map.clone()).expect("fd");
        let insns: Vec<Insn> = vec![
            i(U::BPF_LDX | U::BPF_DW | 0x60, 6, 1, 8, 0), // r6 = ctx[8..16]
            i(U::BPF_STX | U::BPF_DW | 0x60, 10, 6, -8, 0), // key at [r10-8]
            i(U::BPF_ST | U::BPF_DW | 0x60, 10, 0, -16, 0x1234), // value at [r10-16]
            i(U::BPF_ST | U::BPF_DW | 0x60, 10, 0, -24, 0),
            i(U::BPF_LD_IMM64_RAW, 1, U::BPF_PSEUDO_MAP_FD, 0, 0),
            i(0, 0, 0, 0, 0),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 3, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 3, 0, 0, -16),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 4, 0, 0, 0), // BPF_ANY
            i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_UPDATE_ELEM as i32),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0), // r0 = helper ret
        ];
        let mut prog_insns = enc(&insns);
        patch_map_fd(&mut prog_insns, fd as i32);
        let mut p = crate::bpf::test_make_prog(prog_insns).expect("slot");
        let pid = p.id;
        match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            Ok(()) => {}
            Err(e) => {
                crate::bpf::test_free_prog_slot(pid);
                panic!("update prog should verify: {} ({})", e.msg, e.errno);
            }
        }
        let _ = &p;
        crate::bpf::test_free_prog_slot(pid);
        let mut ctx = [0u8; 8 + 8 * crate::trace::TRACE_ARGS];
        ctx[8..16].copy_from_slice(&0xdead_beefu64.to_le_bytes());
        let r = interp::run(&p, &ctx);
        test_assert_eq!(r, 0, "bpf: update helper returns 0");
        let mut out = [0u8; 8];
        assert_eq!(
            map.lookup(&0xdead_beefu64.to_le_bytes(), &mut out),
            0,
            "bpf: helper-inserted key found"
        );
        test_assert_eq!(u64::from_le_bytes(out), 0x1234, "bpf: helper-inserted value");
    }

    // ==================== tracepoint end-to-end ====================
    {
        // Layout parse pins (kmem:kmalloc's format rows).
        let layout = crate::bpf::tp::TpLayout::parse(crate::trace::EVENT_KMALLOC.fields);
        test_assert_eq!(layout.ctx_size, 52, "bpf: kmalloc ctx size 52");
        test_assert_eq!(layout.n, 6, "bpf: kmalloc layout rows 6");
        test_assert_eq!(layout.rows[0].off, 8, "bpf: call_site at 8");
        test_assert_eq!(layout.rows[2].off, 24, "bpf: bytes_req at 24");
        test_assert_eq!(layout.rows[5].size, 4, "bpf: node is 4 bytes");

        // Attach the counter prog to kmem:kmalloc, fire one event, see
        // the counter move, detach.
        let map = BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 1, b"tpc").expect("tp map");
        map.update(&0u32.to_le_bytes(), &0u64.to_le_bytes(), U::BPF_ANY);
        let fd = crate::bpf::test_install_map_fd(map.clone()).expect("fd");
        let mut insns = counter_prog();
        patch_map_fd_test(&mut insns, fd as i32);
        let mut insns = enc(&insns);
        let mut p = crate::bpf::test_make_prog(insns).expect("slot");
        let pid = p.id;
        if let Err(e) = verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            crate::bpf::test_free_prog_slot(pid);
            close_test_fd(fd as i32);
            panic!("tp prog should verify: {} ({})", e.msg, e.errno);
        }
        close_test_fd(fd as i32);
        crate::bpf::test_free_prog_slot(pid);

        let ev = &crate::trace::EVENT_KMALLOC;
        let was_armed = ev.armed();
        ev.enabled.store(true, core::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            crate::bpf::tp::tp_attach(ev.id as u32, alloc::sync::Arc::new(p)),
            0,
            "bpf: tp attach ok"
        );
        crate::trace::trace_kmalloc(0x1000, 0x2000, 64, 64, 0xcc0, -1, false);
        crate::bpf::tp::tp_detach(ev.id as u32);
        if !was_armed {
            ev.enabled.store(false, core::sync::atomic::Ordering::Relaxed);
        }
        let mut out = [0u8; 8];
        assert_eq!(map.lookup(&0u32.to_le_bytes(), &mut out), 0);
        test_assert_eq!(u64::from_le_bytes(out), 1, "bpf: tracepoint fire increments counter");
    }

    // ==================== perf_event array maps (Phase 2) ====================
    perf_array_tests();

    // ==================== kprobe program type (Phase 2 Part B) ====================
    kprobe_tests();
}

/// BPF_MAP_TYPE_PERF_EVENT_ARRAY contracts, the bpf_perf_event_output
/// helper (verifier + runtime), the pin lifecycle, and the drop
/// accounting — end-to-end against a kernel-built ring.
fn perf_array_tests() {
    // ---- create contracts (reference perf_event_array_map_alloc_check
    // shape: key AND value exactly 4, per-CPU table only) ----
    test_assert_eq!(
        BpfMap::create(U::BPF_MAP_TYPE_PERF_EVENT_ARRAY, 8, 4, 2, b"p")
            .err()
            .map(|e| -e),
        Some(errno::EINVAL as i32),
        "bpf: perf array key_size!=4 EINVAL"
    );
    test_assert_eq!(
        BpfMap::create(U::BPF_MAP_TYPE_PERF_EVENT_ARRAY, 4, 8, 2, b"p")
            .err()
            .map(|e| -e),
        Some(errno::EINVAL as i32),
        "bpf: perf array value_size!=4 EINVAL"
    );
    test_assert_eq!(
        BpfMap::create(
            U::BPF_MAP_TYPE_PERF_EVENT_ARRAY,
            4,
            4,
            crate::config::MAX_CPUS as u32 + 1,
            b"p"
        )
        .err()
        .map(|e| -e),
        Some(errno::E2BIG as i32),
        "bpf: perf array max_entries>cpus E2BIG"
    );

    let pa = BpfMap::create(U::BPF_MAP_TYPE_PERF_EVENT_ARRAY, 4, 4, 2, b"pa")
        .expect("perf array create");
    // lookup → ENOENT (pointer-array: no user-visible value), delete →
    // EINVAL (array semantics), OOB update → E2BIG, non-perf fd → EINVAL.
    let mut pvbuf = [0u8; 4];
    test_assert_eq!(
        pa.lookup(&0u32.to_le_bytes(), &mut pvbuf),
        -(errno::ENOENT as i32),
        "bpf: perf array lookup ENOENT"
    );
    test_assert_eq!(
        pa.delete(&0u32.to_le_bytes()),
        -(errno::EINVAL as i32),
        "bpf: perf array delete EINVAL"
    );
    test_assert_eq!(
        pa.update(&9u32.to_le_bytes(), &[1, 2, 3, 4], U::BPF_ANY),
        -(errno::E2BIG as i32),
        "bpf: perf array OOB update E2BIG"
    );
    test_assert_eq!(
        pa.update(&0u32.to_le_bytes(), &0xffffffffu32.to_le_bytes(), U::BPF_ANY),
        -(errno::EINVAL as i32),
        "bpf: perf array update non-perf fd EINVAL"
    );
    let mut nk = [0u8; 4];
    test_assert_eq!(
        pa.get_next_key(Some(&1u32.to_le_bytes()), &mut nk),
        0,
        "bpf: perf array next-key"
    );
    test_assert_eq!(nk, 0u32.to_le_bytes(), "bpf: perf array next-key wraps");

    // ---- a real event + ring through the test bridge ----
    let evptr = crate::perf::test_make_event_with_ring(2); // 8 KiB data
    assert!(evptr != 0, "perf test event");
    crate::perf::test_pin(evptr);
    test_assert_eq!(
        pa.test_set_perf_event(0, evptr),
        0,
        "bpf: perf array slot install"
    );

    // ---- verifier: accept the perf-output program (tracepoint type;
    // data = the unoffset ctx pointer, size const 52) ----
    let out_prog = perf_output_prog();
    {
        let mfd = crate::bpf::test_install_map_fd(pa.clone()).expect("pa fd");
        let mut insns = enc(&out_prog);
        patch_map_fd(&mut insns, mfd as i32);
        let mut p = crate::bpf::test_make_prog(insns).expect("slot");
        let pid = p.id;
        match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            Ok(()) => {}
            Err(e) => {
                crate::bpf::test_free_prog_slot(pid);
                close_test_fd(mfd as i32);
                panic!("perf-output prog should verify: {} ({})", e.msg, e.errno);
            }
        }
        crate::bpf::test_free_prog_slot(pid);
        close_test_fd(mfd as i32);
    }

    // ---- runtime: one fire lands one record with the ctx payload ----
    {
        let mfd = crate::bpf::test_install_map_fd(pa.clone()).expect("pa fd2");
        let mut insns = enc(&out_prog);
        patch_map_fd(&mut insns, mfd as i32);
        let mut p = crate::bpf::test_make_prog(insns).expect("slot2");
        let pid = p.id;
        match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            Ok(()) => {}
            Err(e) => panic!("re-verify: {} ({})", e.msg, e.errno),
        }
        crate::bpf::test_free_prog_slot(pid);
        close_test_fd(mfd as i32);

        let mut ctx = [0u8; 52];
        for (i, b) in ctx.iter_mut().enumerate() {
            *b = (i as u8) ^ 0x5a;
        }
        let maps = [pa.clone()];
        let r = interp::run_with_maps(&p, &ctx, &maps);
        test_assert_eq!(r, 0, "bpf: perf-output helper returns 0");

        // Parse the ring: header(8) + u32 raw size + payload.
        let mut snap = [0u8; 512];
        let n = crate::perf::test_ring_snapshot(evptr, &mut snap);
        assert!(n >= 8 + 4 + 52, "ring snapshot short: {}", n);
        let rectype = u32::from_le_bytes([snap[0], snap[1], snap[2], snap[3]]);
        let recsize = u16::from_le_bytes([snap[6], snap[7]]) as usize;
        let rawsz = u32::from_le_bytes([snap[8], snap[9], snap[10], snap[11]]) as usize;
        test_assert_eq!(rectype, 9, "bpf: output record is PERF_RECORD_SAMPLE");
        test_assert_eq!(rawsz, 52, "bpf: output raw size == ctx size");
        // Record = header + u32 size + payload, body padded to 8
        // (4 + 52 = 56 is already 8-aligned → 64).
        test_assert_eq!(recsize, 8 + ((4 + 52 + 7) & !7), "bpf: record size padded");
        test_assert_eq!(&snap[12..12 + 52], &ctx[..], "bpf: output payload == ctx");
    }

    // ---- verifier scoping: elem ops on a perf array, and the output
    // helper against a NON-perf-array map, both rejected ----
    {
        // lookup on the perf array → EINVAL (map-func compat).
        let mfd = crate::bpf::test_install_map_fd(pa.clone()).expect("pa fd3");
        let insns: Vec<Insn> = vec![
            i(U::BPF_LD_IMM64_RAW, 1, U::BPF_PSEUDO_MAP_FD, 0, 0),
            i(0, 0, 0, 0, 0),
            i(U::BPF_ST | U::BPF_DW | 0x60, 10, 0, -8, 0),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8),
            i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_LOOKUP_ELEM as i32),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ];
        let (r, msg) = verify_with_map(&insns, mfd as i32);
        test_assert_eq!(r, errno::EINVAL as i32, "bpf: lookup on perf array EINVAL");
        assert!(msg.contains("perf_event_array"), "msg: {}", msg);
        close_test_fd(mfd as i32);
    }
    {
        // perf_event_output against a plain ARRAY map → EINVAL.
        let arrfd = crate::bpf::test_install_map_fd(
            BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 1, b"arr").expect("arr"),
        )
        .expect("arr fd");
        let mut insns = enc(&perf_output_prog());
        patch_map_fd(&mut insns, arrfd as i32);
        let mut p = crate::bpf::test_make_prog(insns).expect("slot arr");
        let pid = p.id;
        let r = match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            Ok(()) => {
                crate::bpf::test_free_prog_slot(pid);
                0
            }
            Err(e) => {
                let msg_ok = e.msg.contains("perf_event_array");
                crate::bpf::test_free_prog_slot(pid);
                if msg_ok {
                    -e.errno
                } else {
                    panic!("wrong reject: {}", e.msg)
                }
            }
        };
        test_assert_eq!(r, errno::EINVAL as i32, "bpf: perf-output on array map EINVAL");
        close_test_fd(arrfd as i32);
    }

    // ---- drop accounting: a 1-page ring over-filled by 200 outputs;
    // every record that does not fit lands on the event's LOST
    // counter (reference perf_output overflow semantics) ----
    {
        let ev2 = crate::perf::test_make_event_with_ring(1); // 4 KiB data
        assert!(ev2 != 0, "perf test event 2");
        crate::perf::test_pin(ev2);
        let pa2 = BpfMap::create(U::BPF_MAP_TYPE_PERF_EVENT_ARRAY, 4, 4, 1, b"pa2")
            .expect("pa2");
        test_assert_eq!(pa2.test_set_perf_event(0, ev2), 0, "slot2");

        let mfd = crate::bpf::test_install_map_fd(pa2.clone()).expect("pa2 fd");
        let mut insns = enc(&out_prog);
        patch_map_fd(&mut insns, mfd as i32);
        let mut p = crate::bpf::test_make_prog(insns).expect("slot pa2");
        let pid = p.id;
        match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
            Ok(()) => {}
            Err(e) => panic!("pa2 verify: {} ({})", e.msg, e.errno),
        }
        crate::bpf::test_free_prog_slot(pid);
        close_test_fd(mfd as i32);

        let maps = [pa2.clone()];
        let ctx = [0u8; 52];
        for _ in 0..200 {
            let r = interp::run_with_maps(&p, &ctx, &maps);
            assert_eq!(r, 0);
        }
        // Record = 8 + 4 + 52 padded = 64 bytes; 4096/64 = 64 fit
        // (the +8 slack guard trims the last one → 63 land, 137 drop).
        let lost = crate::perf::test_lost(ev2);
        test_assert_eq!(lost, 137, "bpf: perf-array drop counter exact");

        // Unpin (slot clear) then tear the event down — the deferred
        // close lifecycle exercised from both directions.
        test_assert_eq!(pa2.test_set_perf_event(0, 0), 0, "slot clear");
        crate::perf::test_teardown_event(ev2);
    }

    // Unpin the first event's slot, then tear it down.
    test_assert_eq!(pa.test_set_perf_event(0, 0), 0, "slot clear 1");
    crate::perf::test_teardown_event(evptr);
}

/// The perf-output program: r6=ctx; r1=map; r2=0 (explicit cpu index 0 —
/// the event is installed at slot 0 only, and F_CURRENT_CPU would index
/// by the *running* cpu, making the test pass only when the suite task
/// happens to run on cpu 0); r3=ctx (data); r4=52; call
/// perf_event_output; r0=0; exit.
fn perf_output_prog() -> Vec<Insn> {
    vec![
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 6, 1, 0, 0), // save ctx
        i(U::BPF_LD_IMM64_RAW, 1, U::BPF_PSEUDO_MAP_FD, 0, 0),
        i(0, 0, 0, 0, 0),
        i(U::BPF_ALU | U::BPF_MOV | U::BPF_K, 2, 0, 0, 0), // flags: cpu index 0
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 3, 6, 0, 0), // data = ctx
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 4, 0, 0, 52),
        i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_PERF_EVENT_OUTPUT as i32),
        i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ]
}

/// verify_with_map: verify `insns` against the tracepoint ctx extent
/// with `fd` patched into pseudo-map LDDWs; returns (errno, msg).
fn verify_with_map(insns: &[Insn], fd: i32) -> (i32, alloc::string::String) {
    let mut insns = enc(insns);
    patch_map_fd(&mut insns, fd);
    let mut p = match crate::bpf::test_make_prog(insns) {
        Ok(p) => p,
        Err(e) => return (-e, alloc::string::String::from("decode")),
    };
    let id = p.id;
    let r = match verify::verify(&mut p, 8 + 8 * crate::trace::TRACE_ARGS) {
        Ok(()) => 0,
        Err(e) => {
            let msg = e.msg.clone();
            crate::bpf::test_free_prog_slot(id);
            return (-e.errno, msg);
        }
    };
    crate::bpf::test_free_prog_slot(id);
    (r, alloc::string::String::new())
}

fn patch_map_fd_test(insns: &mut [Insn], fd: i32) {
    let mut n = 0;
    while n + 1 < insns.len() {
        if insns[n].code == U::BPF_LD_IMM64_RAW && insns[n].src == U::BPF_PSEUDO_MAP_FD {
            insns[n + 1].imm = fd;
        }
        n += 1;
    }
}

/// BPF_PROG_TYPE_KPROBE (Phase 2 Part B): ctx-layout pins, the
/// dispatch-interface fire path end-to-end (arg capture into maps),
/// the ret-probe blob contract, verifier ctx-extent scoping, and the
/// attach/detach lifecycle.
fn kprobe_tests() {
    use crate::bpf::kprobe as kp;

    // ---- ctx layout pins: the table against the trap frame the
    // architecture saves ----
    #[cfg(feature = "x86_64")]
    {
        type R = crate::arch::pt_regs::PtRegs;
        let arg_off = [
            core::mem::offset_of!(R, rdi),
            core::mem::offset_of!(R, rsi),
            core::mem::offset_of!(R, rdx),
            core::mem::offset_of!(R, rcx),
            core::mem::offset_of!(R, r8),
            core::mem::offset_of!(R, r9),
        ];
        test_assert_eq!(
            kp::layout::CTX_SIZE,
            core::mem::size_of::<R>(),
            "bpf: kprobe ctx is the trap frame (x86_64)"
        );
        test_assert_eq!(
            kp::layout::ARG_OFF,
            arg_off,
            "bpf: kprobe args at rdi, rsi, rdx, rcx, r8, r9 (x86_64)"
        );
        test_assert_eq!(
            kp::layout::PC_OFF,
            core::mem::offset_of!(R, rip),
            "bpf: kprobe pc at rip (x86_64)"
        );
        test_assert_eq!(
            kp::layout::RET_OFF,
            core::mem::offset_of!(R, rax),
            "bpf: kprobe ret at rax (x86_64)"
        );
    }
    #[cfg(feature = "riscv64")]
    {
        type R = crate::arch::pt_regs::PtRegs;
        let arg_off = [
            core::mem::offset_of!(R, a0),
            core::mem::offset_of!(R, a1),
            core::mem::offset_of!(R, a2),
            core::mem::offset_of!(R, a3),
            core::mem::offset_of!(R, a4),
            core::mem::offset_of!(R, a5),
        ];
        test_assert_eq!(
            kp::layout::CTX_SIZE,
            core::mem::size_of::<R>(),
            "bpf: kprobe ctx is the trap frame (riscv64)"
        );
        test_assert_eq!(
            kp::layout::ARG_OFF,
            arg_off,
            "bpf: kprobe args at a0..a5 (riscv64)"
        );
        test_assert_eq!(
            kp::layout::PC_OFF,
            core::mem::offset_of!(R, epc),
            "bpf: kprobe pc at epc (riscv64)"
        );
    }
    #[cfg(feature = "aarch64")]
    {
        type R = crate::arch::pt_regs::PtRegs;
        let arg_off = [
            core::mem::offset_of!(R, regs),
            core::mem::offset_of!(R, regs) + 8,
            core::mem::offset_of!(R, regs) + 16,
            core::mem::offset_of!(R, regs) + 24,
            core::mem::offset_of!(R, regs) + 32,
            core::mem::offset_of!(R, regs) + 40,
        ];
        test_assert_eq!(
            kp::layout::CTX_SIZE,
            core::mem::size_of::<R>(),
            "bpf: kprobe ctx is the trap frame (aarch64)"
        );
        test_assert_eq!(
            kp::layout::ARG_OFF,
            arg_off,
            "bpf: kprobe args at x0..x5 (aarch64)"
        );
        test_assert_eq!(
            kp::layout::PC_OFF,
            core::mem::offset_of!(R, pc),
            "bpf: kprobe pc at pc (aarch64)"
        );
        test_assert_eq!(
            kp::layout::RET_OFF,
            core::mem::offset_of!(R, regs),
            "bpf: kprobe ret at x0 (aarch64)"
        );
    }

    // ---- site table ----
    let site = kp::site_by_name("rux:uname").expect("uname site declared");
    let pc = kp::site_pc(site);
    test_assert!(pc != 0, "bpf: kprobe site pc nonzero");

    // ---- verifier: an arg0 read verifies at the kprobe ctx extent;
    // reads beyond it are rejected ----
    let read_arg0: Vec<Insn> = vec![
        i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 1, kp::layout::ARG_OFF[0] as i16, 0),
        i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
    ];
    {
        let mut p = crate::bpf::test_make_prog_typed(enc(&read_arg0), U::BPF_PROG_TYPE_KPROBE)
            .expect("slot");
        let id = p.id;
        match verify::verify(&mut p, kp::layout::CTX_SIZE) {
            Ok(()) => {}
            Err(e) => {
                crate::bpf::test_free_prog_slot(id);
                panic!("kprobe arg0 read should verify: {} ({})", e.msg, e.errno);
            }
        }
        crate::bpf::test_free_prog_slot(id);
    }
    {
        // Load one byte past the pt_regs extent → EACCES.
        let oob: Vec<Insn> = vec![
            i(U::BPF_LDX | U::BPF_DW | 0x60, 0, 1, kp::layout::CTX_SIZE as i16, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ];
        let mut p = crate::bpf::test_make_prog_typed(enc(&oob), U::BPF_PROG_TYPE_KPROBE)
            .expect("slot");
        let id = p.id;
        let r = match verify::verify(&mut p, kp::layout::CTX_SIZE) {
            Ok(()) => {
                crate::bpf::test_free_prog_slot(id);
                0
            }
            Err(e) => {
                let ok = e.msg.contains("ctx");
                crate::bpf::test_free_prog_slot(id);
                if ok {
                    -e.errno
                } else {
                    panic!("wrong reject: {}", e.msg)
                }
            }
        };
        test_assert_eq!(r, errno::EACCES as i32, "bpf: kprobe ctx OOB EACCES");
    }

    // ---- end-to-end: attach the arg0 counter prog, fire_static N
    // times, maps capture ----
    {
        let lv = BpfMap::create(U::BPF_MAP_TYPE_HASH, 4, 8, 4, b"klv").expect("klv");
        let cnt = BpfMap::create(U::BPF_MAP_TYPE_ARRAY, 4, 8, 2, b"kcnt").expect("kcnt");
        cnt.update(&0u32.to_le_bytes(), &0u64.to_le_bytes(), U::BPF_ANY);
        cnt.update(&1u32.to_le_bytes(), &0u64.to_le_bytes(), U::BPF_ANY);
        let lvfd = crate::bpf::test_install_map_fd(lv.clone()).expect("lv fd");
        let cntfd = crate::bpf::test_install_map_fd(cnt.clone()).expect("cnt fd");

        // The loader's capture program (arg0 → lastval + parity cell).
        let arg0_off: i16 = kp::layout::ARG_OFF[0] as i16;
        let mut prog: Vec<Insn> = Vec::new();
        prog.push(i(U::BPF_LDX | U::BPF_DW | 0x60, 6, 1, arg0_off, 0));
        prog.push(i(U::BPF_ST | U::BPF_W | 0x60, 10, 0, -8, 0)); // key 0
        prog.extend_from_slice(&imm64(1, U::BPF_PSEUDO_MAP_FD, 0, 0)); // lastval
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0));
        prog.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8));
        prog.push(i(U::BPF_STX | U::BPF_DW | 0x60, 10, 6, -16, 0)); // value
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 3, 10, 0, 0));
        prog.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 3, 0, 0, -16));
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 4, 0, 0, 0));
        prog.push(i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_UPDATE_ELEM as i32));
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 8, 6, 0, 0)); // r8 = r6
        prog.push(i(U::BPF_ALU64 | U::BPF_AND | U::BPF_K, 8, 0, 0, 1)); // r8 &= 1
        prog.push(i(U::BPF_STX | U::BPF_W | 0x60, 10, 8, -24, 0)); // key
        prog.extend_from_slice(&imm64(1, U::BPF_PSEUDO_MAP_FD, 0, 0)); // count
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0));
        prog.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -24));
        prog.push(i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_LOOKUP_ELEM as i32));
        prog.push(i(U::BPF_JMP | U::BPF_JEQ | U::BPF_K, 0, 0, 4, 0)); // null → exit
        prog.push(i(U::BPF_LDX | U::BPF_DW | 0x60, 1, 0, 0, 0));
        prog.push(i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 1, 0, 0, 1));
        prog.push(i(U::BPF_STX | U::BPF_DW | 0x60, 0, 1, 0, 0));
        prog.push(i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0));
        prog.push(i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0));

        let mut insns = enc(&prog);
        // Patch the two pseudo-map LDDWs: first → lastval fd, second →
        // count fd (patch_map_fd patches ALL pairs with one fd — do it
        // manually in order).
        let mut n = 0;
        let mut which = 0;
        while n + 1 < insns.len() {
            if insns[n].code == U::BPF_LD_IMM64_RAW && insns[n].src == U::BPF_PSEUDO_MAP_FD {
                insns[n + 1].imm = if which == 0 { lvfd as i32 } else { cntfd as i32 };
                which += 1;
            }
            n += 1;
        }
        let mut p = crate::bpf::test_make_prog_typed(insns, U::BPF_PROG_TYPE_KPROBE)
            .expect("slot kprobe");
        let pid = p.id;
        match verify::verify(&mut p, kp::layout::CTX_SIZE) {
            Ok(()) => {}
            Err(e) => panic!("capture prog verify: {} ({})", e.msg, e.errno),
        }
        close_test_fd(lvfd as i32);
        close_test_fd(cntfd as i32);
        crate::bpf::test_free_prog_slot(pid);

        assert_eq!(kp::kp_attach(site, alloc::sync::Arc::new(p)), 0, "kp attach");
        assert!(kp::test_armed(site) == false, "not armed yet");
        kp::kp_set_armed(site, true);
        assert!(kp::test_armed(site), "armed");

        // Three fires: arg0 values with both parities.
        kp::fire_static("rux:uname", &[0xdead_beefu64]);
        kp::fire_static("rux:uname", &[2u64]);
        kp::fire_static("rux:uname", &[3u64]);
        // Detached → no more captures.
        kp::kp_set_armed(site, false);
        kp::kp_detach(site);
        kp::fire_static("rux:uname", &[99u64]);

        let mut out = [0u8; 8];
        assert_eq!(lv.lookup(&0u32.to_le_bytes(), &mut out), 0);
        test_assert_eq!(
            u64::from_le_bytes(out),
            3u64,
            "bpf: kprobe lastval captured arg0"
        );
        assert_eq!(cnt.lookup(&0u32.to_le_bytes(), &mut out), 0);
        let c0 = u64::from_le_bytes(out);
        assert_eq!(cnt.lookup(&1u32.to_le_bytes(), &mut out), 0);
        let c1 = u64::from_le_bytes(out);
        test_assert_eq!(
            c0,
            1,
            alloc::format!("bpf: kprobe parity cell 0 (arg0=2) got {}", c0).as_str()
        );
        test_assert_eq!(
            c1,
            2,
            alloc::format!("bpf: kprobe parity cell 1 (0xdeadbeef, 3) got {}", c1).as_str()
        );

    }

    // ---- a static fire with two arguments: the program reads them at
    // their registers and the site's pc at the frame's pc ----
    {
        let arg_off: [i16; 2] = [kp::layout::ARG_OFF[0] as i16, kp::layout::ARG_OFF[1] as i16];
        let pc_off: i16 = kp::layout::PC_OFF as i16;
        let lv = BpfMap::create(U::BPF_MAP_TYPE_HASH, 4, 8, 4, b"kpctx").expect("kpctx");
        let fd = crate::bpf::test_install_map_fd(lv.clone()).expect("kpctx fd");
        // r6 = ctx[pc] ^ ctx[arg0] ^ ctx[arg1] ^ 1, under key 0: every
        // read must land on its own field for the value to come out.
        let prog: Vec<Insn> = vec![
            i(U::BPF_LDX | U::BPF_DW | 0x60, 6, 1, pc_off, 0),
            i(U::BPF_LDX | U::BPF_DW | 0x60, 7, 1, arg_off[0], 0),
            i(U::BPF_ALU64 | U::BPF_XOR | U::BPF_X, 6, 7, 0, 0),
            i(U::BPF_LDX | U::BPF_DW | 0x60, 7, 1, arg_off[1], 0),
            i(U::BPF_ALU64 | U::BPF_XOR | U::BPF_X, 6, 7, 0, 0),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 7, 0, 0, 1),
            i(U::BPF_ALU64 | U::BPF_XOR | U::BPF_X, 6, 7, 0, 0),
            i(U::BPF_ST | U::BPF_W | 0x60, 10, 0, -8, 0),
        ];
        let mut prog = prog;
        prog.extend_from_slice(&imm64(1, U::BPF_PSEUDO_MAP_FD, 0, 0));
        prog.extend(vec![
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8),
            i(U::BPF_STX | U::BPF_DW | 0x60, 10, 6, -16, 0),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 3, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 3, 0, 0, -16),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 4, 0, 0, 0),
            i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_UPDATE_ELEM as i32),
            i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
            i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
        ]);
        let mut insns = enc(&prog);
        patch_map_fd(&mut insns, fd as i32);
        let mut p = crate::bpf::test_make_prog_typed(insns, U::BPF_PROG_TYPE_KPROBE)
            .expect("slot kpctx");
        let pid = p.id;
        match verify::verify(&mut p, kp::layout::CTX_SIZE) {
            Ok(()) => {}
            Err(e) => panic!("kpctx prog verify: {} ({})", e.msg, e.errno),
        }
        close_test_fd(fd as i32);
        crate::bpf::test_free_prog_slot(pid);

        assert_eq!(kp::kp_attach(site, alloc::sync::Arc::new(p)), 0, "kp attach kpctx");
        kp::kp_set_armed(site, true);
        kp::fire_static("rux:uname", &[0x1234u64, 0x5678u64]);
        kp::kp_set_armed(site, false);
        kp::kp_detach(site);

        let mut out = [0u8; 8];
        assert_eq!(lv.lookup(&0u32.to_le_bytes(), &mut out), 0);
        test_assert_eq!(
            u64::from_le_bytes(out),
            pc ^ 0x1234 ^ 0x5678 ^ 1,
            "bpf: kprobe static fire carries its arguments and the site pc"
        );
    }

    // ---- ret-probe blob contract: retval at the arch's return
    // register offset ----
    {
        let ret_off: i16 = kp::layout::RET_OFF as i16;
        let prog: Vec<Insn> = vec![
            i(U::BPF_LDX | U::BPF_DW | 0x60, 6, 1, ret_off, 0), // r6 = retval
            i(U::BPF_ST | U::BPF_W | 0x60, 10, 0, -8, 0),
        ];
        let mut prog: Vec<Insn> = {
            let mut v = prog;
            v.extend_from_slice(&imm64(1, U::BPF_PSEUDO_MAP_FD, 0, 0)); // lastval map
            v.extend(vec![
                i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 2, 10, 0, 0),
            i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 2, 0, 0, -8),
                i(U::BPF_STX | U::BPF_DW | 0x60, 10, 6, -16, 0),
                i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_X, 3, 10, 0, 0),
                i(U::BPF_ALU64 | U::BPF_ADD | U::BPF_K, 3, 0, 0, -16),
                i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 4, 0, 0, 0),
                i(U::BPF_JMP | U::BPF_CALL, 0, 0, 0, U::BPF_FUNC_MAP_UPDATE_ELEM as i32),
                i(U::BPF_ALU64 | U::BPF_MOV | U::BPF_K, 0, 0, 0, 0),
                i(U::BPF_JMP | U::BPF_EXIT, 0, 0, 0, 0),
            ]);
            v
        };
        let lv = BpfMap::create(U::BPF_MAP_TYPE_HASH, 4, 8, 4, b"retlv").expect("retlv");
        let fd = crate::bpf::test_install_map_fd(lv.clone()).expect("retlv fd");
        let mut insns = enc(&prog);
        patch_map_fd(&mut insns, fd as i32);
        let mut p = crate::bpf::test_make_prog_typed(insns, U::BPF_PROG_TYPE_KPROBE)
            .expect("slot ret");
        let pid = p.id;
        match verify::verify(&mut p, kp::layout::CTX_SIZE) {
            Ok(()) => {}
            Err(e) => panic!("ret prog verify: {} ({})", e.msg, e.errno),
        }
        close_test_fd(fd as i32);
        crate::bpf::test_free_prog_slot(pid);

        assert_eq!(kp::kp_attach(site, alloc::sync::Arc::new(p)), 0, "kp attach ret");
        kp::kp_set_armed(site, true);
        // The blob the ret trampoline will hand over: retval in the
        // return register.
        let mut blob = [0u8; kp::layout::CTX_SIZE];
        blob[kp::layout::RET_OFF..kp::layout::RET_OFF + 8]
            .copy_from_slice(&0x1234_5678_9abc_def0u64.to_le_bytes());
        kp::test_fire_blob(site, &blob);
        kp::kp_set_armed(site, false);
        kp::kp_detach(site);

        let mut out = [0u8; 8];
        assert_eq!(lv.lookup(&0u32.to_le_bytes(), &mut out), 0);
        test_assert_eq!(
            u64::from_le_bytes(out),
            0x1234_5678_9abc_def0,
            "bpf: kprobe ret blob retval captured"
        );
    }
}
