# A binder read handed out two transactions, a released reference stayed taken, and the lane's branch is in main's tree

Date: 2026-12-15. Lane: irqstack, landing worktree `binder-land`, branch
`binder-land`: thirty-two commits on main `3ff14e61f`, rebased the same
day onto main `8d22142fc` with the round's documents and one script
change added (below, "Rebased, and run again"). Twenty-five of the
thirty-two are the commits of the lane's branch `boot-walk` that main
did not have
(`73db834cb` to `2c1a4c284`: the completion-wait and epoll edge round of
2026-12-13 with its reproducers, the mount namespace fixes, the datagram
sender, the zone's free lists, `mmap` with `MAP_FIXED` and `mremap` with
`MREMAP_FIXED`); six are the binder round (`984462e18` to `2c98f9184`);
one is the compile fix of the binder unit test (`be212442d`).
Class: a protocol defect that loses a call and leaks a service object;
a read that broke the caller's dispatch model; four older defects with
their reproducers.

## Verdict

The binder part of this round.

1. **A reference that a transaction's object takes in its receiver lived
   on after the receiver freed the buffer.** `BC_FREE_BUFFER` freed the
   block and nothing else, and the node counts were kept wrongly on top:
   every `BC_ACQUIRE` raised the node's count, a weak reference counted
   as a strong one, and the two DONE commands lowered the node without
   reporting it. No node ever reached zero, so no owner ever read
   `BR_RELEASE` or `BR_DECREFS`, and a service kept every stub it had
   handed out for the rest of the boot (`984462e18`).

2. **A closing process lowered nothing on the nodes of the references it
   held** (`92bd6215e`). Every client that exited with a proxy in hand
   cost its service one object for good.

3. **The context manager's reference did not get handle 0** when a
   process created it with an increment on handle 0 (`df52d8045`). The
   later decrements on handle 0 found nothing, and each such proxy cost
   the context manager's node one strong and one weak count.

4. **One read handed a thread two transactions** (`3003d2f43`). The read
   went on draining after an oneway transaction, so an oneway call and
   the synchronous call queued behind it came out of one ioctl. The IPC
   library of the image runs the commands left in its input buffer
   before it waits for a reply, so the second transaction ran inside
   the first handler's next synchronous call, on the same thread. The
   telephony state registry takes its shared mutex read-locked in
   `UpdateSignalInfo` and publishes from there; the nested
   `UpdateNetworkState` on that thread asks for the write lock, a second
   IPC thread holds the other read lock, and the three wait for good.

5. **Two trace events** in the shape of the reference definitions,
   `binder_command` and `binder_return` (`4c8f7bdc8`). They told the
   queued oneway transaction and the synchronous one behind it apart in
   the boot trace.

6. **The acquire-order probe had tested nothing** (`2c98f9184`). Its
   client freed the buffer of the reply before it took its own
   references, and that buffer holds the handle's first strong
   reference, so every call of the client failed before it reached the
   service; the client's failed calls were not part of the verdict. The
   client takes its references first now, and its exit status is part
   of the verdict.

## How each was found

**The leak.** The data service of the image keeps one result set open per
`ISharedResultSet` stub and allows 32. With the count stuck at its limit
every settings query was refused: 264 lines "resultSetCount is full" in
one minute of a normal boot. A boot in which the system UI hit the limit
showed its lock screen about 3 s late.

