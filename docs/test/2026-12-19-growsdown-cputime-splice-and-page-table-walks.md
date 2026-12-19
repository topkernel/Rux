# A mapping that grows down, the CPU time of a thread group, splice on a descriptor that takes no part in it, timerfd's access mode, and two page-table walks that cost the size of the range

Date: 2026-12-19. Worktrees `ltp-cputime` and `ltp-sched` (branches
`ltp-cputime` and `ltp-sched`), eight commits on main `ff9c61ce0`:
`e3858f70b`, `eae3255a7`, `903c058d2`, `62a68f26b`, `2726079c3`,
`abca60c99`, `edefbb9b9` and `4d58c702b`. Classes: a flag accepted and
left alone; a charge that takes the size of the event instead of its
unit; a quantity read from the caller where the reference reads a
group; a check made after the wait it should come before; a walk whose
cost is the length of an address range.

## Verdict

**1. A mapping that grows down follows the rules of the reference
(`e3858f70b`, `eae3255a7`).** LTP mmap18 maps a thread stack with
MAP_GROWSDOWN and expects it to grow down, and expects a fault when a
page is mapped right under it. The flag was accepted and ignored (only
MAP_STACK made a record that grows down), and the fault path answered
every growth from one lower bound of the main stack, kept per address
space and recomputed by exec and setrlimit: a mapping anywhere else
could not grow at all, and one above the bound could grow up to any
mapping below it with no room left. The growth is decided by the rules
of `expand_downwards` now (`VmaManager::stack_growth_refusal`): the new
start is not below the lowest mappable address, the grown mapping is at
most RLIMIT_STACK long (read from the task at the fault; the bound had
capped it at 8 MiB for every task), and it leaves a guard gap of 256
pages to the mapping below. The second commit keeps that gap free from
the start: a placement that `find_free_area` chooses or that a hint
names does not land inside the guard gap below a mapping that grows
down (`vm_start_gap`, as in the reference's unmapped-area search and
`get_unmapped_area`). riscv64 had the rule with two constants of its
own; the three architectures share `vma_start_gap`. mmap18 passes 4 of
4 (before 2 of 4). The mmap, mremap, mlock, madvise, mincore and msync
families, 178 tests: 138 PASS and 24 FAIL against 136 and 26 before.

**2. A timer interrupt charges the interrupted task one jiffy
(`903c058d2`).** A timer dispatch that runs late carries the jiffies of
the time it missed, and the timer paths charged all of them to the task
they interrupted: one interrupt moved a task's utime or stime by 20 ms
or more. LTP getrusage04 polls `getrusage(RUSAGE_THREAD)` and fails at
a step over 11000 us; it failed in 6 of 7 full scans before. The
reference's `account_process_tick` charges `TICK_NSEC` per interrupt.
The CPU's line of `/proc/stat` keeps the whole count; the task takes
one jiffy of it. getrusage04 passes in the full list of this round.
The test is intermittent on main as well, where the latest scan passed
it; the step that made it fail cannot occur now.

**3. RUSAGE_SELF, `times()` and the leader's `stat` entry report the
thread group (`62a68f26b`).** All three read the calling task's own
counters. The reference's `thread_group_cputime_adjusted` sums every
thread of the group. The probe `rusage_group` starts a member that
burns user time: RUSAGE_SELF of the other threads grew by 0 us over
300 ms of the member's run, and by 270 to 290 ms with this change (570
to 580 ms once the member is joined). `Task::thread_group_ticks` walks
the ring under PROCESS_TREE_LOCK from the leader, where the members
that left deposited their time. RUSAGE_THREAD keeps reading the calling
thread alone; a member's `/proc/<tid>/stat` entry stays its own. The
fold at a member's exit clears the member's counters: the member stays
on the ring until `thread_group_leave`, and the walk would have counted
its time twice in between.

