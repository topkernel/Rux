Three differences of the syscall interface found by LTP (a no-follow open, a pipe size, an appending write), and the identity check at syscall entry

Date: 2026-12-23. Worktrees `ltp-small` and `ltp-exec`, five commits on
main `4c7ea6a03` (branch `ltp-open`): one each for the three
differences, one for the probe of the first, and one for the check at
syscall entry. Classes: an open flag dropped on one path of a call; a
size rounded by a rule of our own where the ABI names the reference's;
a position resolved before the rule that governs it could apply; a
check that compared two reads a preemption could pull apart.

## Verdict

**1. `open(link, O_DIRECTORY | O_NOFOLLOW)` on a link to a directory
opened the directory.** An open with O_DIRECTORY takes its own path,
and that path looked the name up without the no-follow flag. The
reference does not follow the link there: `do_open` answers ENOTDIR
with LOOKUP_DIRECTORY, where `open()` without O_DIRECTORY answers ELOOP
(`may_open`). The probe `nofollow` prints what each of nine calls
answers; on the kernel before the fix the two calls with O_DIRECTORY
returned a descriptor, on the host kernel and on the kernel of this
round they answer ENOTDIR, and the seven others answer the same on both
(ELOOP, a descriptor, or a descriptor for the link followed without
O_NOFOLLOW). The removal of a directory tree tells a directory from a
link to one with this call (the `rmobj` of the LTP library): LTP
lchown03, mknod07 and mknodat02 leave a link looping into its parent
directory, walked through it until the path was too long and were
classed WARN for the tree they left behind.

**2. The size a pipe is asked for is rounded as the reference rounds
it.** F_SETPIPE_SZ answered EINVAL for a request below one page and
rounded the rest up to a multiple of the page size. The reference's
`round_pipe_size` grants one page to a request below one page, the
minimum POSIX requires, and a power of two above it; nothing above
`1 << 31` (EINVAL). LTP pipe2_04 asks for 0 and reads the page size
back from the other end of the pipe, and stopped with EINVAL.

**3. `pwrite` on a descriptor opened with O_APPEND appends.** pwrite64
handed the caller's offset to the buffered ext4 path and to the direct
path before the appending rule of `File::write_at` could apply: a
write at offset 0 on an appending descriptor overwrote the start of
the file. The reference resolves the position of a write made on an
appending descriptor to the end of the file, whatever offset was
passed (`generic_write_checks`, IOCB_APPEND). LTP pwrite04 and
pwrite04_64 found the file at 2048 bytes where 3072 is required.

**4. The report `CURRENT-LIE` of the check at syscall entry was a
false report of the check.** No task ran under a foreign identity in
sixteen stops under gdb. The check read the CPU number once, then that
CPU's identity slot, then that CPU's stack-owner record, three steps
with interrupts enabled; a task preempted between the second and the
third read and resumed on the other CPU read the first CPU's record
after that CPU had switched to its next task, and reported itself. The
wakeup change of the round before made such moves more frequent:
eighteen lines in eleven runs of LTP dio_sparse. The check now reads
the running task with the one-instruction load of the slot, which needs
no CPU number, and compares the entry frame with that task's own kernel
stack: the frame moves with the task, so a switch cannot part the two
operands. The CPU's two rows are read in the report alone, under a
pin. With the two kernels in turn, eleven boots each: eighteen lines
with the old check, none with this one. The gate read the null call
3 ns slower than on main's kernel; 2 of the 3 ns come from a move of
the code that the new line of the report causes, 1 remains for the
check (The gate).

## How it was found

- The worklist of the LTP scan of the round before: three rows classed
  WARN (`lchown03`, `mknod07`, `mknodat02`) with a cleanup failure in
  their tails, `pipe2_04` with EINVAL at its first request, `pwrite04`
  and `pwrite04_64` with a file two thirds of the size required. Each
  was read in the source of the test and in the reference before a
  line was changed.
- `lchown03` removes a link to `..` with `open(O_DIRECTORY |
  O_NOFOLLOW)`: the library's `rmobj` opens the name without following
  a link to tell whether it removes a directory or a link, and the
  kernel answered with the directory behind the link.
- The identity check: four lines in the scan of the round before,
  printed by `dio_sparse`, `dio_truncate` and `ftest03`. The stops
  under gdb that settled it are in the report of that round
  (`docs/test/2026-12-19-wakeup-preemption-pid-width-kprobe-and-image-records.md`,
  Still open).

## The changes

- `fs/vfs.rs`: `file_opendir` takes the lookup flags from O_NOFOLLOW as
  `file_open` does; the check that follows, that the inode is a
  directory, answers ENOTDIR for the link.
