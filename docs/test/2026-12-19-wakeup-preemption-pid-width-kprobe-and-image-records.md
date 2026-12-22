A wakeup held back by the wakee's measured wait, a pid read in 64 bits, a kprobe context that lost its first argument on aarch64, and the records of an exec image

Date: 2026-12-19. Worktrees `ltp-starve`, `ltp-small` and `ltp-exec`
(branch `ltp-exec` carries the six commits), six commits on main
`45b2e3222`: `95a1ff594`, `72ecef46e`, `8f0766bb9`, `c95174443`,
`e8dc39e1d` and `2f153389a`. Classes: a decision that put a runnable
task off without a bound on how long; an argument read wider than its
type; a table of offsets that drifted from the frame it describes; a
record that named a source the fault could not read.

## Verdict

**1. A wake that found no idle CPU is decided by the vruntime
comparison alone (`95a1ff594`).** `preempt_check_wake` held back a
fair-class wakee that had last run less than one wakeup granularity
earlier (design divergence D-14): no busy CPU was poked, and the wakee
ran only when its incumbent reached a scheduling point in its favor.
Two tasks that wake each other on one CPU do not get there: in the
probe `sigrate`, where a parent and the child that signals it are
pinned on one CPU, the parent handled 1204 of 200,000 signals in 30 s
(40 a second) on main and all 200,000 in 2.711 s (73,766 a second)
with the gate gone; the host kernel handles 326,185 a second. LTP
`starvation`, children waiting for each other's wakeups with every CPU
taken, was killed by its time limit on both runs on main and passes on
both runs now. The comparison that remains is the existing
`check_cfs_preempt`: the wakee preempts the first CPU it may run on
whose task carries more than one granularity of vruntime on it. The
rule the reference applies today (`pick_eevdf(cfs_rq) == pse`) was
measured in the same experiment and not taken: it passes `starvation`
as well and costs 18 to 26 percent on `p2_ctxsw` and 10 to 27 percent
on `p5a_pipe` over two boards each. D-14 is closed in
`docs/architecture/design-divergences.md`.

**2. The pid argument of the scheduler syscalls is read in 32 bits
(`72ecef46e`).** `pid_t` is a 32-bit argument; the negative-pid check
of `sched_setscheduler`, `sched_getscheduler`, `sched_setparam`,
`sched_getparam`, `sched_setattr`, `sched_getattr` and
`sched_rr_get_interval` read the whole 64-bit register. A caller that
passes -1 the way a raw `syscall()` does leaves 0x00000000ffffffff in
the register, which is not negative in 64 bits: the lookup of pid
4294967295 answered ESRCH where the reference and the ABI answer EINVAL.
LTP sched_getparam03, sched_setparam04 and sched_rr_get_interval03 pass
(they failed with `invalid pid expected EINVAL: ESRCH` and pass on the
host kernel). Unit rows call the seven entry points with both forms of
-1 and expect EINVAL before any argument pointer is looked at. The
rows run on x86_64 and riscv64; the aarch64 unit suite skips the whole
scheduler syscall group (its first call wedges in the port's context
switch, a note older than this round).

**3. A static kprobe fire gave 0 as the first argument on aarch64 and
kept the pc in the slot of sp (`8f0766bb9`).** The context a kprobe
program reads is the trap frame, and the kprobe path places its fields
by a table of offsets per architecture. The aarch64 column of that
table put the program counter at 31 * 8, the slot of the stack pointer
(the frame keeps `regs[31]`, then `sp`, then `pc`). A fire of a static
site handed the builder six (offset, value) entries, the ones of the
arguments it was not given left at (0, 0): offset 0 is `x0` on
aarch64, the first argument, so a program attached to a static site
read 0 there and its real argument nowhere. On x86_64 the unused
entries wrote over `r15`, which the context keeps zero, and on riscv64
over `epc`, which the pc then replaced; the pc offset was right on
both. The unit tests could not see either: they read the first
argument at 112, the offset of `rdi` on x86_64, and at 80 on every
other architecture, and three of them failed in each aarch64 unit
suite, on main as well. Now the fire hands the builder the arguments
it was given alone, the pc goes to slot 32 * 8, the tests take their
offsets from the table, the table is checked against the frame with
`offset_of!` on `PtRegs` of each architecture, and one more program
reads back the pc and two arguments of a single fire. The three tests
pass and the new row runs on the three architectures.