**4. splice refuses a descriptor that takes no part in it before it
waits for data (`2726079c3`).** LTP splice07 passed 106 cases in its
first 0.4 s, hung on "pipe read end -> epoll" and was killed by its
watchdog in every scan. `splice()` from a pipe into a descriptor that
cannot take spliced output read the pipe first and waited for data that
never came: the same with an eventfd, signalfd, pidfd or io_uring
descriptor as the target, and with an inotify descriptor as the source
of a splice into a pipe. The reference decides by the file's
operations: `do_splice_from` refuses a target without `splice_write`
and `vfs_splice_read` a source without `splice_read`, both before any
data moves. A file type declares the two directions on its `FileOps`;
`sys_splice` asks before it reads and runs its checks in the
reference's order. splice07 passes 431 cases with 0 failures and 88
skips, twice. Of the 50 tests of the splice, tee and vmsplice families
only splice07 changed. A matrix probe (splice over every pair of 17
descriptor kinds) went from 190 to 286 of 289 cells equal to the host
kernel; the three left are where the host kernel (7.0) differs from
the 6.6 reference (/dev/zero and /proc/self/maps feeding a pipe) and
the internet socket that reports ENOTCONN there and EINVAL here.

**5. timerfd's descriptor is open for reading and writing
(`abca60c99`).** `timerfd_create` opened it O_RDONLY; the reference
opens O_RDWR with the shared flags. `fcntl(F_GETFL)` reported the
difference, and a splice into a timerfd descriptor was refused with
EBADF where the reference says EINVAL. Found by the matrix probe of
item 4.

**6. mprotect's walk skips what an absent upper level covers
(`edefbb9b9`).** `mprotect_pte_range` read four page-table entries per
4 KiB of its range, under the PTE lock with interrupts off. A range
that was never touched (a thread stack's reservation, the protection
changes over a reserved arena) paid for its whole size: 214 ms for 1
TB, 13.7 ms for 64 GB; the host kernel reads 0.7 us for the 1 TB range.
The reference's `change_protection` does not enter an upper-level
entry that is absent. The walk is a chain of steps now
(`mprotect_step`): one page after a leaf was rewritten, the rest of the
slot of an upper level that is absent. 1 TB reads 2.9 us, 64 GB 3.4 us.
Each step reads its upper levels afresh; no table pointer lives from
one step to the next, the property whose loss wedged the machine in the
hoisted walk of 2026-11-15.

**7. The teardown of a mapping costs what its page tables hold
(`4d58c702b`).** A munmap paid one writer-lock cycle, one remove and
re-add in the VMA tree, one pin re-key and one reschedule point per 256
pages of its range, as soon as one page of the range had page-table
state; only a range without any went down the whole-range fast path.
The C library's allocator maps a block of the size it is asked for and
unmaps it on free. LTP mallocstress frees blocks of up to terabytes of
which one word was written: 324 ms per munmap of 1.2 TB and 16 s per
munmap of 62 TB, and the test was killed by its watchdog in every scan
(the host finishes it in 0.8 s). The reference's `unmap_page_range`
steps over what an absent entry of a level covers. A piece of the
piecewise teardown is 256 pages while page-table state is where the
piece starts, and runs from the first stretch that carries none up to
where the state resumes (`next_piece_end`; munmap, the teardown of
MAP_FIXED and mremap's move share the rule). The scan is a cost
decision, as the fast path's is: the piece's zap runs under the same
`vma_write` guard as its surgery. `pte_state_at` steps over an absent
first-level entry by its whole 512 GB slot, and `unmap_pages` over an
absent or unusable entry of the first or the second level by its slot.
Guest probe, one page of the range written and then munmap: 64 MB 26 us
to 5.9 us, 100 GB 30 ms to 5.8 us, 500 GB 136 ms to 6.5 us, 2.5 TB
670 ms to 6.5 us, 12 TB 3.3 s to 6.7 us, 62 TB 16.4 s to 6.8 us. A
range that was never touched: 62 TB 55 us to 0.8 us, the smaller sizes
0.7 to 1.2 us before and after. mallocstress passes. The families of
mmap, mremap, madvise, mincore, mlock, msync, memfd, the memory tests
and the allocators, 133 tests: 68 PASS, 16 FAIL, 1 CRASH and 48 TCONF
against the tree before the change, one row better (mallocstress) and
none worse.

## How it was found

The tests that hang or do not end were sorted first by running each
one's static binary on the host kernel (`hosttri.sh` of the worktree;
the binaries are dumped from the scan image and run as an ordinary
user). sigwaitinfo01, sigtimedwait01, rt_sigsuspend01,
rt_sigprocmask01, rt_sigaction01, recvmmsg01, nfs05_make_tree and
openfile hang or crash on the host too: the test side of the static
musl build, and the kernel was not touched for them. splice07,
starvation and mallocstress pass on the host and were read as kernel
defects. shm_test, ht_affinity and netstress do not end on the host
either. fanotify13, pidns05, msync04 and madvise08 need root and have
no verdict from the host.

