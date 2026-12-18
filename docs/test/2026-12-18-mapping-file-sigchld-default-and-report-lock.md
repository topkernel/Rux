# mmap published a file mapping without its file, SIGCHLD's default disposition read as SIG_IGN, and a segfault storm could park a CPU

Date: 2026-12-18. Worktree `ltp-autoreap` (branch `ltp-autoreap`), eight
commits on main `cd16cf6fd`: `f33cd0055`, `ec83d7a1c`, `1ad90edb0`,
`df5924305`, `810424690`, `cbf588f87`, `87e31260f` and `90f92bc86`.
Classes: a record published before its attributes are set; a table
whose default entry is the same value as an explicit setting; a latch
keyed on the CPU id taken with preemption enabled; a diagnostic print
in a path that every fault takes; a test runner that ends a test
before its verdict.

## Verdict

**1. A file mapping was visible to the other threads of the process
before it had its file (`810424690`, `cbf588f87`).** `sys_mmap` made a
file mapping in three steps under three lock holds: `MmStruct::mmap`
inserted the record (descriptor -1, no file), the system call layer
took the write lock again to set descriptor, size and offset, and then
pinned the file. Every file arm of the page fault handler keys on the
descriptor number. A fault of another thread in that window found none
of them, fell to the single-page path, and mapped a writable zero page
in place of the file's page; the stores of the mapping went into that
page and a read of the file still returned the old bytes. LTP mmap1
failed 1360 checks per run, in every scan. The reference sets `vm_file`
and `vm_pgoff` before it links a VMA. The file (descriptor, size,
offset and the kept file) is installed with the record inside the write
hold that inserts it, on every architecture and in `mremap`. With the
record complete at insertion, two mappings of one open file that
continue each other merge, as in the reference; the merge compares the
open file and not the descriptor number, which a later open reuses.

**2. The first form of the automatic reap broke every wait of the
system (`ec83d7a1c`, `87e31260f`).** LTP getrusage03 disposes SIGCHLD
as SIG_IGN and waits for its children to leave without a wait; the
reference releases such a child at its exit (`exit_notify`, behind
`do_notify_parent`). `ec83d7a1c` added that. A fresh signal state held
SIGCHLD at SIG_IGN ("SIGCHLD default ignore"), so the rule read every
parent as one that waits for nothing: every child was released at its
exit and every wait answered ECHILD. The library of the LTP tests lost
the exit status of its test child: 52 of 52 tests of the mmap and
mremap families ended TBROK after their own TPASS line. A targeted
rerun found it before the gate; nothing was pushed. SIGCHLD's default
disposition is SIG_DFL now; the send path already discarded a default
SIGCHLD. getrusage03 passes.

**3. A multithreaded segfault storm could park a CPU for good
(`1ad90edb0`).** The report lock's owner check keys on the CPU id, so
it proves a nesting only while the owner cannot be switched out, and
the lock was taken with preemption enabled. A preempted owner left
`DIE_OWNER` at its CPU, and the next task faulting on that CPU took the
nested branch, which halts that CPU for good. Three of five runs of a
probe with one thread storing into a mapping that three threads unmap
under it lost a CPU. The reference holds `die_lock` from `oops_begin`
to `oops_end` with local interrupts off. The owner runs with preemption
off until it releases the lock.

**4. A handled segfault printed (`df5924305`).** Every user-mode
SIGSEGV printed a forensics block and a "segfault at" or "Permission
denied" line, handled or not. The reference prints for an unhandled
fault only (`show_signal_msg` behind `unhandled_signal`). With
fault-driven workloads that was a console block per trap, and it was
what put several threads into the report lock at once. The rule is
`unhandled_signal` in `kernel/signal.rs`; the two user-mode arms of the
page fault handler and the two lines consult it.