**4. An image segment is a file record over its file data and an
anonymous record over the rest (`c95174443`), and a fault reads a file
record through the file it keeps (`e8dc39e1d`).** The reference maps a
loadable segment as two mappings: `elf_map` over the pages that hold
the segment's file data, `set_brk` over the pages up to the end of its
memory size. One file record covered the whole segment here, and the
fault paths read a file record only through a descriptor number, which
an exec image does not carry (the image is open for the exec, not in
the new image's descriptor table). A page of the program's own image
dropped by madvise(MADV_DONTNEED) came back as a zero page: the probe
`selfdiscard` faulted on main at its first call into a discarded text
page (SIGSEGV on a zero page, `add %al,(%rax)` with a zero register),
and initialized data read as zeros. Now the fault reads the file record
from the pinned file, and the part beyond the file data is an
anonymous record. `selfdiscard`'s four checks (a text page, a page of
initialized data it has modified, a page of the zero-filled part it has
written, and the page where a segment's file data ends) print the same
on this kernel as on the host kernel. The image is still copied into
private frames at exec; what changes is what a dropped page is read
back from.

## How it was found

**The wakeup gate.** `starvation` was the last test of the scheduler
families killed by its time limit in every full scan (class FAIL,
`TBROK: Test killed! (timeout?)`), and it passes on the host kernel.
The test forks children that burn CPU and wait for each other; with
every CPU taken, each wake finds no idle CPU and reaches
`preempt_check_wake`. The fair arm had two steps: a gate on the wakee's
measured wait (at least one wakeup granularity since it was last
picked), then the vruntime comparison. The probe `sigrate` was written
to hold everything else still: a parent and one child on CPU 0, the
child sending SIGUSR1 in a loop, the parent's handler counting. On main
the parent handled 40 signals a second: one run per 25 ms. Three
kernels were built from the round-7 tree: main's (`r7`), the gate
removed (`V1`), and the reference's rule in the gate's place (`V3`).
The probe read 32 to 40 a second on `r7`, 73,766 on `V1` and 73,494 on
`V3`; LTP `starvation` and the scheduler and sleep families (120 tests)
were run twice on each: `starvation` FAIL, FAIL, PASS, PASS, PASS,
PASS, every other result the same on the three kernels apart from
`select02` (FAIL on three of six runs, on `r7` and `V1`, and failing on
the host kernel too) and the timer samples of `pselect01` and
`pselect01_64` (one failed run on `V3` in each of the two
runs on the debug kernels; on the release kernels, three runs each,
`r7` 5 of 6 PASS, `V1` 6 of 6, `V3` 5 of 6. The runner keeps the tail
of a test's output only, so the failing sample is not in the logs;
apart from it, one sample of 1 s overshot by 9.7 ms on each of the
three kernels without failing its run). The decision came from pbench:
six Tier 2 boards on a host without another session's virtual machine,
two per kernel, `p1_null` and `p1_clock` equal on all six (0.050 and
0.060 µs).

| row (µs) | r7a | v1a | v3a | r7b | v1b | v3b |
|---|---|---|---|---|---|---|
| p2_ctxsw | 0.155 | 0.155 | 0.195 | 0.165 | 0.150 | 0.195 |
| p5a_pipe | 0.301 | 0.301 | 0.330 | 0.301 | 0.301 | 0.381 |
| p5b_dgram_send | 0.671 | 0.671 | 0.541 | 0.662 | 0.681 | 0.591 |
| p4_fork_exec | 73.7 | 74.3 | 75.7 | 74.4 | 75.5 | 77.7 |

`V1` is within ±20 percent of `r7` on every row of both boards but the
filesystem rows `p6_mkdrmdir` and `p6_unlink`, which vary by 43 and 56
percent between the two boards of `r7` itself.

**The pid width.** Three tests of the scheduler families failed with
the same line and passed on the host kernel. LTP passes the pid through
`syscall()`, which takes `long` arguments: -1 arrives as
0x00000000ffffffff in the register. The seven checks read `args[0] as
i64`.

**The kprobe context.** The aarch64 unit suite of the first pass of
the gate failed three tests (`bpf: kprobe lastval captured arg0` and
the two parity cells), which fail on main as well. Their programs read
the first argument at offset 80, where riscv64 keeps `a0`; the first
correction took the offset from the kprobe path's own table, 0 on
aarch64, and the tests still failed, reading 0. A diagnostic program
of one run, not kept, copied the words of the context a fire delivers
into a map. Through a hand-built context every offset read back the
value put there; through `fire_static("rux:uname", [0x1234, 0x5678])`
offset 8 read 0x5678, offset 248 read the site's pc and offset 0 read
0. `fire_static` fills six entries and hands all six to the builder;
the four it does not fill are (0, 0), and the builder writes each
entry's value at its offset. The pc at 248 was the second error of the
same table: 248 is the slot of `sp`.

**The image records.** The probe `textdontneed` drops the page of one
of its own functions and calls it; on main the call faulted at address
0 (`segfault at 0x0`, the instruction on a zero page). The segment was
a file record by type only: `/proc/<pid>/maps` printed the path from
the pinned file, and the fault path asked for a descriptor number.
`selfdiscard` was written to cover text, initialized data, the
zero-filled part and the page where a segment's file data ends, and to
print the records of the image.

## The changes

- `kernel/src/sched/sched.rs`: the fair arm of `preempt_check_wake`
  calls `check_cfs_preempt` alone.
- `kernel/src/syscall/sched.rs`: seven negative-pid checks read the
  pid as the 32-bit value it is. `kernel/src/tests/syscall_sched.rs`:
  fourteen rows.
- `kernel/src/bpf/kprobe.rs`: `fire_static` hands the builder the
  entries of the arguments it was given; the aarch64 `PC_OFF` is
  32 * 8. `kernel/src/tests/bpf.rs`: the argument offsets come from
  the layout table; every offset of the table (context size, six
  arguments, pc, return register) is compared with `offset_of!` on the
  architecture's `PtRegs`; a program attached to the `uname` site
  combines the pc and two arguments of one fire.
- `kernel/src/process/exec.rs`: `add_segment_records` adds the two
  records of a segment of the main image or of the interpreter, with
  the segment's protection on both; the file record keeps its offset
  and pins the file. `kernel/src/arch/unsafe.rs`: the three fault paths
  look the pinned file up for every file record and read from it when
  the record keeps a file or names a descriptor (`reads_file`); a
  fault at or past the end of the file still raises SIGBUS for such a
  record. `kernel/src/tests/exec_segments.rs`: five segments added to a
  real address space, the record tree checked (ranges, types,
  protection, offset, pages charged).
- `userspace/probes/probes.tar.gz`: `test/selfdiscard.c`.

## Verification

- `sigrate`: 1204 of 200,000 in 30.008 s on main; 200,000 in 2.711 s
  with the gate gone.
- LTP `starvation` alone, through the scan runner, two runs per kernel:
  main FAIL, FAIL; `V1` PASS, PASS.
- The scheduler and sleep families, 120 tests, two runs per kernel:
  PASS 95 and 96, FAIL 9 and 8, CRASH 4, TCONF 12 on main; PASS 96,
  FAIL 8, CRASH 4, TCONF 12 on `V1`, both runs.
- LTP sched_getparam03, sched_setparam04 and sched_rr_get_interval03
  on the kernel of this round, two runs: PASS both times.
- `selfdiscard`: SIGSEGV on a zero page on main; on the kernel of this
  round `text page 402000: before 22 after 22 ok`, `data page 4b5000:
  after discard 22 ok`, `bss page 4ba000: after discard 0 ok`, and
  for each of the four loadable segments `its N bytes of file data in
  page X equal the file`, the byte past them 37 for the writable
  segment, which is what the host kernel prints. In the second pass of
  the gate the probe passed on the debug kernel and on the release
  kernel.
- The exec, fork, clone, mmap, madvise, mprotect, mremap, mincore,
  msync, brk, ptrace, mlock, memfd, pidfd and related families (195
  tests) on the kernel with the image change: 151 PASS, 26 FAIL, 17
  TCONF, 1 WARN against the rows of the same tests in round 7's full
  scan, one worse (`madvise02`, killed by the 30 s clock while three
  unit suites ran beside it) and none other; alone, three runs: PASS,
  PASS, PASS.
- The unit suites on the final tree: x86_64 3500 of 3500, riscv64
  3601 of 3601, aarch64 3330 of 3330. Main `98626ae93` in the same
  gate of its own round: 3479, 3580, and 3321 with the three kprobe
  tests failing.
- The stock OH image, eight CPUs, KVM. The kernel of this round beside
  main, six boots of 120 s each, alternating: all twelve reached the
  lit screen (the boot animation's 101 atomic commits by 5.5 s, one
  page flip, eight version probes), with one kernel banner and no
  panic on any. The only segment faults outside the image's own
  `usb_host` were three lines of `telephony` on the third boot of
  main. Before that series one boot of 180 s of the kernel with the
  image change alone had stayed black after its first frame, with a
  service crashing on its guard page every 6.5 s from 109 s on; ten
  boots of the kernels with the image change since (two of 90 s with
  the records split alone, two of 90 s with the split and the fault
  change, six of 120 s with the whole round) did not show it again,
  and main was booted eight times in the same comparisons and was lit
  each time. That series was taken on main `1d8a39512`; the boots after
  the rebase are in The gate.

## The gate

The gate was taken four times: first on main `1d8a39512` with the
commits of the round as they stood before main moved, then on main
`98626ae93` after the rebase, the kprobe commit replaced by the fix;
then, main having moved twice by kernel changes of other lanes, once
more on `daa400730` (the persistent-log flush) and once more on
`45b2e3222` (the sleeping mutex), the tree that was merged. The numbers
of the second pass are below; the third and the fourth pass follow
them. Between the second and the third pass the round was rebased onto
`a1856514b`, five commits of scripts and documentation: the kernel
sources of the rebased tree were identical to the gated tree (an empty
`git diff` over `kernel/`, `userspace/probes/` and `scripts/test/`), and
on it the builds of the three architectures passed, the x86_64 minimal
system booted at 2G and the riscv64 boot check passed.

- Builds of x86_64 (debug and release), riscv64 and aarch64; the
  minimal system at 2G; the riscv64 boot check. The first boot of the
  2G system printed nothing and exited within 4 s (Still open); twenty
  further boots of the same binary print the 102 lines with the probe
  at 0.3 s.
- The unit suites: x86_64 3500 of 3500, riscv64 3601 of 3601, aarch64
  3330 of 3330.
- `selfdiscard` on the debug kernel and on the release kernel: PASSED.
- The full LTP list (1795 tests) on the private image copy with the
  `-I` runner: 1148 PASS, 161 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 4
  WARN, 1 POISON, 449 TCONF, against round 7's scan of main (1147, 162,
  26, 3, 3, 5, 0, 449). Better: `starvation`, `sched_getparam03`,
  `sched_setparam04` and `sched_rr_get_interval03` from FAIL to PASS,
  `msgstress01` from WARN to PASS. Worse: `ftest07`, in flight when one
  chunk of the list stopped for 240 s (the runner parked it as POISON
  and took the rest of the list on a new boot), and `pselect01`,
  `pselect01_64` and `select02`. Alone, twice each, on the kernel of
  this round: the eight `ftest` tests of the list PASS in both runs;
  `pselect01` and `pselect01_64` PASS in both; `select02` PASS, FAIL
  (its failing sample fails on the host kernel too). The eight `ftest`
  tests alone on main's kernel: PASS in both runs as well. A stall of
  the same family was seen in the scan of main's own round (`ftest02`
  and `ftest05`, on main's kernel too); what stops them is not known
  and is Still open.
