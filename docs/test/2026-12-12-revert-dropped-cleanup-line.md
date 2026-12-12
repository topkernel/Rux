# The revert of 2026-12-11 dropped the cleanup line from main

Date: 2026-12-12. Lane: irqstack. Found while answering "is the panic
solved?"; the LTP scan of main after the dentry reclaim round hit a
kernel panic that a commit in main's history had fixed.

## Verdict

`7701d9924` (2026-12-11 22:57, "Revert \"Merge origin/main (segfault
msg) into the panic-restore line\"") restored the first parent's tree
for 26 files. The first parent was the panic-restore line; the second
parent was origin/main as of 22:06 that day, which carried 13 commits
that the first parent did not have. A revert of a merge removes
everything the merge brought in: those 13 commits' changes left
main's tree, while the commits stayed in main's history. For a day
every lane could see them as ancestors of main and none of their code
was there.

The 13 commits are landed again, in their original order, on top of
`c771c20f3` (the table below), and verified (section "Verification").

## What main lost

| Commit | Subject |
| --- | --- |
| `ed3397614` | dentry: the parent chain drops ITERATIVELY through a worklist (open14 and openat03 double fault) |
| `0c426a75d` | pa_boot: the writable userdata copy goes to tmpfs |
| `e97717cf6` | console: the boot progress stamp leads the line |
| `0f0a1187c` | syscall: remove the SC per-second bench census |
| `ce021dbc7` | syscall/net: remove the remaining budgeted hunt writers |
| `19556ee69` | sched: the schedule-entry bracket residue stops the machine at its producer |
| `3b2aa0452` | ipc/binder: remove the stall_report healer and the write-only forensics rings |
| `c589587db` | debug/hung_task: remove the sleepsnap/socksnap drivers and the snapshot family |
| `b21aa0415` | loop: the backing-file binding clones out, the raw lock never spans the I/O |
| `706847f5c` | sync: remove the mutex anti-starve timer and the rwsem stall reporters |
| `4e4cae4f2` | tests/bpf: pin the perf-output program to cpu index 0 |
| `8246b476e` | sync,ipc,net,fs: remove the orphaned oh67/oh68 census decoders and the sleepsnap family |
| `e9a2449cd` | x86/mm: user segfaults print the reference's show_signal_msg line |

(`49f712f51`, the cleanup line's own revert of the red-zone commit, is
not in the list: the panic-restore line had reverted the same commit
with `22076b5f8`.)

The size of it, in lines of the files the cleanup line had made
smaller (the merge base of the two lines is `e64901a83`; "cleanup
line" is its tip `e9a2449cd`; "experiment line" is the panic-restore
line `22076b5f8`):

| File | Merge base | Cleanup line | Experiment line | Main before the re-landing |
| --- | --- | --- | --- | --- |
| `sync/futex.rs` | 6026 | 2735 | 6026 | 6026 |
| `ipc/binder.rs` | 10408 | 8291 | 10408 | 10408 |
| `signal.rs` | 4367 | 4137 | 4367 | 4367 |
| `net/unix.rs` | 4576 | 4295 | 4576 | 4576 |
| `syscall/misc.rs` | 5795 | 5454 | 5795 | 5795 |
| `sync/rwsem.rs` | 1265 | 1182 | 1265 | 1265 |
| `sync/mutex.rs` | 906 | 854 | 906 | 906 |

All `.rs` files under `kernel/src`: 409,106 on the cleanup line,
415,987 on the experiment line.

## How it was found

The LTP scan of main (after the dentry reclaim round, the plain debug
kernel of `d94aa9c64`) was stopped after 473 of 1795 tests with two
kernel panics, both during a test that formats `/dev/loop0`:

    SCHEDULE-HOLDOUT caller=kernel/src/sched/sched.rs:3307 pid=550 base=0x2 (clamped)
    PREEMPT-UNDERFLOW pid=00000226 count_was=00000000 sub=00000001 (unpaired decrement clamped to 0) at kernel/src/sync/spinlock.rs:0000039a
    Kernel panic - not syncing:
      Location: kernel/src/sync/spinlock.rs: 908
    PANIC: spinlock released by non-holder: HOLDER-MIGRATED (bracket leak ...) lock=0xffffffff80888e40 word=0x2 cpu=0 unlock_site=0xffffffff8025ca65 pc=0