**5. The scan runner ended the tests that declare a runtime before
their verdict (`90f92bc86`).** `ltpscan`, the program that runs the
tests inside the scan image, ends each test at a wall clock of 30 s.
Eight tests of the list declare a runtime of their own and loop until
it is over (mmap1 180 s, fork13 600 s, dio_sparse 1800 s and five
more), so the clock always killed them before their first verdict, and
the row said FAIL or TIMEOUT without a statement about the kernel. The
test library prints the declared runtime in its help and takes `-I n`
to run for n seconds. The runner asks each test for its runtime first
and runs one that declares more than 20 s with `-I 4`; a test with a
shorter runtime or none runs as before. This is the runner, not the
kernel.

The first form did it with the library's runtime factor,
`LTP_RUNTIME_MUL=0.08`, and was committed after three tests had been
run alone. The first full scan of the gate showed it wrong twice: the
tests that declare 10 s to 12 s got a runtime of 0 (the factor
multiplies into an integer) and three of them, gettimeofday02,
mmapstress01 and shmctl05, ended TBROK "Runtime not set!", and the
tests that declare 375 s and more stayed over the clock. The factor is
gone; the runner changes were gated with the full list the second
time.

## How it was found

mmap1 printed "value[j] is" for bytes that were neither of the file's
two values. A reproducer of the same shape (one writer that maps a
shared file at a fixed address, stores, and unmaps; three readers)
showed the fault within a few thousand iterations: the writer's fresh
mapping was a page of zeros, its store went in, and `read(2)` of the
file returned the old byte.

Where that page came from was read off the machine. The kernel image
has a symbol table and no debug information, so the call sites of the
page fault handler were listed from the disassembly
(`run/dis_calls.py`), and hardware breakpoints were set on the three
cold sites that install a writable leaf without the page-cache bits:
the single-page path's map call, the re-present of a marker leaf and
the re-present of a leaf that lost its write bit. Cold sites do not
move the timing of the race, which a breakpoint on the fault path
itself did (with one armed the race did not happen in 100 s). At the
first stop the single-page path was mapping the probe's address for a
reader thread while the writer's thread waited for the page-table lock
in the shared-file arm. A reader's fault had found the record with a
descriptor of -1.

The ECHILD regression showed in the first targeted rerun after the
commits: every test of two families ended with the library's
`waitpid` failing, after the test's own TPASS line. The unit test of
the reap rule had passed nine rows of explicit dispositions and had
never asked the rule about a fresh signal state.

## The changes

`kernel/src/mm/mm_struct.rs`: `VmaFile`, the file a new mapping maps,
set on the record and pinned in the insertion's write hold
(`pin_installed_file` keys the pin by the record's start after the
insertion, since a merge may have made the record an earlier one).
`kernel/src/arch/{x86_64,riscv64,aarch64}/mm/mm_ops.rs`: `mmap` takes
the file and installs it at its three insertion sites; `mremap_move`
the same. `kernel/src/syscall/memory.rs`: `sys_mmap` decides the file
before the mapping exists; `sys_mremap`'s grow and move paths pass it,
which replaces `mremap_carry_file_attrs`. `kernel/src/mm/vma.rs`: the
record carries the identity of the open file (`file_id`), and
`can_merge` asks for it when the record names a descriptor.

`kernel/src/signal.rs`: the default disposition of SIGCHLD is SIG_DFL.
`kernel/src/process/exit.rs` (`ec83d7a1c`, with `f33cd0055` splitting
`release_task`): the release of a child nobody waits for, run by the
dying task while it can still sleep.

`kernel/src/debug/oops.rs`: `die_lock_enter` raises the preemption
count on the acquired path and `die_lock_exit` lowers it.

`kernel/src/arch/x86_64/trap.rs`, `kernel/src/arch/unsafe.rs`,
`kernel/src/arch/x86_64/mm/exception.rs`: the prints of a segfault
behind `sigsegv_unhandled`.

`scripts/test/ltpscan/ltpscan.c`: the runner's source, kept in the
repository from now on; it asks each ELF test for its declared runtime
and runs a long one with `-I`.

## Verification