- The first pass, on main `1d8a39512`: 1149 PASS, 161 FAIL, 26 CRASH, 3
  TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF against the same scan of
  round 7, better in the same five rows and worse in `getrusage04`,
  `pselect01` and `select02`; alone, three runs each: `getrusage04`
  PASS three times, `pselect01` PASS, PASS, FAIL, `select02` PASS, PASS,
  FAIL.
- Performance, the default release kernel with the stock tools. Tier 1,
  one quiet boot (no other virtual machine on the host when it
  started): 26 of 26 rows in band. One banner, no panic, no OOM, no
  exit of init. Scheduler census TERM 6 (band 7 ± 2), REFUSED 0. Tick
  100.0 a second on both CPUs. Syscalls 8104 a second (7067 ± 1413),
  idle 98.0 percent (at least 91.3), context switches 3042 a second
  (3446 ± 689), timer interrupts 455 a second (451 ± 90), no reclaim
  (at most 0), MemFree 1599 MB (at least 1441). In-kernel durations:
  null call 68 ns (67 ± 13.4), clock_gettime 83 ns (85.5 ± 17.1), read
  393 ns (383 ± 76.6), write 67 ns (68.5 ± 13.7), nanosleep of 1 ms p99
  1.065 ms (1.0855 ± 0.2171). The first pass had 25 of 26 rows in band
  (clock_gettime 111 ns); this pass is the rerun the rule asks for.
  Tier 2, pbench medians in µs against main `98626ae93` (the release
  kernel of that tree), three interleaved pairs:

| row | round8b | main8b | round8b2 | main8b2 | round8b3 | main8b3 |
|---|---|---|---|---|---|---|
| p1_null / p1_clock | 0.05 / 0.06 | 0.05 / 0.06 | 0.05 / 0.06 | 0.05 / 0.06 | 0.05 / 0.07 | 0.05 / 0.06 |
| p2_ctxsw | 0.155 | 0.155 | 0.165 | 0.175 | 0.150 | 0.165 |
| p4_fork_exec | 77.9 | 77.5 | 76.9 | 73.8 | 74.9 | 75.0 |
| p4_fork_exit | 42.4 | 41.3 | 41.7 | 41.3 | 41.5 | 41.0 |
| p5a_pipe | 0.310 | 0.301 | 0.220 | 0.301 | 0.310 | 0.311 |
| p5b_dgram_send | 0.681 | 0.561 | 0.671 | 0.691 | 0.691 | 0.691 |
| p5e_child_spin | 0.351 | 0.260 | 0.260 | 0.350 | 0.331 | 0.331 |
| p6_append | 0.631 | 0.761 | 0.641 | 0.631 | 0.651 | 0.651 |
| p6_mkdrmdir | 46.0 | 32.1 | 37.8 | 36.7 | 32.5 | 43.6 |
| p6_unlink | 9.93 | 10.78 | 9.87 | 9.93 | 10.16 | 10.61 |
| p6_write_fsync | 6326 | 5831 | 6332 | 6141 | 6748 | 5902 |

  Of the 29 rows, the first pair has three slower than main by more
  than 20 percent (`p5b_dgram_send` 1.21×, `p5e_child_spin` 1.35×,
  `p6_mkdrmdir` 1.43×) and one faster (`p6_append`); the second pair,
  with `p1_null` and `p1_clock` equal, none slower and two faster
  (`p5a_pipe` 0.220 against 0.301, `p5e_child_spin` 0.260 against
  0.350); the third pair, `p1_clock` 0.07 against 0.06, none slower and
  one faster (`p6_mkdrmdir` 32.5 against 43.6). No row is slower in two
  pairs, and each of the three reverts in a later pair: the pipe and
  socket rows take one of two values with the placement of their two
  tasks, and the two filesystem rows vary by 40 percent between boards
  of one kernel. In the first pass, against the board of main
  `1d8a39512`, none of the 29 rows was outside 20 percent.