The lock is `LOOPS[0].file` and the unlock site is
`loop_request_fn`: the loop driver held the binding's spinlock across
the backing file's write, the write slept, the sleep took the preempt
count down, and the unlock found the bracket gone. That is the panic
`b21aa0415` describes and fixes, and `SCHEDULE-HOLDOUT ... (clamped)`
is the print `19556ee69` replaces.

Ancestry said both commits were on main (`git merge-base
--is-ancestor b21aa0415 origin/main`: yes). Their code was not: on
main `loop_request_fn_claimed` held `dev.file.lock()` across the I/O,
and `ANTI_STARVE_JIFFIES`, `STALL_WAITER_JIFFIES` and
`stall_report_ok` (removed by `706847f5c`) had 19 hits.

After each panic the loop device stayed locked and the tests that
needed it failed in a row: against the last complete scan of 2026-12-11
(`r22-results-final.txt`, kernel `b21aa0415`), the 473 tests read
PASS 264 against 294, FAIL 74 against 40, CRASH 17 against 15.

## Why nothing showed it for a day

The revert was verified the way rule 8 of the coding standards asks:
boots of the tree that results. That tree boots; the suites pass
(3203 on x86_64, 3318 on riscv64, both green on it the next day); the
stock OH boot reaches the lock screen. What was missing was
instrumentation removal and two fixes that only a load reaches: the
loop driver's sleep under a spinlock (a format of a loop device), and
the recursive drop of a deep orphaned dentry chain (open14). The
first full LTP scan of that tree was the one that found it.

## The re-landing

Branch `reland-1211`: the 13 commits cherry-picked in their original
order onto `c771c20f3`, each with its `cherry picked from` line. Two
things differ from a plain replay:

- `kernel/src/fs/dentry.rs`: the dentry reclaim round (`2e251cf79`)
  had given the dentry its own destructor in the meantime (the live
  count and the inode release note); `ed3397614` adds one too (the
  parent edge into the worklist). The two are one destructor now.
- The generated symbol files (`kernel/src/debug/ksyms.bin`,
  `ksyms_generated.rs`) stay as they are on main; builds regenerate
  them.

Of the 30 files the cleanup line had changed since the merge base, 21
are byte for byte the cleanup line's versions again. The other 9
differ only by work that came after: the dentry file, the syscall
file, the tests list and the trace events (the reclaim round),
`mm/small_alloc.rs` (the doubly linked page lists), `sched.rs` (the
heap window base of `a61cfa6e4`), `lib.rs`, and the two generated
symbol files.

## Verification

All of it on the tip of the re-landing (`2116e9f53`), whose kernel
images are kept in the lane's `run/kernels/` (`bzImage-reland-rel`,
`bzImage-reland-dbg`).