The reproducer, 300000 iterations, one writer and three readers on two
CPUs: before, the writer's fresh mapping showed a zero page 6 times or
more (the recording stops at 6) and a reader read 298766 zeros in a
row (exit status 1); after, no wrong byte in 300000 iterations, nor in
a run of 100 seconds (about 20 million iterations). LTP mmap1 run on
the fixed kernel with a runtime of 18 s: 2290000 mappings, 2128223
handled segfaults, "System survived", passed.

LTP through the scan runner, 95 tests of the fork, wait, exec, mmap,
mremap, mlock, mprotect, madvise, mincore and msync families, against
the last accepted run: two rows differ. getrusage03 is better (FAIL to
PASS). getrusage04, which is intermittent in both directions, is worse
in this run.

The tests that declare a runtime, through the runner, on the kernel of
this branch, twice: mmap1, mmap3, fork13, dio_sparse and writev03
pass (writev03 on its four file systems), msgstress01 passes with a
warning. fork13 and dio_sparse had never reported before. mallocstress
and netstress declare a runtime too and still do not end inside the
clock; that is work on the kernel, listed below. The three tests the
factor had broken pass again.

The segfault probe (one thread storing into a mapping that three
threads unmap under it) completes on the fixed kernel with no halting
line and both CPUs; before, three of five runs lost a CPU.

Unit suites: x86_64 3375 passed; riscv64 3487 passed; aarch64 3225
passed and 3 failed (the three `kprobe` argument capture tests of the
rounds before, unchanged). New tests: `tests/vma_file.rs` (the record
made from a `VmaFile`, the identity on a split piece, five merge rows),
four more rows in `tests/shm_attach_pair.rs`, `tests/report_lock.rs`
(the preemption count while the lock is held), `tests/unhandled_signal.rs`
(eight rows of the rule), and in `tests/exit_autoreap.rs` the rule
asked of real signal states and of what exec keeps.

## The gate

The kernel commits were gated on the tree before its history was
rewritten (`96851a297`); the kernel code outside `kernel/src/tests` is
byte-identical to the tree that lands. The second form of the runner
was gated again with the full list.

Builds of x86_64 (debug and release), riscv64 and aarch64, rc 0 each;
the riscv64 regression boot reached its checks with rc 0 and no panic.

LTP, the full list of 1795 tests through the scan runner on the x86_64
debug kernel under KVM, against the last accepted run (round 4c: 1130
PASS, 180 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF):
1137 PASS, 172 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 449 TCONF.
Eight rows are better. mmap1 passes (356195 handled segfaults, 1260446
reads matched): the fix of this round. getrusage03 passes: the
automatic reap. fork13 (80360 children forked, all passed), mmap3,
dio_sparse, dio_truncate and writev03 (four file systems) declare a
runtime and report for the first time. select02 passes (21 of 21; it
has passed and failed from scan to scan). One row is worse,
getrusage04 (PASS to FAIL), and one moved from FAIL to WARN,
msgstress01, which passes and prints a warning.

getrusage04 is not a regression of this round. Of the seven full scans
kept on this host it failed in six on kernels without this round (the
pass of round 4c is the exception). Alone, twice on each debug kernel: FAIL and FAIL on the kernel of
round 4's gate, which has none of this round, PASS and FAIL on this
one. The test polls `getrusage(RUSAGE_THREAD)` and fails on one step
over 11 ms. The time of a task is counted in whole jiffies of 10 ms,
and a timer interrupt that follows an interval of two jiffies charges
both to the task it interrupts (`charge_tick` in
`kernel/src/fs/procfs/stat.rs`, called from the timer interrupt of
every architecture). The reference charges a running task one tick per
interrupt (`account_process_tick`) and splits user and system time by
the run time it measures (`cputime_adjust`). That is work for the next
round.