- The stock OH image after the rebase: the kernel of this round beside
  main `98626ae93`, six boots of 120 s each, alternating. All six
  reached the lit screen (the boot animation's 101 atomic commits at
  5.5 s, one page flip, eight version probes, the last screendump lit
  to 100 percent), with one kernel banner, no panic, no out of memory
  and no segment fault on any. The serial log has 225, 224 and 224
  lines on this kernel and 225, 224 and 208 on main's. No `CURRENT-LIE`
  line in any of the six.

The third pass, on main `daa400730` (the kernel of the round on a main
that had gained the persistent-log flush of another lane):

- Builds of the three architectures, the minimal system at 2G, the
  riscv64 boot check; the unit suites x86_64 3520 of 3520, riscv64 3621
  of 3621, aarch64 3350 of 3350; `selfdiscard` PASSED on the debug and
  on the release kernel. The first boot of the 2G system printed its
  102 lines with no panic, but the marker of the probe carried no time;
  five further boots of the same binary show the probe at 0.3 s.
- The full LTP list: 1149 PASS, 161 FAIL, 27 CRASH, 2 TIMEOUT, 3
  EXECFAIL, 4 WARN, 0 POISON, 449 TCONF, against the second pass
  (1148, 161, 26, 3, 3, 4, 1, 449). Better: `ftest07` from POISON to
  PASS; `pselect01`, `pselect01_64` and `select02` from FAIL to PASS.
  Worse: `clock_gettime01`, `getrusage04` and `send02` from PASS to
  FAIL; alone, twice on each kernel, this one and main's, all three
  PASS in every run. `fanotify13` was killed with 137 instead of 143:
  the same stall.
