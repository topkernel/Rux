//! The places of the initial stack of an executable
//! (process::exec::InitialStack), as the reference's create_elf_tables
//! lays them out.
//!
//! The vector must sit right above the lists of pointers: the loader
//! finds it by stepping from the entry sp over argc, argv, its
//! terminator, envp and its terminator (dl-sysdep.c walks to the NULL of
//! envp and reads the words after it), and a gap there makes the loader
//! read the wrong words. The vector used to be placed by counting down
//! from the strings, which left such a gap, and every dynamically linked
//! program of the Ubuntu desktop took the loader for the program itself
//! ("missing program name", 2026-12-10).

use super::{test_fail, test_group_start, test_pass};
use crate::process::exec::{
    initial_stack_bytes_upper_bound, InitialStack, AUXV_ENTRIES_MAX, ELF_PLATFORM,
};

/// The stack of avahi-daemon as its service starts it.
fn avahi_stack() -> (InitialStack, usize, usize, usize, usize) {
    let args = ["/usr/sbin/avahi-daemon", "-s"];
    let envs = [
        "LANG=C.UTF-8",
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "INVOCATION_ID=0123456789abcdef0123456789abcdef",
    ];
    let argv_len: usize = args.iter().map(|arg| arg.len() + 1).sum();
    let env_len: usize = envs.iter().map(|env| env.len() + 1).sum();
    let execfn_len = "/usr/sbin/avahi-daemon".len() + 1;
    let stack = InitialStack::new(
        0x7ffffffff000,
        args.len(),
        envs.len(),
        argv_len,
        env_len,
        execfn_len,
        AUXV_ENTRIES_MAX * 2,
        ELF_PLATFORM.map_or(0, |platform| platform.len() + 1),
    );
    (stack, argv_len, env_len, execfn_len, args.len() + envs.len())
}

pub fn test_exec_stack() {
    test_group_start("the initial stack of an executable");

    let (stack, argv_len, env_len, execfn_len, argc_envc) = avahi_stack();
    let items = (2 + 1 + 3 + 1 + 1) as u64;

    // The strings, the lowest one at arg_start, follow each other with
    // nothing between them, the file name is the highest, and they end 8
    // bytes below the top of the stack.
    let packed = stack.strings_end == 0x7ffffffff000 - 8
        && stack.execfn == stack.strings_end - execfn_len as u64
        && stack.env_end == stack.execfn
        && stack.env_start == stack.env_end - env_len as u64
        && stack.arg_start == stack.env_start - argv_len as u64;
    if packed {
        test_pass("the strings are packed from argv[0] up to the file name, 8 bytes below the top");
    } else {
        test_fail(
            "the strings are packed from argv[0] up to the file name, 8 bytes below the top",
            "a string does not end where the next begins",
        );
    }

    // The room of a title written in place: the end of the last
    // environment string less the start of argv[0], as avahi-daemon
    // computes it. It is positive, and a write of that room ends before the
    // file name.
    let room = stack.env_end - 1 - stack.arg_start;
    if room == (argv_len + env_len - 1) as u64 && stack.arg_start + room < stack.strings_end {
        test_pass("the room a title is written into is the strings of the arguments and the environment");
    } else {
        test_fail(
            "the room a title is written into is the strings of the arguments and the environment",
            "the room is not what the packed strings give",
        );
    }

    // The loader walks the lists word by word and finds the vector at
    // sp + items*8 exactly; the random bytes follow the vector and the
    // platform string follows them, and nothing of the lists' own region is
    // doubled or gapped.
    let lists_words = (1 + 2 + 1 + 3 + 1) as u64;
    let in_order = stack.auxv == stack.sp + lists_words * 8
        && stack.random == stack.auxv + (AUXV_ENTRIES_MAX as u64) * 2 * 8
        && match (stack.platform, ELF_PLATFORM) {
            (Some(platform), Some(name)) => platform == stack.random + 16,
            (None, None) => stack.random + 16 <= stack.arg_start,
            _ => false,
        };
    if in_order {
        test_pass("the vector sits right above the lists, the random bytes and platform string above it");
    } else {
        test_fail(
            "the vector sits right above the lists, the random bytes and platform string above it",
            "the loader's walk over the lists would not land on the vector",
        );
    }

    // The entry sp is 16 bytes aligned, right below the count word.
    if stack.sp % 16 == 0 && stack.auxv - stack.sp == lists_words * 8 {
        test_pass("the entry sp is 16 bytes aligned, right below the count and the lists");
    } else {
        test_fail(
            "the entry sp is 16 bytes aligned, right below the count and the lists",
            "the entry sp is not aligned or the lists do not fill the room",
        );
    }

    // The strings, the vector, the random bytes and the platform string
    // take no more than the bound the stack mapping is sized with, for the
    // daemon here and for every shape of arguments and environment up to
    // long ones.
    let mut covered = stack.bytes() as u64 == stack.strings_end - stack.sp
        && initial_stack_bytes_upper_bound(2, 3, argv_len, env_len, execfn_len) >= stack.bytes();
    if !covered {
        test_fail(
            "the size the stack mapping is bounded by covers the stack",
            "the stack of the daemon is not covered",
        );
    }
    let _ = argc_envc;
    for argc in [0usize, 1, 7, 300] {
        for envc in [0usize, 1, 40] {
            for argv_len in [0usize, 1, 999, 90_000] {
                for execfn_len in [1usize, 4096] {
                    for env_len in [0usize, 5, 4000] {
                        let stack = InitialStack::new(
                            0x7ffffffff000,
                            argc,
                            envc,
                            argv_len,
                            env_len,
                            execfn_len,
                            AUXV_ENTRIES_MAX * 2,
                            ELF_PLATFORM.map_or(0, |platform| platform.len() + 1),
                        );
                        let bound = initial_stack_bytes_upper_bound(argc, envc, argv_len, env_len, execfn_len);
                        if stack.sp % 16 != 0
                            || stack.bytes() > bound
                            || stack.sp >= stack.strings_end
                            || stack.auxv != stack.sp + ((argc + 3 + envc) as u64) * 8
                        {
                            covered = false;
                        }
                    }
                }
            }
        }
    }
    if covered {
        test_pass("the size the stack mapping is bounded by covers the stack");
    } else {
        test_fail(
            "the size the stack mapping is bounded by covers the stack",
            "a shape of the stack is not covered, not aligned, or the vector is off the lists",
        );
    }
}