Tier 1, the release kernel, one quiet boot, rerun once. Both boots are
clean (one banner, no panic, no OOM, init did not exit). In band in
both: census TERM 8 and 7 (band 7 +-2), REFUSED 0, tick 100/s on both
CPUs, idle 97.3 % and 98.0 %, context switches 3017/s and 3006/s,
reclaim 0, free memory 1593 MB and 1594 MB, and the per-op durations
(null 69 and 70 ns, clock_gettime 80 and 85 ns, read 381 and 390 ns,
write 68 and 67 ns, nanosleep of 1 ms p99 1.052 and 1.057 ms). Three
readings left their band. syscalls_per_s was 5411 in the first boot
(band 7067 +-1413): that is the boot in which the services start at
12 s instead of 4 s, seen before as the 5313 of round 4c; the rerun
gave 8224. fork_per_s was 0.02 and 0.03 (band 0.07 +-0.01). The row
counts one to four forks in a window of 60 s, thread creations of the
services whose time differs from boot to boot. Of the 46 Tier 1 runs
kept on this host, the runs of 2026-12-18 18:03 and 18:13 on the branch
that landed before this one and two runs of 2026-12-12 and 2026-12-13
read 0.03, 0.03, 0.03 and 0.02 on kernels without this round. A trace
of `sched:sched_process_fork` over 60 s of the quiet phase on the two
kernels shows 2 and 18 such forks, the latter a restart of one service
with its threads, all outside the measured window. The band is narrower
than the metric; it is left as it is and named here.

Tier 2, pbench: two boards per kernel (main `0d312e2bd` and this tree),
29 rows each. No row is slower on this kernel in both pairs. Of the
rows outside +-20 % in a pair, each moves the other way or stays equal
in the other pair: mkdir+rmdir 33.5 and 38.2 µs against 37.3 and 27.8,
open+close 1.21 and 0.66 against 0.93 and 0.67, read of a cached page
2.63 and 0.88 against 1.28 and 1.02, stream send 0.35 and 0.81 against
0.35 and 0.35. In band in both: fork+exec 74.9 and 75.0 µs against 74.1
and 74.5, fork+exit 42.4 and 44.8 against 41.8 and 41.5, context switch
0.15 against 0.16 and 0.155, write+fsync 6.10 and 7.22 ms against 6.56
and 6.13, unlink 10.4 and 9.8 against 10.4 and 9.6. The first rows,
which say whether two boards may be compared, were p1_null 0.050 and
p1_clock 0.060 on this kernel against 0.040 and 0.060 and against 0.050
and 0.070 on main: no pair is equal in both, so the four boards are
read together instead of pair by pair. The first pair ran with the host
otherwise free and the second with one other virtual machine busy (a
scan of another session), which is the known source of the 20 % to 60 %
drift of a whole board.

## Still open

A mapping of a program's own segments is a file mapping without a
descriptor by design (exec closes the descriptor and keeps the file
pinned), and the page fault handler still keys its file arms on the
descriptor number for it: a page of text or data that is dropped
(`madvise(MADV_DONTNEED)` on the program's own image) comes back as a
zero page. Found with a probe while this round was being verified
(`run/probes/textdontneed.c` of the worktree: the program's own
function is zeroed and the next call faults at address 0). Not an LTP
failure; the fix is to serve those mappings from the pinned file, with
the part of a segment beyond its file size zero-filled.

LTP mmap18: `MAP_GROWSDOWN` is accepted and ignored, and a mapping
with the flag does not grow (the stack growth path answers from one
lower bound of the main stack).

getrusage04 fails on most scans: a timer interrupt that follows an
interval of two jiffies charges both to the task it interrupts, and
the test polls for a step over 11 ms. The reference charges a running
task one tick per interrupt. `sys_getrusage` also reports the calling
task alone for RUSAGE_SELF, where the reference reports the thread
group; no test of the list has shown that.

Tests that do not end inside the runner's clock for a reason of their
own, each needing its own look: mallocstress (one round of its loop
takes longer than the clock), netstress, sigtimedwait01 and
sigwaitinfo01 (no test case reports before the clock), splice07 (225
pairs of file descriptors, 106 of them reported in the clock),
starvation (its runtime is set in its setup, where the runner's
question does not reach it), fallocate05 (it fills a file system).