| Check | Result |
| --- | --- |
| Builds: x86_64 release, x86_64 debug, riscv64, aarch64 | rc 0 each |
| Unit suites | x86_64 3206 of 3206, riscv64 3321 of 3321 |
| riscv64 minimal-system boot | PASS |
| Stock OH boot to the lock screen, release kernel | 3 of 3 at 23.8 s; no allocation failure, no panic, no lockup or deadlock report |
| Walk reproducer (`scripts/test/walkprobe_boot.py`) | PASS; PASS with `--mt 20 --smp 8` |
| LTP, the full list of 1795 tests, plain debug kernel | 0 kernel panics, 0 double faults, 0 hard lockups (main before the re-landing: 2 panics in the first 473 tests); PASS 1095 against 1097 on 2026-12-11, CRASH 34 against 33, FAIL 184 against 182 |
| Tier 2 (pbench, debug kernel) | no row slower than on the kernel before the re-landing by more than 2 percent; open + close 0.721 against 0.867 µs, open + cached read + close 1.042 against 1.167, mkdir + rmdir 41.5 against 51.2 µs, unlink 11.2 against 13.4 |
| Tier 1, release kernel | three boots: idle share 90.3, 96.9, 95.9 (floor 91.3), fork rate 0.07, 0.05, 0.07 per s; the control boot of the kernel before the re-landing, same host, same hour: idle 92.3, fork 0.02. The first boot's idle share is the image's own activity in the window (fork rate low in the same window, and low in the control's); the syscall row is out of band in every boot, the control's included (the known ring-overrun defect of the tool) |
| OH boot of 1800 s, release kernel | The stock OH boot of 1800 s on the release kernel reached the lock screen and still showed it at 1798 s: no allocation failure, no panic, no deadlock report, one hard-lockup report at 120 s that ended by itself (open item 7). |

The three LTP tests the full list reports worse than 2026-12-11, each
run alone in its own boot, twice, on three kernels (the re-landing;
main before it, which has the dentry reclaim round only; the base of
that round, which has neither):

| Kernel | `shm_test` | `getrusage04` | `select02` |
| --- | --- | --- | --- |
| Re-landing | timeout, timeout (it had crashed in the three runs before) | fail, pass | pass, pass |
| Main before the re-landing | crash, timeout | pass, fail | |
| Base of the reclaim round | timeout, crash | fail, fail | |

None of the three is a regression of the re-landing: each behaviour is
on all three kernels and depends on timing. `select02` is a precision
case (a select of 1000 µs against a threshold of 401 µs). The other two
are real defects that the scan found on the way, with a history of
their own:

- `shm_test`: a thread dies with SIGSEGV one page before the end of
  its segment, or a thread's attach fails with ENOMEM. Two defects in
  one function, both older than the dentry reclaim round and both
  reproduced on all three kernels by `scripts/test/shmpair_boot.py`:
  - Two threads attach one segment at adjacent addresses and the two
    attachments become one mapping record, because the merge rule of
    `Vma::can_merge` asked for offset continuity for every mapping
    with a backing object except shared memory (a rule of
    2026-09-23). The first `shmdt()` of the pair removes the whole
    record, the other thread's attachment included. The reference never
    merges two attachments, each being a mapping of the segment at
    offset 0.
  - An attach that names no address chose its gap under a read hold and
    inserted its record under a later write hold; two threads were
    handed the same gap and the second attach failed with ENOMEM (8
    threads x 2000 rounds of the reproducer: 6 failures on the kernel
    that has the first fix only). The reference's `do_shmat` runs
    `get_unmapped_area` and `mmap_region` under one `mmap_write_lock`.
  Both are fixed in the commit that follows this re-landing; LTP
  `shmt08` was failing for the first of them too.
- `getrusage04`: the thread's system time grows in steps of 20 ms where
  the test allows 11 ms. A step of 20 ms is one timer interrupt that
  carries two jiffies (the tick charges the wall time since the previous
  interrupt on that CPU). One candidate is ruled out by
  `test/tickacct.c`: a thread that another CPU wakes out of a second of
  idle is charged its own second and nothing else (utime +0.990,
  stime +0.000 on all three kernels). Which interrupt comes late, and
  why the test's thread is charged system time while it loops in user
  mode, is not established (open item 5).

## Open items

1. The merge gate has no LTP step. Three loads found what the boots and
   the suites did not: the loop device under a format and open14 (the
   revert), a multi-threaded shared memory test (the two attach
   defects). The full list takes 33 minutes on this host; a change to
   the loop driver, the dentry lifetimes, the locks or the memory
   mapping code should run the families it touches before the push,
   and every merge should run the full list.
2. `ed3397614`'s worklist is back, with the objection the LTP lane
   had raised against it while it moved to a weaker parent edge (the
   reference's `d_parent` is not counted): that work,
   `54ce8fe9f` on branch `weak-parent-wip`, is not landed.
3. The Tier 1 bands were anchored on 2026-12-09, before the cleanup
   line existed: the census decoders, the stall reporters and the
   anti-starve timer were still in the kernel. The re-landing takes
   them out. The three boots and the control show what moves: the
   idle share between 90.3 and 96.9 and the fork rate between 0.02 and
   0.07 per second, one of the three boots outside the band on each.
4. `schedule()` carries `#[track_caller]` twice: `19556ee69` added one
   to the attribute that was already there, and the compiler warns. It
   has no effect; it goes with the next change to the file.
5. `getrusage04` (above): the 20 ms step is not explained yet.
6. An attachment a process removes with `munmap()` instead of
   `shmdt()` is never detached. The attach count is adjusted by
   `shmdt`, by fork's copy and when the address space goes, and a
   record that `munmap` removed is not found then: the segment is
   never destroyed. The reference counts in `shm_close`, at the end of
   every record. From reading the code; not reproduced.

7. One hard-lockup report in that boot, at 120 s: CPU 4 in `hdcd`,
   spinning on the slab lock from `kmalloc` under `epoll_wait`, "stuck
   for 0 s" by the detector's own clock (two NMI samples with no tick
   on that CPU); the episode ended by itself. Whether the lock was held
   that long (a reclaimer running under it) or two samples came less
   than a second apart, is not determined. Reports of the class were
   seen on the kernel before the re-landing too.