- `fs/pipe.rs`: one function, `round_pipe_size`, on the reference's
  rule.
- `syscall/io.rs`, `fs/file.rs`: an appending descriptor takes the
  generic way; `write_at` hands the ext4 backend its sentinel,
  `u64::MAX`, which the backend resolves to the end of the file under
  its own lock, as the plain write does, so that two appending writers
  cannot pick the same offset.
- `kernel/src/tests/open_nofollow.rs` (links to a directory and to a
  file, with and without O_DIRECTORY, and the link followed without
  O_NOFOLLOW), `kernel/src/tests/pipe_size.rs` (the table of the
  rounding, and the size set at one end read at the other),
  `kernel/src/tests/pwrite_append.rs` (the write lands at the end, the
  first byte stays, and without O_APPEND the offset is where the bytes
  go).
- `userspace/probes/probes.tar.gz`: `test/nofollow.c`.
- `syscall/dispatch.rs`: the check of the identity at entry, as in
  Verdict 4; the CPU's rows are read in the report alone, under a pin.
  No unit test: the condition needs a task preempted inside four
  instructions, and the test is the eleven boots of dio_sparse.

## Verification

- The probe `nofollow` on the host kernel and on the kernel of this
  round: the same nine answers.
- The open, fcntl, pipe, pwrite and link families of LTP (117 tests),
  twice on each kernel in turn, the kernel of this round against the
  kernel of main `4c7ea6a03`: 108 PASS, 5 FAIL and 4 TCONF against 102
  PASS, 8 FAIL, 3 WARN and 4 TCONF, the same in both runs of each. The
  rows that changed: `lchown03`, `mknod07` and `mknodat02` from WARN to
  PASS; `pipe2_04`, `pwrite04` and `pwrite04_64` from FAIL to PASS. No
  other row differs.
- The unit suites of the three architectures on the final tree:
  x86_64 3573 of 3573, riscv64 3674 of 3674, aarch64 3403 of 3403 (the
  counts of the round before plus the 44 checks of the three new tests
  on each architecture).

## The gate

The gate ran once, on the tree of the five commits (`d9967a567`), and
that tree is the one merged.

- Builds: x86_64 debug and release, riscv64, aarch64, rc 0. The minimal
  image boots with 2G; the riscv64 regression boot is clean.
- Unit suites: x86_64 3573 of 3573, riscv64 3674 of 3674, aarch64 3403
  of 3403.
- Probes on the debug and on the release kernel: `selfdiscard` PASSED;
  `nofollow` the same nine answers as on the host kernel.
- LTP over the full list (1,795 tests): 1158 PASS, 157 FAIL, 26 CRASH,
  3 TIMEOUT, 3 EXECFAIL, 1 WARN, 0 POISON, 447 TCONF, against 1151,
  150, 26, 2, 3, 4, 0, 459 on main `4c7ea6a03`. Nine rows changed for
  the better: the six of this round (`lchown03`, `mknod07`, `mknodat02`,
  `pipe2_04`, `pwrite04`, `pwrite04_64`) and `rename11`, `renameat01`
  (their cleanup makes the same open), all seen in both runs of the
  families below. One row changed for the worse, `clock_gettime01`, a
  precision row that passes alone twice on each kernel: a host table of
  mine was running at that minute. The nine `fanotify14` to `fanotify23`
  rows behind `fanotify13` answer rc 6 with no output because the runner
  stopped `fanotify13` at its 30 s limit, after `fallocate05` had filled
  the root file system (each of them passes alone, twice, on each
  kernel); on main's scan `fanotify13` reached its TCONF first.
- Tier 1: 24 of 26 rows in band on the first boot; `op_clock_gettime`
  read 121 ns against a band of 85.5 ± 17.1 ns (the row has two levels
  on this host, about 80 and about 110). The isolated rerun: 24 of 26,
  `op_clock_gettime` 80 ns in band, `syscalls_per_s` 5430 (band 7067 ±
  1413) and `fork_per_s` 0.03 (band 0.07 ± 0.01) out of band while the
  patrol's 8-CPU VM was up. A third boot, in the afternoon: 23 of 26,
  `op_clock_gettime` 82, `ctxt_per_s` 2409 (band 3446 ± 689; 3111 and
  3045 on the two boots before), `fork_per_s` 0.10 (0.07 before),
  `op_null` 81 (band 67 ± 13.4; 73 and 67 before). The three rows that
  moved move between two boots of one kernel here; no change of this
  round touches what they count. The board of main's kernel taken for
  comparison that afternoon is not kept beyond its header, so main's
  rows are not quoted.
