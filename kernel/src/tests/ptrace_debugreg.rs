//! The debug registers of a traced task through PTRACE_PEEKUSR and
//! PTRACE_POKEUSR (`u_debugreg` of `struct user`).
//!
//! The two request arms answered EIO past the register set: a tracer could
//! not set a hardware breakpoint, read one back, or read DR6 after a
//! single-step stop (LTP ptrace08, ptrace09 and ptrace10). The arms need a
//! stopped tracee, so the rows are on the two functions both arms end in,
//! over the storage a task starts with. The registers are stored and
//! answered; they are not loaded into the processor.

use super::test_group_start;
use crate::process::ptrace::{get_debugreg, set_debugreg, DebugRegs};

const EINVAL: i64 = -22;
const EIO: i64 = -5;
/// DR6 with no trap latched: the reference's DR6_RESERVED.
const DR6_RESERVED: u64 = 0xffff_0ff0;
/// The first address the processor does not give to user space
/// (TASK_SIZE of the x86_64 layout).
const TASK_SIZE: u64 = 0x0000_7fff_ffff_f000;

fn fresh() -> DebugRegs {
    [const { core::sync::atomic::AtomicU64::new(0) }; 8]
}

/// (register number, value) of DR7 for one enabled breakpoint: the local
/// enable bit of breakpoint 0, then its type and length at bit 16.
fn dr7(kind: u64, len: u64) -> u64 {
    1 | (kind << 16) | (len << 18)
}

pub fn test_ptrace_debugreg() {
    test_group_start("ptrace: the debug registers of a traced task");

    let dr = fresh();
    crate::test_assert!(
        (0..8).all(|n| n == 6 && get_debugreg(&dr, n) == DR6_RESERVED || n != 6 && get_debugreg(&dr, n) == 0),
        "a fresh task: the address registers and DR7 read 0, DR6 its reserved bits",
        &alloc::format!("{:#x}", get_debugreg(&dr, 6))
    );

    // An address register holds what was written, and a breakpoint address
    // in kernel space is refused and leaves the register (LTP ptrace08:
    // the three kernel addresses it tries).
    let mut all = set_debugreg(&dr, 0, 0x1000) == 0 && get_debugreg(&dr, 0) == 0x1000;
    for (n, bad) in [
        (0, 0xffff_8000_0000_0000u64),
        (0, 0xffff_ffff_ffff_ffff),
        (0, 0xffff_c000_0000_0000),
        (1, TASK_SIZE),
        (2, TASK_SIZE + 0x1000),
        (3, u64::MAX),
    ] {
        all &= set_debugreg(&dr, n, bad) == EINVAL;
    }
    all &= get_debugreg(&dr, 0) == 0x1000 && (1..4).all(|n| get_debugreg(&dr, n) == 0);
    all &= set_debugreg(&dr, 3, TASK_SIZE - 8) == 0 && get_debugreg(&dr, 3) == TASK_SIZE - 8;
    crate::test_assert!(
        all,
        "a breakpoint address is a user address: a kernel one is EINVAL and changes nothing",
        &alloc::format!(
            "DR0 {:#x}, DR3 {:#x}",
            get_debugreg(&dr, 0),
            get_debugreg(&dr, 3)
        )
    );

    // DR7 is taken as written (LTP ptrace09 writes 0x30001: breakpoint 0,
    // read and write, one byte) and answered back; its reserved bits are
    // not decoded.
    let dr = fresh();
    let mut all = set_debugreg(&dr, 0, 0x7fff_0000_1000) == 0;
    all &= set_debugreg(&dr, 7, 0x3_0001) == 0 && get_debugreg(&dr, 7) == 0x3_0001;
    all &= set_debugreg(&dr, 7, 0x1_0000_0001) == 0 && get_debugreg(&dr, 7) == 0x1_0000_0001;
    all &= set_debugreg(&dr, 7, 0) == 0 && get_debugreg(&dr, 7) == 0;
    crate::test_assert!(
        all,
        "DR7 holds what was written and answers it back",
        &alloc::format!("DR7 {:#x}", get_debugreg(&dr, 7))
    );

    // What an enabled breakpoint may ask for, and what it may not: a type
    // of 2 is I/O, which the processor does not have; an execute
    // breakpoint is one byte. A refused value leaves DR7 as it was.
    let dr = fresh();
    set_debugreg(&dr, 0, 0x1000);
    let mut all = set_debugreg(&dr, 7, dr7(0, 0)) == 0; // execute
    all &= set_debugreg(&dr, 7, dr7(1, 0)) == 0; // write, one byte
    all &= set_debugreg(&dr, 7, dr7(3, 2)) == 0; // read and write, eight bytes
    all &= set_debugreg(&dr, 7, dr7(3, 3)) == 0; // read and write, four bytes
    all &= set_debugreg(&dr, 7, dr7(1, 1)) == 0; // write, two bytes
    let kept = get_debugreg(&dr, 7);
    all &= set_debugreg(&dr, 7, dr7(2, 0)) == EINVAL;
    all &= set_debugreg(&dr, 7, dr7(0, 1)) == EINVAL;
    all &= get_debugreg(&dr, 7) == kept;
    crate::test_assert!(
        all,
        "an enabled breakpoint takes a type the processor has, and an execute breakpoint is one byte",
        &alloc::format!("DR7 {:#x}", kept)
    );

    // The control bits of a breakpoint are looked at when it is enabled or
    // when its address was written, not before.
    let dr = fresh();
    let mut all = set_debugreg(&dr, 7, dr7(2, 0) & !1) == 0; // disabled, never written
    all &= set_debugreg(&dr, 7, dr7(2, 0)) == EINVAL; // enabled
    let dr = fresh();
    all &= set_debugreg(&dr, 1, 0x2000) == 0;
    all &= set_debugreg(&dr, 7, 2 << (16 + 4)) == EINVAL; // breakpoint 1: written, disabled
    crate::test_assert!(
        all,
        "the control bits of a breakpoint count once it is enabled or its address was written",
        ""
    );

    // DR6: its reserved bits until a tracer writes it, then what was
    // written (a tracer reads it after a single-step stop).
    let dr = fresh();
    let mut all = set_debugreg(&dr, 6, 0) == 0 && get_debugreg(&dr, 6) == 0;
    all &= set_debugreg(&dr, 6, 0xffff_4101) == 0 && get_debugreg(&dr, 6) == 0xffff_4101;
    crate::test_assert!(
        all,
        "DR6 reads its reserved bits until a tracer writes it, then what was written",
        &alloc::format!("DR6 {:#x}", get_debugreg(&dr, 6))
    );

    crate::test_assert!(
        set_debugreg(&dr, 4, 1) == EIO
            && set_debugreg(&dr, 5, 1) == EIO
            && get_debugreg(&dr, 4) == 0
            && get_debugreg(&dr, 5) == 0,
        "there is no DR4 and no DR5: a write is EIO and a read 0",
        ""
    );
}
