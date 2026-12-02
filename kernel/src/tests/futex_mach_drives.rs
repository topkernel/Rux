//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Futex machinery drives (tests/futex_mach_drives.rs).
//!
//! sync/futex.rs sat at 7%: the suite's futex rows run REAL sys_futex
//! calls from userspace (queue/wake/requeue happy paths) but the pure
//! machinery — op→flags decode, the FUTEX_WAKE_OP encoded-op matrix,
//! the timeout parser's headless arms and do_futex's op-dispatcher
//! error arms — only ran where a userspace row happened to hit it.
//! Everything here is headless-safe: pure functions over synthetic
//! inputs, and do_futex arms that answer errno before touching any
//! queue (unmapped uaddrs → EFAULT, bad ops → ENOSYS).

use crate::sync::futex::{
    do_futex, futex_parse_timeout_ns, futex_to_flags, futex_wake_op_decode, FutexKey,
    FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK, FUTEX_CMP_REQUEUE, FUTEX_OP_ADD, FUTEX_OP_ANDN,
    FUTEX_OP_CMP_EQ, FUTEX_OP_CMP_GE, FUTEX_OP_OPARG_SHIFT, FUTEX_OP_OR,
    FUTEX_OP_SET, FUTEX_OP_XOR, FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE, FUTEX_WAIT,
    FUTEX_WAIT_BITSET, FUTEX_WAKE, FUTEX_WAKE_BITSET, FUTEX_WAKE_OP, FLAGS_CLOCKRT,
    FLAGS_SHARED,
};