- Tier 2, three pairs. Outside 20% in the first pair:
  `p5c_stream_write` 0.331 against 0.791 µs, `p5f_stream_dwait` 0.341
  against 0.561, `p5e_child_spin` 0.321 against 0.260 (faster); the
  second pair clean; the third: `p4_fork_exec` 73.9 against 111.5 µs,
  `p5a_pipe`, `p5b_dgram_send`, `p5b_dgram_recv_peek`,
  `p5c2_stream_send`, `p5c_stream_write` between 1.5 and 2.8 times
  slower, `p6_getdents` and `p6_mkdrmdir` 22 to 24% faster. Eight
  boards of this tree's kernel taken later, in turn with main's:
  `p5c_stream_write` 0.342 against 0.335, `p5a_pipe` 0.331 against
  0.283, `p5b_dgram_send` 0.697 against 0.666, `p4_fork_exec` 76.5
  against 73.0: the two slow pairs were host load.
- The stock OH image: three boots of each kernel, six at the lock
  screen, no panic.

**The null call.** `p1_null` read 0.040 µs on main's kernel and 0.050
on this one in all three pairs (means over the million calls 0.044,
0.045, 0.045 against 0.049, 0.048, 0.049): about 3 ns a call. Before
the form of the check was changed again, four other builds of this tree
were measured beside it, eight boards each in turn with main's kernel
and with this tree carrying the old check (one board is about 50 s;
the spread of one board is ±0.002 µs, the effect looked for 0.003).

| Kernel | Mean of `p1_null` over the boards (µs) | Wall per call (ns) |
| --- | --- | --- |
| main `4c7ea6a03` | 0.0440 to 0.0446 | 51.2 to 52.2 |
| this tree, the old check | 0.0441, 0.0442 | 51.7 |
| this tree, the check of this round | 0.0476 | 55.4 |
| the same check without the load of the task's stack bottom | 0.0473 | 54.9 |
| the running task from the slot, the record read by CPU number | 0.0478 | 55.4 |
| the old check, the CPU number read once more after the record | 0.0467 | 54.4 |
| the record read under `percpu::pin()` (three boards) | 0.054 to 0.055 | 61 to 63 |
| the old check, and 80 bytes of a function nobody calls in front of `schedule_mode` | 0.0462 | 54.1 |

The first three changed checks cost the same 3 ns although their check
blocks share little (the second does not even load the task), and the
last two, which keep the old check's two loads by CPU number, cost it
as well. The symbol tables of the builds say why. With one code
generation unit and LTO, the new line the report prints changes what is
inlined into `schedule_mode`, which comes out 80 bytes longer; the
3,587 functions after it, the whole of the syscall body with
`syscall_handler_inner` and every `sys_*`, sit 80 bytes further in each
of those builds, and the 339 before it do not move. The last row of the
table is the test of that: the old check, and an uncalled function of
80 bytes placed so that the same 3,587 functions sit at the addresses
of the builds above. It reads 0.0462 µs a call and 54.1 ns of
wall: with the old check and no change to any instruction of the path,
the same tree is 2 ns slower once its code sits 80 bytes further.

So 2 of the 3 ns are not the price of the check: they are the price
of the move, and the old check pays them once the code sits where the
new builds put it. The 1 ns that remains (0.0462 against 0.0476 µs,
54.1 against 55.4 ns of wall) is left to the change itself, in
`trap_handler` or in the check; it was not separated further. That the
null call of this kernel costs 44 ns with the syscall body at one
address and 46 ns with it 80 bytes further is a property of the kernel
that this change exposes; it is left open below. The form of this round
is kept: it is the one that needs no CPU number, so no sample can be
stale (the pin costs 9 ns; the CPU number read twice still lets through
a task that moves to another CPU and back between the two reads).

## Still open

- The null call depends on where the code sits: 80 bytes in front of
  `schedule_mode`, in front of the whole of the syscall body, cost it
  2 ns (about 5%). A hot sequence of the path is placed badly at one of
  the two addresses, or well at the other; which one was not looked
  for. Every change that grows a function before the syscall body moves
  that price.
- The check runs on every syscall in every configuration (one `%gs:`
  load and a load of the task), as a hunting instrument of a class that
  the single identity slot has made unrepresentable; whether it stays
  is a decision to take.
- `open11`, `open13`, `openat04`, `readlink03` and `readlinkat02` fail
  on the kernel of this round and on main's.
- On the in-memory backends the position of an appending write at an
  offset is the size read before the write: two appending writers of
  one such file can take the same position there. The plain write of
  those backends was not examined.
- `scripts/percpu_gate.py` does not see the shape the check had, a CPU
  number passed to helpers that do the indexing. The script reports
  three sites in `fs/procfs/stat.rs` that were on main before this
  round.