splice07's log named the pair it hung on. The reference's `do_splice`
was read function by function; the order of its checks gave the shape
of the fix, and the matrix probe replaced a deny-list by the
reference's rule. The same probe found timerfd's access mode.

mallocstress took two turns. The first went after mprotect: a probe of
the allocator's shape (a reservation without access, then its front
made writable) showed 214 ms per terabyte of untouched range, a real
defect and the fix of item 6, but not what the test pays: the
allocator of the scan image maps a block read-write in one step. A
probe that times mmap, the first store and munmap apart, at sizes from
64 MB to 62 TB and with one page written, showed which: mmap and the
store cost the same at every size, and munmap grew from 26 us to 16.4
s as soon as one page had been written. A range without any did not
grow. The piece loop of `munmap` has its fixed cost per 256 pages and
is taken whenever the range carries page-table state anywhere.

The CPU time of a thread group was found by a probe written to verify
item 2: RUSAGE_SELF of the main thread did not move while a member
burned user time.

## The changes

`kernel/src/syscall/memory.rs`, `kernel/src/mm/vma.rs`, `kernel/src/mm/mm_struct.rs`,
`kernel/src/arch/{x86_64,riscv64,aarch64}/mm/mm_ops.rs`,
`kernel/src/arch/x86_64/mm/page_fault.rs`, `kernel/src/arch/unsafe.rs`,
`kernel/src/process/exec.rs`, `kernel/src/process/mod.rs`,
`kernel/src/syscall/process.rs`: a mapping made with MAP_GROWSDOWN grows
down; `stack_growth_refusal` with the three rules; `vma_start_gap` in
the free-area search and the hinted placement; the stored lower bound,
its setter and the two calls that recomputed it are gone.

`kernel/src/arch/unsafe.rs` (x86_64 timer), `kernel/src/arch/riscv64/trap.rs`,
`kernel/src/arch/aarch64/trap.rs`, `kernel/src/fs/procfs/stat.rs`: one
jiffy per interrupt on the task, the whole count on the CPU's line.

`kernel/src/process/task.rs` (`thread_group_ticks`),
`kernel/src/syscall/process.rs` (RUSAGE_SELF, RUSAGE_CHILDREN,
RUSAGE_THREAD, `times()`), `kernel/src/fs/procfs/pid.rs`,
`kernel/src/process/exit.rs`.

`kernel/src/fs/file.rs` (`FileOps::splice`) and the declarations of the
file types (`fs/{rootfs,tmpfs,ext4/file,procfs/mod,sysfs,cgroup,devfs/mod,char_dev,vfs,pipe,fifo,pty,vt}.rs`,
`net/{socket,unix,netlink,raw}.rs`), `kernel/src/syscall/io.rs`
(`sys_splice`).

`kernel/src/syscall/misc.rs`: timerfd's access mode.

