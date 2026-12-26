A tick of the timer ran no timer sweep now and then, and a timeout that slept in ticks woke one tick late (LTP select02)

Date: 2026-12-24, landed 2026-12-27. Worktree `irqstack` (branch
`oh-memcg-score`), one commit on main `928b833cb`: `d10a7faad` (the probe
`slov` is its own commit). Classes: two grids that had to be one grid (the jiffies and the
tick), and a tick whose work hung on which side of a boundary its
handler read the clock.

## Verdict

**The jiffy grid did not start on a multiple of the tick period.** On
x86_64 the timer interrupt is armed for the multiples of 10 ms of the
clock, and jiffies are derived from the clock as `(now - origin) /
period`. The origin was the clock reading of the first call to that
division: somewhere inside a period of the clock, a different point in
every boot. So every jiffy boundary lay a few microseconds after the
tick's grid point. A tick's handler that read the clock inside those
few microseconds saw the old jiffy, took its interrupt for one that
brought no new jiffy, ran none of the tick's duty and swept no timer.
The timers of that tick expired one tick later.

Both CPUs are armed for the same grid point and either handler can run
the sweep, so a tick was lost when both read the clock early. The rate
followed the origin's offset, and the offset was the boot's own: in
four boots of main 74 of 6150, 117 of 6150, 133 of 3000 and 2 of 450
sleeps of 25 ms ended 0.5 to 10 ms late on a tick's grid point, and
select02 failed in 2 of 8 runs in one boot and 1 of 8 in another. With
the origin on the period's multiple, 0 of 17000 sleeps in four boots,
and select02 passed 8 of 8.

