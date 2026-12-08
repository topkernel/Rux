//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The result of a ptrace peek request (tests/ptrace_peek.rs): the word goes
//! to the tracer's buffer and the result is 0.
//!
//! Until 2026-12-08 `PTRACE_PEEKTEXT`, `PTRACE_PEEKDATA` and `PTRACE_PEEKUSER`
//! returned the word as the result of the system call. The tracer's libc
//! reads a result in -4095..-1 as -errno, so a word of -1 came back as EPERM
//! and -2 as ENOENT, and a debugger's memory read stopped at the first such
//! word on a traced stack (gdb on the greeter's gnome-shell of Ubuntu 24.04).
//! The reference returns `put_user(word, data)`: 0, or EFAULT for a buffer
//! that cannot be written.
//!
//! The request arms need a stopped tracee and a tracer with a user stack; the
//! harness has neither, so the check is on the function both arms end in. A
//! guest probe holds the real requests: ten words peeked two ways, 12 of 20
//! reads failed before the change.

use alloc::format;
use alloc::vec::Vec;

use super::test_group_start;
use crate::process::ptrace::peek_result;

const EFAULT: i64 = -14;
const EIO: i64 = -5;
/// A user address on every architecture (the second page); nothing is written there.
const BUFFER: u64 = 0x1000;

/// `peek_result` for `word` with a store that answers `store_works`: the
/// result, the word it stored (None when it stored nothing) and whether it
/// named the buffer it was given.
fn peek(word: Option<u64>, data: u64, store_works: bool) -> (i64, Option<u64>, bool) {
    let mut stored = None;
    let mut right_address = true;
    let ret = peek_result(word, data, |at, value| {
        right_address = at == BUFFER as usize;
        stored = Some(value);
        store_works
    });
    (ret, stored, right_address)
}

pub fn test_ptrace_peek() {
    test_group_start("ptrace: a peek request returns 0 and stores the word");

    // Every word, the small negative ones the old result turned into errors
    // among them: the result is 0 and the buffer holds the word.
    let words: [u64; 10] = [
        0,
        1,
        0x7f,
        0x7fff_ffff_ffff_ffff,
        0x8000_0000_0000_0000,
        0xffff_ffff_ffff_f000, // -4096, just outside the -errno range
        0xffff_ffff_ffff_f001, // -4095
        0xffff_ffff_ffff_fffe, // -2: ENOENT before the change
        0xffff_ffff_ffff_ffff, // -1: EPERM before the change
        0xdead_beef_dead_beef,
    ];
    let mut all_zero = true;
    let mut all_stored = true;
    let mut wrong = Vec::new();
    for word in words {
        let (ret, stored, right_address) = peek(Some(word), BUFFER, true);
        all_zero &= ret == 0;
        all_stored &= stored == Some(word) && right_address;
        if ret != 0 || stored != Some(word) {
            wrong.push(format!("{:#x} (result {})", word, ret));
        }
    }
    crate::test_assert!(
        all_zero,
        "the result is 0 for every word, -1, -2 and -4095 included",
        &format!("words with another result: {}", wrong.join(", "))
    );
    crate::test_assert!(
        all_stored,
        "every word is stored as it was read, at the buffer given",
        "a word stored differently or elsewhere"
    );

    // A null buffer: EFAULT, nothing stored. The old code answered with the word.
    let (ret, stored, _) = peek(Some(5), 0, true);
    crate::test_assert!(
        ret == EFAULT && stored.is_none(),
        "a null buffer is EFAULT and nothing is stored",
        &format!("result {}, stored {:?}", ret, stored)
    );

    // A buffer the store cannot write: EFAULT.
    let (ret, _, _) = peek(Some(5), BUFFER, false);
    crate::test_assert!(
        ret == EFAULT,
        "a buffer that cannot be written is EFAULT",
        &format!("result {}", ret)
    );

    // A word that cannot be read: EIO, the store is not tried.
    let (ret, stored, _) = peek(None, BUFFER, true);
    crate::test_assert!(
        ret == EIO && stored.is_none(),
        "a word that cannot be read is EIO",
        &format!("result {}, stored {:?}", ret, stored)
    );
}