- Tier 1: 24 of 26 rows in band. Out of band: `fork_per_s` 0.10
  (0.07 ± 0.01) and clock_gettime 115 ns (85.5 ± 17.1).
- Tier 2 beside main `daa400730`, three interleaved pairs, the
  calibration rows equal in all six boards. The first two pairs have
  no row outside 20 percent. The last board of the series is slower by
  19 to 31 percent on its fork, pipe and datagram rows
  (`p4_fork_exec` 94.6 against 72.0 µs, `p4_fork_exit` 52.4 against
  40.1, `p5a_pipe` 0.391 against 0.301, `p5b_dgram_recv_peek` 0.822
  against 0.681); the fourth pass repeats the measurement.
- The stock OH image beside main `daa400730`: all six boots at the lit
  screen, no panic, no segment fault, no `CURRENT-LIE` line.

The fourth pass, on main `45b2e3222` (the kernel of the round on a main
that had also gained the sleeping mutex of another lane; the tree that
was merged):

- Builds of the three architectures, the minimal system at 2G, the
  riscv64 boot check; the unit suites x86_64 3529 of 3529, riscv64 3630
  of 3630, aarch64 3359 of 3359; `selfdiscard` PASSED on the debug and
  on the release kernel.
- The full LTP list: 1151 PASS, 150 FAIL, 26 CRASH, 2 TIMEOUT, 3
  EXECFAIL, 4 WARN, 0 POISON, 459 TCONF, against main's own scan of
  the same main (1147, 163, 26, 3, 3, 4, 0, 449; the report of the
  sleeping-mutex round). Nothing is worse. `fanotify13`, killed after
  its first tmpfs mount in every earlier scan, ended by itself with
  TCONF; the nine fanotify tests after it, which in every earlier scan
  ended with the exit status 6 and printed nothing, ran and answered
  TCONF (`fanotify not configured in kernel`: this kernel has no
  fanotify).
  The four lines of `CURRENT-LIE` of the scan are in `dio_sparse`
  (Still open).
- Performance, the default release kernel with the stock tools. Tier 1,
  first boot (no other virtual machine on the host when it started): 24
  of 26 rows in band, clock_gettime 107 ns (85.5 ± 17.1) and
  `fork_per_s` 0.03 (0.07 ± 0.01) out of band. The rerun, which the rule
  asks for: 26 of 26. One banner, no panic, no OOM, no exit of init.
  Scheduler census TERM 6, REFUSED 0. Tick 99.5 a second on both CPUs.
  Syscalls 7968 a second, idle 97.3 percent, context switches 3002 a
  second, timer interrupts 454 a second, no reclaim, MemFree 1599 MB.
  In-kernel durations: null call 71 ns, clock_gettime 82 ns, read 388
  ns, write 71 ns, nanosleep of 1 ms p99 1.058 ms. Main's kernel in
  the same hour, between the two boots: 26 of 26 (clock_gettime 89 ns,
  null call 62 ns, read 422 ns, write 73 ns). The clock_gettime row has
  two levels on this host; the report of the sleeping-mutex round has
  the same kernel at 80 and at 109 ns on its day.