pub fn test_futex_mach_drives() {
    crate::tests::test_group_start("futex: machinery drives");

    // ---- op → flags decode (the full private/shared × CLOCKRT matrix) ---
    let f = futex_to_flags(FUTEX_WAIT as u32); // PRIVATE_FLAG is 128; bare WAIT lacks it
    // PRIVATE_FLAG is 128; WAIT=0 lacks it → SHARED)
    crate::test_assert!(f == FLAGS_SHARED, "futfl: bare WAIT decodes shared");
    let f = futex_to_flags((FUTEX_WAIT | FUTEX_PRIVATE_FLAG) as u32);
    crate::test_assert!(f == 0, "futfl: private WAIT decodes no shared");
    let f = futex_to_flags((FUTEX_WAIT_BITSET | FUTEX_CLOCK_REALTIME) as u32);
    crate::test_assert!(
        f & FLAGS_SHARED != 0 && f & FLAGS_CLOCKRT != 0,
        "futfl: bitset+RT keeps shared and clockrt"
    );
    let f = futex_to_flags((FUTEX_WAKE | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) as u32);
    crate::test_assert!(f == FLAGS_CLOCKRT, "futfl: private+RT only clockrt");
    // The cmd mask strips both flag bits: every cmd byte survives it.
    let raw = (FUTEX_CMP_REQUEUE | FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME) as u32; // i32|i32
    crate::test_assert!(
        (raw & FUTEX_CMD_MASK as u32) == FUTEX_CMP_REQUEUE as u32,
        "futfl: cmd mask strips flag bits"
    );

    // ---- FUTEX_WAKE_OP encoded-op decode matrix -------------------------
    // encode: (op << 28) | (cmp << 24) | (oparg << 12) | cmparg
    let enc = (FUTEX_OP_SET << 28) | (FUTEX_OP_CMP_EQ << 24) | (7 << 12) | 9;
    let (op, oparg, cmp, cmparg) = futex_wake_op_decode(enc).expect("futwop: SET/EQ decodes");
    crate::test_assert!(op == FUTEX_OP_SET && oparg == 7 && cmp == FUTEX_OP_CMP_EQ && cmparg == 9,
        "futwop: SET/EQ fields");
    // every OP class × every CMP class round-trips
    for o in [FUTEX_OP_SET, FUTEX_OP_ADD, FUTEX_OP_OR, FUTEX_OP_ANDN, FUTEX_OP_XOR] {
        for c in 0..=FUTEX_OP_CMP_GE {
            let enc = (o << 28) | (c << 24);
            let (rop, _, rc, _) =
                futex_wake_op_decode(enc).unwrap_or_else(|_| panic!("futwop: op={} cmp={} legal", o, c));
            crate::test_assert!(rop == o && rc == c, "futwop: op/cmp class roundtrip");
        }
    }
    // OPARG_SHIFT turns oparg into 1 << (oparg & 31)
    let enc = (FUTEX_OP_OPARG_SHIFT << 28) | (FUTEX_OP_ADD << 28) | (5 << 12);
    let (_, oparg, _, _) = futex_wake_op_decode(enc).expect("futwop: shift decodes");
    crate::test_assert!(oparg == 1 << 5, "futwop: shift makes 1<<5");
    // negative (sign-extended) plain oparg survives as negative
    let enc = (FUTEX_OP_SET << 28) | (0x0ff_fu32 << 12); // 12-bit -1
    let (_, oparg, _, _) = futex_wake_op_decode(enc).expect("futwop: neg decodes");
    crate::test_assert!(oparg == -1, "futwop: 12-bit sign extension");
    // op=5 and cmp=6 are past the legal classes → ENOSYS
    crate::test_assert!(
        futex_wake_op_decode((5u32 << 28)) == Err(crate::errno::constants::ENOSYS),
        "futwop: op class 5 rejected"
    );
    crate::test_assert!(
        futex_wake_op_decode((6u32 << 24)) == Err(crate::errno::constants::ENOSYS),
        "futwop: cmp class 6 rejected"
    );

    // ---- timeout parser headless arms -----------------------------------
    // NULL → no timeout
    crate::test_assert!(
        matches!(futex_parse_timeout_ns(0, false, false), Ok(None)),
        "futmo: null timeout = no deadline"
    );
    // a kernel-space pointer fails access_ok → EFAULT (headless-safe arm;
    // the user-pointer success paths run through the guest kselftest rows)
    let kptr = &0u64 as *const u64 as u64;
    crate::test_assert!(
        futex_parse_timeout_ns(kptr, false, false) == Err(crate::errno::constants::EFAULT),
        "futmo: kernel pointer answers EFAULT"
    );

    // ---- do_futex op-dispatcher error arms ------------------------------
    // HOLE: a va inside access_ok's user window the init image never
    // maps. NOTE: the word-READ arms (WAIT's compare, REQUEUE's cmpval,
    // WAKE_OP's *uaddr2 op) are NOT pin-able headless — in the kernel-
    // suite boot context get_user walks the boot task's page table where
    // low memory aliases (one boot reads EFAULT, another reads alias
    // RAM); those arms run on the guest kselftest rows. Only the
    // decode/alignment arms are deterministic here.
    const HOLE: usize = 0x1000_0000;
    // bad op classes → ENOSYS before any memory access
    crate::test_assert!(
        do_futex(HOLE, 11, 0, 0, 0, 0, 0) == -crate::errno::constants::ENOSYS as i64,
        "futdo: op 11 ENOSYS"
    );
    crate::test_assert!(
        do_futex(HOLE, -1, 0, 0, 0, 0, 0) == -crate::errno::constants::ENOSYS as i64,
        "futdo: op -1 ENOSYS"
    );
    // Every futex word must be 4-byte aligned (the reference
    // get_futex_key rule) — the dispatcher's top gate rejects ALL ops
    // with EINVAL before any memory access. Deterministic headless arm:
    crate::test_assert!(
        do_futex(HOLE + 1, FUTEX_WAIT, 0, 0, 0, 0, 0) == -crate::errno::constants::EINVAL as i64,
        "futdo: WAIT misaligned EINVAL"
    );
    crate::test_assert!(
        do_futex(HOLE + 2, FUTEX_WAKE, 1, 0, 0, 0, 0) == -crate::errno::constants::EINVAL as i64,
        "futdo: WAKE misaligned EINVAL"
    );
    crate::test_assert!(
        do_futex(HOLE + 1, FUTEX_REQUEUE, 1, 1, HOLE + 4, 0, 0)
            == -crate::errno::constants::EINVAL as i64,
        "futdo: REQUEUE misaligned EINVAL"
    );
    crate::test_assert!(
        do_futex(HOLE + 1, FUTEX_CMP_REQUEUE, 1, 1, HOLE + 4, 0, 0)
            == -crate::errno::constants::EINVAL as i64,
        "futdo: CMP_REQUEUE misaligned EINVAL"
    );
    // WAKE on an aligned unmapped word: the key falls back to (mm, uaddr)
    // (private ops do no page walk) and the bucket walk finds nothing —
    // 0 wakeups, no fault. Deterministic: the walk never touches memory.
    let r = do_futex(HOLE, FUTEX_WAKE, 1, 0, 0, 0, 0);
    crate::test_assert!(r == 0, "futdo: WAKE unmapped answers 0");
    // WAKE_BITSET with bitset 0 → EINVAL before anything else
    let r = do_futex(HOLE, FUTEX_WAKE_BITSET, 1, 0, 0, 0, 0);
    crate::test_assert!(r == -crate::errno::constants::EINVAL as i64, "futdo: WAKE_BITSET bitset0 EINVAL");
    // WAKE_OP's uaddr2 alignment gate (EINVAL before any decode/wake).
    // The unmapped-uaddr2 EFAULT arm is environment-dependent (in the
    // kernel-suite boot context get_user aliases low memory through the
    // identity map) — that arm runs on the guest kselftest rows.
    let r = do_futex(HOLE, FUTEX_WAKE_OP, 1, 1, HOLE + 1, 0, 0);
    crate::test_assert!(r == -crate::errno::constants::EINVAL as i64, "futdo: WAKE_OP uaddr2 misaligned EINVAL");

    // ---- FutexKey identity contract (extends futex_test's FWK set) ------
    // private identity is (mm, uaddr): ignores the phys frame entirely
    let a = FutexKey::new(0x400000, 11, 0);
    let mut b = FutexKey::new(0x400000, 11, 0);
    b.phys = 0xdead_0000;
    crate::test_assert!(a.matches(&b), "futkey: private identity ignores phys");
    // object identity (SHARED-VMA words) matches on phys across uaddrs —
    // the tst_checkpoint protocol (fresh mmap after exec reaches the waiter)
    let mut o1 = FutexKey::new(0x400000, 11, 0x10);
    let mut o2 = FutexKey::new(0x900000, 22, 0x10);
    o1.phys = 0x555001000;
    o1.object = true;
    o2.phys = 0x555001000;
    o2.object = true;
    crate::test_assert!(o1.matches(&o2), "futkey: object identity matches on phys");
    // object vs anon never match, even on the same word
    let anon = FutexKey::new(0x400000, 11, 0);
    crate::test_assert!(!o1.matches(&anon), "futkey: object vs anon differ");
    // anon identity ignores flags: a shared-semantics anon word and a
    // private word on the same (mm, uaddr) match (the musl cleartid
    // interop: shared-semantics waiter vs private waker)
    let s = FutexKey::new(0x400000, 11, 0x10);
    crate::test_assert!(s.matches(&a), "futkey: anon identity ignores op flags");
    // different mm never matches (fork isolation)
    let other_mm = FutexKey::new(0x400000, 43, 0);
    crate::test_assert!(!a.matches(&other_mm), "futkey: other mm differs");
    // different uaddr never matches
    let other_ua = FutexKey::new(0x400004, 11, 0);
    crate::test_assert!(!a.matches(&other_ua), "futkey: other uaddr differs");
}