The reference aligns its first jiffy to a multiple of the period
(`tick_init_jiffy_update`: "Ensure that the tick is aligned to a
multiple of TICK_NSEC"). The riscv64 and aarch64 timers had the same
origin rule and take the same change.

## How it was found

1. The full LTP list of the memory controller round (`docs/test/
   2026-12-23-memcg-reclaim-interface.md`) read one test worse than
   main's scan: select02, "slept for too long". Four isolated runs on
   each kernel: main PASS, FAIL, PASS, PASS; the tree FAIL, PASS, FAIL,
   PASS. By hand, eight runs on each kernel from the shell of the LTP
   image: 1 failed on main, 7 on the tree. The sub-test that fails is
   the 25 ms one.
2. A 25 ms `select` sleeps in three slices of one jiffy and one precise
   wake at the deadline (`poll_sleep_slice`). The probe `slov` (the
   archive) sleeps the list of select02's durations and prints every
   late wake with its times. In the quiet boots the durations up to
   10 ms (the precise wake alone) were late twice in 1500 sleeps of
   1 ms on main and never on the fix; the 25 ms one was late in 1 to 5
   percent of the sleeps on main, and all but two of those wakes ended
   on a grid point of the tick, 14 to 68 us after it. So the late one
   was a jiffy slice.
3. A trace with `timer:timer_expire_entry` over a 25 ms loop showed
   ticks that carried a jiffy timer and no expiry: 9 in 11.9 s on main.
   The jiffy column of the same events put the origin of that boot at
   0.1400115 s (1634 events after the first 0.45 s agree with it to the
   microsecond): 11.5 us after the multiple of the period.
4. A first fix went the wrong way. The re-arm at the interrupt's exit
   was changed to name the grid point after the interrupt's own reading
   alone (an interrupt delivered before its point then gets that point
   again). It changed nothing: in one boot of main and one of that
   kernel, 133 and 244 of 3000 sleeps ended late on a tick's point, and
   the trace of that kernel still had the ticks without an expiry. The
   skip does not need an early interrupt: a handler that enters 10 to
   40 us after the grid point is early for a jiffy that ends 11.5 us
   after it.
5. With the origin on the period's multiple the same probe and the
   same trace read zero (the table below), and the origin of the fixed
   kernel's boot is 0.140000 s (3493 events).

## The changes

1. **One grid.** `timer::jiffy_grid_origin(now, period)` is the period's
   multiple at or before the first call's reading; the three timer
   drivers (`drivers/timer/x86_64.rs`, `riscv64.rs`, `aarch64.rs`) take
   their origin from it. A first call inside the period at the clock's
   zero leaves the "not established" mark as it is, and the next call
   sets the origin.
2. **The tick is forwarded from the interrupt's own time** (x86_64).
   The interrupt notes the reading of its entry
   (`timer::note_timer_irq_entry`) and the re-arm at its exit names the
   grid point after that reading (`set_next_trigger_at`,
   `next_grid_after`), as the reference's `tick_nohz_handler` forwards
   its tick with `hrtimer_forward(&ts->sched_timer, now, tick_period)`.
   Two cases hang on it: an interrupt delivered before its grid point
   gets that point again instead of the one after it, and a handler
   that overran the next point (the host held the virtual machine for a
   period or more) gets that point at once, armed just after the
   present. The riscv64 and aarch64 interrupts re-arm at the start of
   their handler from the clock and carry `set_next_trigger_at` only
   because the tick code of `timer/nohz.rs` is compiled on every
   architecture.
3. **Tests.** `kernel/src/tests/tick_rearm.rs` (x86_64): the origin is a
   multiple of the period and lies before the first call; from any
   moment inside jiffy m the jiffy the handler derives is m and the
   grid point ahead is the start of jiffy m + 1; the point after the
   interrupt's time; the note is taken once. The probe `slov` is in
   `userspace/probes/probes.tar.gz`.

The number of clock readings a tick costs is unchanged (two).

## Verification

Rig: the LTP image with `/bin/sh` as init, x86_64 on q35 with KVM, 2
CPUs and 2 GB; main's release kernel (`bzImage-main-rel`, main
`4c7ea6a03`) against the release kernel of the fix (`bzImage-tick2-rel`),
one boot after the other on the same host (`run/tick2-ab.log`,
`run/sel02-ab.log`; the summary lines are `run/slovtable.py`'s).

**Late wakes of the 25 ms sleep** (later than 500 us, after the first
0.4 s of the clock; a wake that ends on a tick's grid point is a tick
that ran no sweep, one that ends elsewhere came late for another
reason):

| kernel | boot | sleeps | late, on a tick's point | late, elsewhere |
|---|---|---|---|---|
| main `4c7ea6a03` | 1 | 6150 | 74 | 1 |
| main | 2 | 6150 | 117 | 0 |
| main | 3 (20 reps a section) | 3000 | 133 | 1 |
| main | 4 (the trace boot) | 450 | 2 | 0 |
| re-arm from the entry time alone | 1 (20 reps a section) | 3000 | 244 | 1 |
| the fix | 1 | 6150 | 0 | 0 |
| the fix | 2 (cut at the user's pause) | 4700 | 0 | 0 |
| the fix | 3 | 6150 | 0 | 75 |
| the fix | 4 (the trace boot) | 1000 | 0 | 0 |

The 75 of the third boot of the fix are of the other class: they ended
0.5 to 19 ms after their deadline and not on a grid point, they came
between 31 and 84 s of the clock, and in the same window the 1 ms and
5 ms sleeps of the list (the precise wake alone) were 0.5 to 2.4 ms
late too; another lane was building a kernel on the host then. With
75 wakes spread at random over their period, 1.1 are expected to end
within 150 us of a grid point; 0 did. In every boot, 2 to 5 sleeps of
the first 0.4 s ended 4 to 10 ms late on both kernels (Found on the
way).

The trimmed-mean lines of the probe read FAIL (LTP's limit for 50
sleeps) in 3 reps of main's third boot and 13 of the boot with the
re-arm change alone; in 0 of the fix's first two boots and 1 of its
third (the noisy one).

**The trace** (`timer:timer_expire_entry`, `sched_wakeup`,
`sched_switch`; a 25 ms loop pinned to CPU 0 that ends at its first late
wake after 3 s; `run/tracecut.py`, `run/tickgaps.py`,
`run/runlook.py`): main, 9 ticks of 11.9 s with a jiffy timer pending
and no expiry; the fix, 0 of 2500 ticks in 25 s. The four ticks of the
fix's trace that `tickgaps.py` lists without an expiry fall inside the
1.7 to 2 ms the probe takes to print its summary line to the console
at the end of each rep of 50 sleeps, with no timer armed; main's trace
has one of the same kind.

**select02**, eight runs on each kernel, one boot each, from the shell
of the LTP image with the environment of the scan's runner: the fix
passed 21 of 21 sub-tests in 8 of 8 runs; main passed 21 in 6 runs and
20 in 2.

**The unit suites** (before the rebase onto main `7b0a629dd`): x86_64
3542 of 3542 (the four of `tick_rearm` included), riscv64 3639 of
3639, aarch64 3368 of 3368.

## The merge gate (2026-12-27)

The tree as it lands, main `928b833cb` and the five commits of this lane
(the two of the memory controller interface, this one, the probe `slov`,
the insert half of the inode cache), against the kernel of that main,
both built the same morning. One virtual machine at a time. The boards
of the performance tiers took no sample with a virtual machine of
another lane up, and their sixteen boards read the same `p1_null` and
`p1_clock`.

- **Builds and boots.** The host checks (1158 model tests) rc=0. The
  builds of x86_64 (debug and release), riscv64 and aarch64 rc=0. The
  minimal rootfs boots with 2G, 4G and 8G rc=0; the riscv64 regression
  boot rc=0.
- **The unit suites.** x86_64 3699 of 3699, riscv64 3796 of 3796,
  aarch64 3525 of 3525 (`tick_rearm` among them).
- **The LTP full list** (1,795 tests). The tree: 1167 PASS, 147 FAIL, 26
  CRASH, 3 TIMEOUT, 3 EXECFAIL, 2 WARN, 447 TCONF. Main: 1167 PASS, 148
  FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 1 WARN, 447 TCONF. select02 and
  pselect01_64 passed on both kernels in this pair of scans (main's
  verdict is the boot's own). One row reads worse and one better. Worse:
  msgstress01, PASS on main and WARN on the tree here, the four-second
  verdict of "Found on the way"; alone, the three runs of the differing
  rows read main WARN, PASS, WARN and the tree WARN three times, and
  with the ten pairs below main ended the forks in time in 4 of 17 runs
  and the tree in 0 of 17. Better: send02, which passed three times
  alone on both kernels (the FAIL of main's scan was a flake).
- **msgstress01 alone**, ten runs a kernel in turn: main 3 PASS and 7
  WARN, the tree 10 WARN.
- **The OH boot series.** Twelve boots a kernel, all at the lock screen,
  no slow start and no panic. Main: 10.1 s in 5 boots, 9.0 in 6, 8.0 in
  1. The tree: 8.0 s in 12.
- **The log file of the kernel** (the sequence of the next round, on the
  tree): read once at 65 s, the file shows 1380, 1411 and 1442 bytes at
  65, 101 and 135 s; not read before the first line, 1411 and 1442 bytes
  at 101 and 135 s. Both lines are seen in both.
- **Tier 1** (a quiet boot of the release kernel, 26 rows). The tree: 25
  of 26 in band. Out of band: `op_clock_gettime_avg_ns` 106 ns against
  85.5 ± 17.1; the board of main taken in the next seven minutes reads 106
  ns too (the row has two levels on this host, near 80 and near 110 ns, by
  the hour). Taken once more alone right after the gate, the tree reads
  that row at 77 ns and 25 of 26 in band again, with `syscalls_per_s` 8484
  four over its upper edge: in three boards of the tree the row out of
  band was a different one each time (`fork_per_s` 0.03 at 02:01, these
  two), and the durations of the kernel's own calls were in band in all
  three. Main: 23 of 26 in band (out: the same row, `syscalls_per_s` 5447
  against 7067 ± 1413, `fork_per_s` 0.03 against 0.07 ± 0.01). The rows of
  the tree beside main's: ticks 100 a second on both processors on both;
  `syscalls_per_s` 5717 and 5447; `fork_per_s` 0.07 and 0.03 (the row
  counts what the image's services happen to start in the window);
  `ctxt_per_s` 3265 and 3087; `idle_pct` 95.7 and 98.6; `op_null` 62 and
  58 ns; `op_read` 377 and 390 ns; `op_write` 65 and 71 ns; `nanosleep` of
  1 ms, p99 1.037 and 1.050 ms; reclaim 0 on both.
- **Tier 2**, eight pairs with the order of each pair alternating. The
  median of the per-pair ratios of the medians (the tree over main) lies
  between 0.95 and 1.04 for every row: `p4_fork_exit` 1.007,
  `p4_fork_exec` 1.007, `p2_ctxsw` 1.000, `p7_sleep1ms` 1.003,
  `p3b_fault_cow` 1.008, `p5a_pipe` 0.984, `p5b_dgram_send` 1.031,
  `p5c_stream_write` 1.027, `p5e_child_spin` 1.017, `p6_mkdrmdir` 0.984,
  `p6_write_fsync` 0.969, `p6_unlink` 0.957, `p6_read_cached` 0.953,
  `p6_getdents` 1.016, `p6_append`, `p6_openclose` and `p6_stat` 1.000.
  The single pairs outside a fifth: on the tree's side `p6_mkdrmdir` +31
  per cent (pair 5), `p6_write_fsync` +25 and +15 (pairs 5 and 6) and
  `p5c_stream_write` +21 (pair 7); on main's side `p6_getdents` +28
  (pair 7). The two rows of the first gate, on 2026-12-24
  (`p6_mkdrmdir` +18.5 per cent and `p6_write_fsync` +11.7, one pair
  each), read 0.98 and 0.97 here.

## Found on the way

**The scheduler tick now runs on every tick, and a stress test that
gained from the skipped ticks reads worse (LTP msgstress01).** The
guest runner of the scan (`scripts/test/ltpscan/ltpscan.c`) runs a test
that declares more than 20 s with `-I 4`: msgstress01 has four seconds
to fork its 29,860 processes (14,930 pairs of a writer and a reader),
and the verdict tells whether the forking ended inside them. Alone, ten
runs a kernel in turn: main 4 PASS, 4 WARN and 2 FAIL, the tree 10 WARN
(2026-12-27); on 2026-12-24, main 3 PASS and 7 WARN, the tree 10 WARN.

The fork curve (`run/msgdiag3.sh`, which starts the test as the runner
does; `run/monoclk/monoclk`, the tasks of `/proc` every 200 ms), four
boots a kernel in turn, on main, on the tree and on the two halves of
this commit built over main:

| kernel | boots that ended the forks inside 4 s |
|---|---|
| main | 2 of 4 |
| main and the re-arm from the interrupt's own time | 2 of 4 |
| main and the origin on the period's multiple | 0 of 4 |
| the tree | 0 of 4 |

In a boot that does not end them, the forking parent stops after a few
hundred processes and runs again seconds later, while the processes it
made take both processors: 59,000 to 85,000 timer interrupts a second
and 95 per cent of the time in the kernel. A pair ends after its
thousand messages when its two processes run one after the other; a
preemption between them puts both into the loop of a 10 us sleep, and
from then on the parent, which never sleeps, has its fair share of the
processors among them. With the origin on the multiple every tick
advances jiffies and runs the scheduler tick; before, a tick whose
interrupt came earlier than the first one advanced nothing and ran none
of it (the share was the boot's own), so preemption came less often and
more pairs ended. The clocks are not in it: `CLOCK_MONOTONIC` and
`/proc/uptime` agree through the run (`run/monoclk/monoclk.c`). The
share of the ticks that main skipped in these boots was not measured.

Not fixed here: a process that never sleeps is starved by a storm of
short sleeps on main as well, and this round makes the storm start
sooner in this test. What the scheduler does under such a load is a
round of its own (the 72 hours of stress tests of the stability goal
have this shape).