`kernel/src/arch/x86_64/mm/mm_ops.rs`: `mprotect_step`,
`next_piece_end`, `pte_state_at`, `unmap_pages`.

The probes of this report are in the probe archive (`userspace/probes`,
`extract.sh`): `hugefault`, `rusage_group`, `splice_matrix` and
`sigrate`.

## Verification

Unit suites: x86_64 3455 passed; riscv64 3556 passed; aarch64 3297
tests, 3294 passed and 3 failed (the three `kprobe` argument capture
tests that fail on main too; main reads 3414, 3526 and 3264 with the
same three). New tests: `tests/stack_growth.rs` (ten rows of the
growth rules through a manager of two records, with the default
RLIMIT_STACK table), thirteen rows in `tests/fileops_caps.rs` for the
splice directions (group `fileops-splice`), `tests/thread_group_cputime.rs`
(five rows over a group of three joined through `thread_group_join`),
`tests/mprotect_walk.rs` (ten rows of step sizes and rewrites on page
tables built from allocated frames) and `tests/munmap_pieces.rs` (the
scan, the pieces and the zap over an empty stretch).

LTP alone on the debug kernels of the branch: mmap18 4 of 4; getrusage04
PASS; splice07 431 passed, 0 failed, 88 skipped, twice; mallocstress
PASS twice; the splice families (50 tests: only splice07 changed) and
the two memory families above.

The first gate ran the full list on the six commits over main
`8766d5125`, before main moved: 1138 PASS, 172 FAIL, 26 CRASH, 3
TIMEOUT, 3 EXECFAIL, 4 WARN and 449 TCONF against 1137, 172, 26, 3, 3,
5 and 449 (round 5); getrusage04, mmap18 and splice07 FAIL to PASS.