- Tier 2 beside main `45b2e3222`, six interleaved pairs: three in the
  gate and three added after it. Four boards of this kernel read
  `p1_null` 0.040 µs where the boards of main read 0.050 (the null
  call of this kernel measures 3 ns shorter: 0.044 against 0.048 µs on
  average); `p1_clock` is equal in every pair but the fifth. No row is
  slower than main in two pairs. Outside 20 percent: in the fifth pair,
  taken while another session's virtual machine was up at the start of
  both boards, six rows of the IPC family (`p5e_child_spin` 2.174
  against 0.341 µs, `p5b_dgram_send` 1.893 against 0.761,
  `p5b_dgram_recv_peek` 1.904 against 0.761, `p5e_stream_send` 0.972
  against 0.371, `p5f_stream_dwait` 0.912 against 0.361,
  `p5c3_stream_wrecv` 0.331 against 0.220); in the fourth pair
  `p6_append` 1.142 against 0.691 µs (0.57 to 0.77 in the other five
  pairs); in the third pair `p6_unlink` 12.6 against 9.7 µs and
  `p7_sleep1ms` 4.264 against 3.518 ms (main's lowest board of the six
  in both rows). `p2_ctxsw` 0.150, 0.140, 0.145, 0.150, 0.165 and 0.150
  against 0.175, 0.175, 0.180, 0.170, 0.180 and 0.175 µs. Fork and exec
  72.7, 74.4, 74.3, 73.5, 77.6 and 73.0 against 73.6, 73.2, 73.5, 73.5,
  83.4 and 73.0 µs; fork and exit 40.1, 40.9, 40.8, 40.5, 44.3 and 40.8
  against 41.1, 40.9, 44.2, 41.0, 47.1 and 40.6 µs. The pipe row 0.291
  against 0.301 µs in five pairs. Write and fsync 6160, 6138, 6201,
  6358, 5981 and 6164 against 6023, 6058, 6068, 6648, 6786 and 6448 µs.