**The read.** On the kernel with fixes 1 and 2 (`91fbea56e` on the
lane's branch, `92bd6215e` here) the image stayed on its logo in 37 boots
of 40; with fix 3 as well (`af86100dc` there, `df52d8045` here) it
reached the lock screen in 8 boots of 8. A stall of another shape was
found in a boot traced from its first tick: the two trace events of fix
5 showed one read that carried an oneway transaction and the synchronous
transaction queued behind it, and the thread of the telephony service
that took both.

**The probe.** The acquire-order probe passed on the kernel before fix 1
and on the reference kernel alike while its service had never seen a
call on an object it had handed out: the reference kernel logs "got
transaction to invalid handle" for each round of the old client.

## The commits

- `984462e18`: the accounting of `binder.c`. `node_inc` / `node_dec`
  are `binder_inc_node_nilocked` / `binder_dec_node_nilocked`, `ref_inc`
  / `ref_dec` / `ref_cleanup` are the three reference functions: the
  node's count of a kind moves only when a reference's own count goes
  0 to 1; a weak reference never raises the strong count; a reference
  whose last count goes is removed and lowers the node's weak side.
  Each block counts the objects whose references it holds in the
  receiver (`BufBlock::objects`), and whoever gives the block up
  releases them: `BC_FREE_BUFFER`, the sender's failure path, the
  stale-buffer sweep, the incomplete transactions of a closing process
  and the buffers it never freed.
- `92bd6215e`: `binder_close` cleans the process's references up one by
  one (`binder_deferred_release`).
- `df52d8045`: `get_or_create_ref` numbers the context manager's
  reference 0 (`binder_get_ref_for_node_olocked`), and no other
  reference gets that number.
- `4c8f7bdc8`: `trace_binder_command` and `trace_binder_return`.
- `3003d2f43`: the read ends after the copy for every kind of
  transaction (the break after `ptr += trsize` in `binder_thread_read`).
- `2c98f9184`: the probe.

## Verification

The probes, each on the host kernel (7.0.0, `binder_linux`) and on the
kernel of this branch:

| Probe | Host kernel | Kernel before the fix | With the fix |
| --- | --- | --- | --- |
| `binderrefs`: strong objects released | 20 of 20 (3 of 3 runs) | 0 of 20 | 20 of 20 (8 of 8 runs) |
| `binderrefs`: weak objects released | 20 of 20 (3 of 3 runs) | 0 of 20, with 20 spurious `BR_ACQUIRE` | 20 of 20 (8 of 8 runs) |
| `binderrefs`: objects a client kept to its exit | 16 of 16 (3 of 3 runs) | 0 of 16 (2 of 2 runs, after fix 1 alone) | 16 of 16 (5 of 5 runs) |
| `binderrefs`: the four handle commands on handle 0 | pass | 3 of 3 boots refused | 3 of 3 boots pass |
| `binderoneread`: transactions per read | 7 reads, 1 per read | 5 reads, one carrying 2 | 7 reads, 1 per read |
| `binder_acquire_order`: 3 cases, 50 rounds each | 3 of 3, acquire before completion, 0 failed calls | the old client: PASS without a tested call | 3 of 3 runs on the image, 750 rounds |

`binder4`, `peercred` and `movefix` pass on the kernel with fix 2.

The stock image in series, each boot run to 23 s and judged by the
screen. Kernel with fixes 1 and 2 (`91fbea56e` on the lane's branch, 40
boots): 3 reach the lock screen, 37 stay on the logo. Kernel with fix 3
as well (`af86100dc` there, 8 boots): 8 reach it, at 10.1 s. Kernel
with all six (`3003d2f43`;
`2c98f9184` changes the probe archive only), 48 boots in five series:
43 reach the lock screen (38 at 10.1 s, 2 at 10.0 s, 2 at 12.1 s, 1 at
8.0 s), 3 go on to the home screen with no lock screen (`land2-3`,
`land2-10`, `land3-8`), 2 stay on the logo (`land3-22`, `dk1-5`). No
panic, no lockup line and no late timer in the 48.

## Gates

All on `2c98f9184` with its release image; `be212442d` changes a file
that the unit-test configuration alone compiles.

| Check | Result |
| --- | --- |
| Builds | x86_64 debug, x86_64 release, riscv64, aarch64: rc 0 |
| Minimal system | boots at 2G, 4G and 8G: rc 0 |
| riscv64 regression boot | rc 0 |
| Unit suites | x86_64 3244 of 3244, riscv64 3359 of 3359 (with `be212442d`; the gate's own suite step had stopped at the compile error that commit fixes) |
| LTP, the full list of 1795 tests, debug image | PASS 1116 against 1097; no kernel panic, no double fault (below) |
| Tier 1, release image | 24 of 24 rows in band in the third run (below) |
| Tier 2, pbench | every row within ± 20 percent of main except five pipe and socket rows, which read where the two tasks of each row ran, not the send path (below) |

**Tier 1, three runs.** The first (05:40, other machines on the host)
put two rows out of band: census TERM 3 against 7 ± 2, and fork 0.10 per
second against 0.07 ± 0.01. The second (08:11, no other machine) put one:
write 99 ns against 68.5 ± 13.7. The third (08:48, no other machine) is
all in band: boot clean, census TERM 5 and REFUSED 0, tick 99.5 per
second, idle share 97.5, context switches 2915 per second, fork 0.08 per
second, reclaim 0, free memory 1595 MB; null 68 ns, `clock_gettime` 78,
read 408, write 68, a nanosleep of 1 ms p99 1.080 ms.

The write row read 72, 99 and 68 on the same binary. Its measurement is
the cause: each per-operation row is the trimmed mean of 19,800
differences of two trace-clock stamps, and the trace clock moves in
steps of 1 µs (the median of every row is 0 and the 99th percentile
1000), so a call of 70 ns is estimated from how often it straddles a
microsecond boundary. The band of that row is narrower than what the
measurement repeats. Census TERM reads 3 to 8 on every tree of the last
two days (main's kernel included). In every run one write of the 20,000
took 330 to 450 ms; the trimmed mean drops it; the other trees' runs
show the same outlier. Not looked into.

**Tier 2, pbench.** Release images on both sides, two CPUs, three
boards each, alternated in one window. The six boards read the same
null call (0.050 µs) and `clock_gettime` (0.070 µs), which is the
condition under which two boards are compared (below, the boards that
do not meet it). Medians in µs:

| Row | Main `3ff14e61f` | This branch | Difference |
| --- | --- | --- | --- |
| fork + exec | 79.1, 77.9, 81.5 | 75.3, 75.6, 77.7 | − 4 % |
| fork + exit | 44.2, 42.7, 43.5 | 41.8, 42.0, 43.8 | − 2 % |
| COW fault | 0.651, 0.621, 0.641 | 0.621, 0.631, 0.631 | − 2 % |
| context switch | 0.160, 0.155, 0.155 | 0.150, 0.155, 0.145 | − 4 % |
| stat | 0.371, 0.371, 0.441 | 0.361, 0.351, 0.361 | − 9 % |
| open + close | 0.701, 0.771, 0.711 | 0.671, 0.671, 0.661 | − 8 % |
| cached read | 1.012, 1.553, 1.322 | 1.062, 0.962, 1.072 | − 20 % |
| getdents | 33.0, 33.5, 32.8 | 32.5, 32.5, 32.2 | − 2 % |
| write + fsync | 6343, 6476, 7114 | 6399, 6424, 6341 | − 4 % |
| append | 0.651, 0.711, 0.651 | 0.661, 0.651, 0.631 | − 4 % |
| mkdir + rmdir | 55.6, 53.0, 46.6 | 35.7, 33.0, 41.8 | − 29 % |
| unlink | 9.70, 9.74, 10.08 | 10.43, 11.39, 9.52 | + 6 % |
| sleep of 1 ms | 3.54, 3.50, 3.61 | 3.43, 3.38, 3.47 | − 4 % |
| in-process round trip, read | 0.401, 0.381, 0.391 | 0.381, 0.381, 0.391 | − 2 % |
| in-process round trip, recvfrom | 0.461, 0.461, 0.471 | 0.451, 0.451, 0.461 | − 2 % |
| stream sendto, recvfrom child | 0.230, 0.230, 0.230 | 0.220, 0.240, 0.230 | 0 |
| sendto with a spinning child | 0.351, 0.351, 0.341 | 0.350, 0.341, 0.351 | 0 |
| pipe ping-pong | 0.210, 0.200, 0.210 | 0.300, 0.300, 0.301 | + 45 % |
| datagram sendto | 0.220, 0.220, 0.220 | 0.691, 0.691, 0.671 | + 211 % |
| datagram peek and consume | 0.471, 0.481, 0.481 | 0.711, 0.701, 0.691 | + 47 % |
| stream write | 0.220, 0.240, 0.220 | 0.361, 0.391, 0.351 | + 62 % |
| stream sendto | 0.240, 0.240, 0.240 | 0.341, 0.371, 0.360 | + 49 % |

**The five rows that read higher are not a slower send path.** Each of
them puts a sender against a second task that echoes or drains, and
the number depends on where the scheduler put the two. Four
measurements say so.

1. *A bisect between main and this branch* (one board per step, the
   pipe row at 0.25 or more is bad) ends at `fd9779a5d`, the commit
   that makes the stack reaper sleep. It touches `mm/vmap_stack.rs`
   only. `73db834cb`, the commit before it, read 0.230 and 0.260 µs
   (pipe ping-pong and datagram sendto); `fd9779a5d` read 0.310 and
   0.681.
2. *The same kernel of this branch, with one busy process beside the
   probe.* Two CPUs, three boards each, alternated in one window; the
   six boards read the same null call (0.050), and `clock_gettime`
   0.070 on the three with the busy process and 0.060, 0.070, 0.060 on
   the others:

   | This branch | pipe ping-pong | datagram sendto | stream write | stream sendto |
   | --- | --- | --- | --- | --- |
   | a busy process | 0.200, 0.190, 0.200 | 0.210, 0.220, 0.220 | 0.220, 0.220, 0.220 | 0.220, 0.220, 0.220 |
   | nothing beside it | 0.301, 0.300, 0.301 | 0.661, 0.661, 0.691 | 0.391, 0.331, 0.350 | 0.351, 0.391, 0.361 |
   | main's kernel (the table above) | 0.210, 0.200, 0.210 | 0.220, 0.220, 0.220 | 0.220, 0.240, 0.220 | 0.240, 0.240, 0.240 |

   On main's kernel the reaper loops for as long as threads exit
   (`fd9779a5d`: 4.85 CPU-seconds in the first 10 s of an OH boot; the
   probe's fork and exec rows queue stacks before the pipe and socket
   rows run). With one CPU taken the rows read as main's baseline
   reads; with both free they read as this branch reads.
3. *Three CPUs*, two boards each: main's kernel reads 0.351 and 0.250
   for the pipe ping-pong, 1.944 and 0.220 for the datagram sendto,
   0.791 and 0.310 for the stream write; this branch 0.290 and 0.290,
   0.351 and 0.341, 0.321 and 0.331. Given two free CPUs, main's kernel
   moves between the two readings from board to board; this branch
   sits at the upper one.
4. *One CPU*, two boards each: the kernel of main takes 9999.7 and
   10000.3 µs for fork + exec (its median), this branch 80.8 and
   94.7. With one CPU the reaper's loop takes the CPU the fork and
   the exec need.

What was not traced: which CPU each of the two tasks ran on in each
board. The statement above about where the two were put follows from
measurement 2.

**Boards that are not compared.** A board moves as a whole with the
host's load. Two one-CPU boards of kernels that differ by 26 lines in
`net/netlink.rs` (`506b678f2`, `748d87b92`) read 0.090 and 0.150 µs
for the pinned process ping-pong and, on the same boards, 0.050 and
0.070 for the null call and 0.070 and 0.110 for `clock_gettime`; every
other row moved the same way. A bisect run on one-CPU boards ended at
`748d87b92` for that reason. From here on two boards are compared when
their null-call and `clock_gettime` rows are equal, and a bisect of a
pbench row records both beside it (a rule in the coding standards).

**LTP, against scan r22 of the ltp-fixes lane** (the list
`tests-r22.txt`, 1795 tests, the debug image): PASS 1116 against 1097,
FAIL 184 against 182, CRASH 27 against 33, EXECFAIL 10 against 28,
TIMEOUT 3 against 4, TCONF 449 against 446, POISON 2 against 1, WARN 4.
Twenty-five tests are reported better and four worse; each of the four
was run alone twice on the same image.

| Test | r22 | This scan | Alone, twice | Reading |
| --- | --- | --- | --- | --- |
| `shmat1` | TIMEOUT | CRASH | TIMEOUT, CRASH | fails in every form. The crash is a segfault of the test at `2aaaaaacd000` after the scheduler's monopolist line (preempt count 2) |
| `pidns16` | PASS | FAIL | FAIL, PASS | a checkpoint wait of 10 s under load |
| `getrusage04` | PASS | FAIL | PASS, PASS | the known flake of the load |
| `dirtyc0w_shmem` | EXECFAIL | FAIL | FAIL, FAIL | runs now and reports what it finds: the write through the shared mapping is not stopped |

Of the twenty-five better ones, sixteen could not run in r22 and ran
here: the boot of the second chunk stopped in this scan at
`dio_truncate`, its retry reported the sixteen (`dup01` to `dup07`,
`dup201` to `dup204`, `dirty`, `dirtyc0w`, `dirtypipe`, `doio`,
`dma_thread_diotest`), and in r22 they are EXECFAIL. The stop itself is
older than this round: at `dio_truncate` the block layer reports a lost
completion, and `dio_sparse` and `diotest1` to `diotest6` fail with an
I/O error in both scans. The other nine: `cgroup_core01`,
`cgroup_core03` and `oom01` CRASH to PASS, `oom02` to `oom04` CRASH to
TCONF (no NUMA at build), `open12` TCONF to PASS, `cgroup_core02` CRASH
to FAIL, `dio_truncate` EXECFAIL to POISON.

**Rebased, and run again.** While the first gate ran, main moved to
`8d22142fc`: another lane landed five commits of a `/proc/kmsg` read
round (`kernel/src/printk.rs`, a unit test, its documents). The branch
was rebased onto it; its kernel source is the one the gates above ran
on plus those five commits. The gate ran again on the tip, `6146f5eda`:

| Check | Result |
| --- | --- |
| Builds | x86_64 debug, x86_64 release, riscv64, aarch64: rc 0 |
| Minimal system | boots at 2G, 4G and 8G: rc 0 |
| riscv64 regression boot | rc 0 |
| Unit suites | x86_64 3247 of 3247 (the three tests of the kmsg round among them), riscv64 3359 of 3359 |
| Tier 1, release image | 24 of 24 rows in band: boot clean, census TERM 6 and REFUSED 0, tick 99.5 per second, idle share 97.8, context switches 2957 per second, fork 0.07 per second, reclaim 0, free memory 1594 MB; null 76 ns, `clock_gettime` 82, read 415, write 68, a nanosleep of 1 ms p99 1.068 ms |
| Tier 2, one board | null call 0.050, `clock_gettime` 0.070, pipe ping-pong 0.310, datagram sendto 0.691, stream write 0.341, fork + exec 75.7, fork + exit 41.8 µs: the readings of the three boards above |
| LTP, the full list, debug image | PASS 1119 against 1116 in the scan above and 1097 in r22; FAIL 188, CRASH 27, EXECFAIL 3, TIMEOUT 3, TCONF 449, POISON 2, WARN 4; no kernel panic |

The LTP scan of this tree against the scan above (the same kernel
without the kmsg round): seven tests better, seven worse. Better:
`diotest1`, `2`, `3`, `5` and `6` EXECFAIL to PASS and `dio_read` CRASH
to FAIL (the direct I/O chunk ran to its end in this scan and lost a
completion in the other), `pidns16` FAIL to PASS. Worse: `dio_sparse`
and `diotest4` EXECFAIL to FAIL (they ran this time), `oom01` PASS to
POISON, `mallocstress` FAIL to CRASH, `pidns31` PASS to FAIL, `proc01`
POISON to FAIL, `send02` PASS to FAIL. The ten tests that are worse
than either scan were run alone twice on the same image:

| Test | Alone, twice | Reading |
| --- | --- | --- |
| `send02` | PASS, PASS (4 of 4 each) | the load of the scan |
| `oom01` | PASS, PASS | the boot of its chunk stopped in the scan |
| `pidns31` | PASS, FAIL | `tst_checkpoint_wait(0, 10000)` times out: the checkpoint wait of `pidns16` in the first scan, a futex wake that does not arrive (open) |
| `getrusage04` | FAIL, PASS | the known flake of the load |
| `proc01` | FAIL, FAIL (32 and 33 of its checks) | the test runs to its end now; it stopped its boot in every scan before (POISON since r22) |
| `mallocstress` | CRASH, CRASH (137) | killed by the scan's wall clock, as the FAIL of the baselines; the class differs by how the kill lands |
| `dio_sparse`, `diotest4` | FAIL, FAIL | run and fail: the timeouts and the two failing blocks of the direct I/O family (the lost completion above) |
| `dirtyc0w_shmem` | FAIL, FAIL | the true result |
| `shmat1` | CRASH, CRASH (signal 11 at iteration 117 and 134) | fails in every form |

## What is still open

- Three boots go to the home screen with no lock screen and two stay on
  the logo. One of the two (`dk1-5`) is followed to the kernel: a
  service object was sent with the cookie of a destroyed one that had
  lived at the same address (the binder node outlived its object), the
  owner refused the acquire and the call, and the system-ready callback
  that starts the lock screen was lost. The fix and its reproducer are
  the next round. The other (`land3-22`) is not analysed.
- Tier 2 of the gate: the script boots the image it is given since this
  round (it took the debug image beside a release kernel, which the
  unit suites overwrite with the unit-test image). Its anchor column is
  still the debug-class table of 2026-11-03, so a release board reads
  FAIL on the fast side of seven rows, and its "rc 0" says that pbench
  ran, nothing about a regression. The anchors of the five pipe and
  socket rows were read with one CPU taken by the reaper's loop and are
  to be set again on release boards with both CPUs free. The
  comparison with main is made by hand, in one time window, on boards
  whose null-call and `clock_gettime` rows are equal.
- A kernel thread that loops where it should sleep moves the pipe and
  socket rows down, not up (the table in the Tier 2 section). A board
  of those rows is worth what the host was running: every row of a
  board moves together under load, by 20 to 60 percent.
- A write to `/dev/null` takes 330 to 450 ms once in 20,000 on an idle
  guest, on every tree measured. No reproducer; not looked into.
- LTP: `shmat1` (above), `proc01` (stops its boot; POISON in every scan
  since r22), the direct I/O tests of the second chunk (lost completion,
  then I/O errors).
- The settings database is refused to the data service on every boot
  (open fails with errno 13); the application start wave at 8 s;
  `usb_host` faults four times; the throughput of binder transactions
  is not measured by any stock tool yet.