On main `ff9c61ce0` with the eight commits, against main's own scan of
the same image with the same runner (1144 PASS, 166 FAIL, 27 CRASH, 2
TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF): 1147 PASS, 162 FAIL, 26
CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 449 TCONF. Four rows are better:
mallocstress, mmap18 and splice07 FAIL to PASS, the fixes of this
round, and send02 FAIL to PASS, which fails in main's scans as well
and passes alone. Two rows changed class without a failure appearing
where none was: fanotify13 was killed by the wall clock on both
kernels, at the same step (mke2fs on the loop device), by SIGKILL on
main and by SIGTERM here; msgstress01 passes here with a warning (out
of runtime during forking) and passed on main without one.
Alone, twice on the debug kernel of this tree: fanotify13 ends TCONF
both times (20 cases skipped, AT_HANDLE_FID is not supported), and
msgstress01 passes with the warning once and is killed by the clock
once. msgstress01 read WARN, FAIL (killed by the clock), PASS and WARN
in the four full scans kept on this host that carry it (round 5, the
first gate of this round, main's scan of the day and this one): it
forks two children per message queue, and the fork phase can use up
its runtime. It is in the open list.

## The gate

The first gate ran on the six commits over main `8766d5125`, before
main moved: the builds of the three architectures, the boots, the
unit suites and the full LTP list (1138 PASS, 172 FAIL, 26 CRASH, 3
TIMEOUT, 3 EXECFAIL, 4 WARN and 449 TCONF against 1137, 172, 26, 3, 3,
5 and 449; getrusage04, mmap18 and splice07 FAIL to PASS). Its
performance part is superseded by the one below. Main then took the
truncate, write-back and stack release round (`ff9c61ce0`); the eight
commits were put on top of it without a conflict, and the gate ran
again on that tree.

Builds of x86_64 (debug and release), riscv64 and aarch64, rc 0
each; the minimal-system boot of the debug kernel at 2G; the riscv64
regression boot with rc 0; the unit suites and the full LTP list as
above.

The performance part of the first gate, on the tree before main moved
and beside main `8766d5125`'s release kernel: Tier 1 with one row out
of band (`fork_per_s` 0.05 against 0.07 ± 0.01, the row that counts one
to four forks in its window) and Tier 2 with one row outside the band
in its one pair (write+fsync 7943 against 6475 µs). It is superseded
by the following.

Tier 1, the release kernel of the tree that lands, three quiet boots.
The first read 25 of the 26 rows in band (banners 1, panics 0, TERM 6,
REFUSED 0, tick 100/s on both CPUs, syscalls 8395/s, idle 97.2 %,
context switches 3239/s, free memory 1594 MB, null 63 ns, read 378 ns,
write 68 ns, nanosleep of 1 ms p99 1.042 ms) and
`op_clock_gettime_avg_ns` at 111 ns against 85.5 ± 17.1. By the
rerun-once rule Tier 1 was taken again: clock_gettime 83 ns, in band;
the rerun's own row out of band was `syscalls_per_s` at 5333 against
7067 ± 1413, the boot in which the services start late (5313 and 5411
were read on trees without this round). The third boot passed all 26
rows (syscalls 8001/s, clock_gettime 79 ns, null 69 ns, read 388 ns,
write 68 ns, TERM 8). Main's own gate of the day read clock_gettime at
108 ns on its first boot and 84 on the rerun.

Tier 2, pbench, this tree's release kernel beside main `ff9c61ce0`'s
release kernel, one board each, with equal first rows (p1_null 0.050
and p1_clock 0.060 µs on both): 29 rows, none outside ±20 percent
(context switch 0.160 against 0.155 µs, fork+exec 72.6 against 72.8 µs,
fork+exit 40.1 against 40.4 µs, pipe 0.301 against 0.300 µs, mkdir+rmdir
52.8 against 57.0 µs, unlink 21.0 against 20.7 µs, write+fsync 5874
against 6306 µs).

## Still open

LTP starvation does not end: a child pinned to the parent's CPU sends
SIGUSR1 as fast as it can, and the parent handles two million of them.
The same-CPU signal rate is 38 per second here and 326185 per second on
the host (probe `sigrate`). `preempt_check_wake` leaves a woken task
to the incumbent's slice when it last ran less than 0.7 ms ago
(divergence D-14), and a sender that never sleeps holds its slice for
26 ms between two deliveries. The reference preempts when the woken
task has the earliest eligible deadline. The divergence's register
entry names the sched families as passing; starvation is of that
family and does not.

mprotect's walk and the teardown's pieces are changed on x86_64 only;
riscv64 and aarch64 still walk per page.

Tests whose failure is on the test side of the static musl build, or
that need an environment the image does not have: sigwaitinfo01,
sigtimedwait01, rt_sigsuspend01, rt_sigprocmask01, rt_sigaction01,
recvmmsg01, nfs05_make_tree, openfile. Slow without a defect known:
shm_test, ht_affinity, netstress. No verdict from the host (they need
root): fanotify13, pidns05, msync04, madvise08. fallocate05 fills a
file system.

Timing tests fail under the load of another virtual machine on the
host: pselect01 and pselect01_64 failed in the first full scan, which
ran while a probe of this lane was booted, and passed 7 of 8 times
alone and 10 of 10 times run directly in a guest.

msgstress01 passes with a warning or is killed by the clock from scan
to scan: it makes a thousand message queues with a writer and a
reader child each, and the fork phase can use up its runtime budget.
fanotify13 is killed by the wall clock in the full list (at mke2fs on
the loop device) on this kernel and on main, and ends TCONF alone.

Carried from the round before: a page of a program's own text or data
that is dropped comes back as a zero page (the fault handler keys its
file arms on the descriptor number, and exec closes the descriptor);
the three `kprobe` unit tests of aarch64.

`scripts/perf-gate.sh` line 210 reads the count of foreign virtual
machines with `pgrep -c ... || echo 0`: with none running the command
prints `0` twice, the preflight's comparison fails and the preflight
is skipped. Reported, not changed in this round.