- The stock OH image beside main `45b2e3222`, nine boots of 120 s
  each per kernel, alternating (three pairs in the gate, six added
  after it). Eight of the nine boots of this kernel reached the lit
  screen. One (the fifth) stayed at the boot logo for the whole 120 s
  with the system alive (init's loop every 4 s, no panic, one page
  flip, the animation's 101 atomic commits) and one line the other
  boots do not have: init's report of a child of uid 1089 killed with
  signal 9 at 32 s. That line is the signature of the boots that stay
  at the logo in the logs of the OH stability patrol, where it is in
  88 of 2,818 boots; the patrol works on that class and has a binder
  fix for it in its worktree. All nine boots of main's kernel in the
  same series reached the lit screen. In the three passes of the gate
  together, 21 boots of the kernels of this round beside 21 of the
  mains of the day: 20 and 21 at the lit screen.
- A segment fault of the image's `OS_IPC_1` service at 3.5 s on the
  second boot of this kernel and of `OS_IPC_0` at the same second on
  the fourth (`segfault at 2aaaab1c5648 ip 2aaaadaa1b07` and `segfault
  at 2aaaab1c5258 ip 2aaaab8a1b07`: the instruction address ends in
  the same four digits in both, as after one library mapped at two
  addresses), both boots lit. None in the nine boots of main's kernel
  of this series and none in the six and six of the third pass. The
  patrol's logs hold a segment fault of these two services in 29 of
  2,818 boots, with an instruction address that ends the same way in
  10 of them, on kernels that do not carry the change of this round.
  Not examined here (Still open).

## Still open

- `msgstress01` (1000 queues, a writer and a reader child for each):
  passes with a warning or is killed by the 30 s clock from scan to
  scan on main. In the full scan of the first pass of this round it
  passed; alone on the same kernel, three runs: WARN, FAIL, WARN (`Out
  of runtime during forking`). The test forks two children for each of
  its 1000 queues and the children poll with `usleep(10)`, so about
  2000 tasks are runnable on two virtual CPUs while the fork loop is
  still running. That reading comes from the test's source and its
  output; the fork cost under that load was not measured, and is the
  next thing to measure for this test.
- The minimal system at 2G, first boot of the second pass of the gate:
  the virtual machine printed nothing and exited within 4 s. Twenty
  further boots of the same binary printed the 102 lines with the
  probe at 0.3 s. The first boot of the third pass printed the 102
  lines without the probe's time; five further boots of that binary
  show the probe at 0.3 s. Not reproduced on demand; the cause is not
  known.
- One chunk of the full list stopped for 240 s with `ftest07` in
  flight (above). Alone, the `ftest` tests pass on this kernel and on
  main's. The stalls of the same family that stopped `ftest01` and
  `ftest02` in other scans were traced to a lost wake of the sleeping
  mutex and fixed on 2026-12-23
  (`docs/test/2026-12-19-sleep-mutex-handoff.md`); whether the stall
  seen with `ftest07` here was that one was not examined.
- The check at syscall entry of the task identity against the owner of
  the stack the CPU entered on (`CURRENT-LIE`, `syscall/dispatch.rs`)
  printed five times in the scan of the second pass (in `dio_sparse`,
  `dio_truncate` and `ftest03`) and in no earlier scan. It is a false
  report of the check: no task ran under a foreign identity in any
  capture. The check reads the CPU number, then that CPU's identity
  slot, then that CPU's stack-owner record, three steps with
  interrupts enabled. Sixteen stops under gdb on the build with
  symbols (six under KVM, ten in pure emulation, which reproduces it):
  in every one the task was consistent on the CPU it ran on when it
  stopped, and the CPU number the check had used was the other CPU's.
  The stop that settled the mechanism: the interrupt frame sits on the
  task's stack directly below the check's frame, and the interrupted
  address is the load of the record; the record names the task the
  first CPU switched to; the first CPU's previous-task entry agrees;
  the task's own row on the second CPU is consistent; both CPUs' GS
  bases and their SWAPGS shadows are their own. So a task that is
  preempted between the second and the third read and resumed on the
  other CPU reads the first CPU's record after that CPU moved on, and
  reports itself. The wakeup change of this round makes such moves
  more frequent: two lines a run of `dio_sparse` on this kernel against
  one line in eleven runs on main's. The guard the check had against a
  torn sample, a second read of the slot, is compiled away (the two
  relaxed loads are merged), and against a move to another CPU it could
  not have helped. The check of the round after this one compares the
  frame's address with the running task's own stack, the task read with
  the one-instruction load of the slot: eighteen lines in eleven runs
  of `dio_sparse` with the check of this round, taken in turn with
  eleven runs of the new form, which printed none.
- The segment fault of the image's IPC services at 3.5 s on two of the
  nine boots of the last pass (above): the reading address and the
  mapping it should have had were not captured; the fault is gone with
  the process. The patrol's logs have it on kernels without the change
  of this round, so it is not attributed to this round; nine against
  nine boots do not tell whether the change makes it more frequent.
- The image is still copied into private frames at exec. With the
  records in the reference's shape the copy could go: the pages of the
  file part would be the page cache's, shared by every process that
  runs the image and reclaimable. That is a change to measure on its
  own (exec cost, fork cost, the memory rows of Tier 1), not part of
  this round.
- `/proc/<pid>/maps` prints `[exe]` for the first executable record
  where the reference prints the path (as before this round).
- `mincore` on a page of an exec image reports it not resident: it
  consults the page cache through the descriptor number.
- `sched_tc0`, `sched_tc1`, `sched_tc2`, `sched_tc3`, `sched_tc4`,
  `sched_tc5`, `sched_tc6`, `sched_driver`, `cpuctl_latency_check_task`
  and `cpuctl_latency_test` are script-driven; the runner starts them
  as plain binaries.
- The timer samples of `pselect01` and `pselect01_64` fail one run in
  six on every kernel, main included.
