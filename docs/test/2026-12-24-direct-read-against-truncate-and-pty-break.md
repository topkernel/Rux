A truncate freed the blocks a direct read was reading, and a pty did not know the requests that send a break

Date: 2026-12-24. Worktree `ltp-exec`, three commits on main `257c08bd2`
(branch `ltp-r12`): two kernel changes and the archive of a probe.

## Verdict

**1. A truncate freed the blocks a direct read was reading.** A direct
read resolves its blocks without the ext4 big lock and reads them from
the device, and nothing made a truncate wait for it. LTP dio_truncate
has sixteen readers with O_DIRECT against a file that its parent
writes, truncates to zero and writes again, beside a second file that
takes the blocks the truncate frees; a reader was handed the bytes of
the second file. Alone it failed three times of four on the kernels of
the two rounds before (at offset 0 twice, at 3.5 MiB once), and with
thirty-two readers at 256 KiB on the first run. The reference counts its
direct requests (`i_dio_count`, `inode_dio_begin` to `inode_dio_end`),
and a truncate or a punch hole waits for the count before it frees a
block (`inode_dio_wait`). A write of this kernel runs its whole core
under the big lock, as a truncate does, so those two were in step
already: the read was the side without one.

**2. A pty did not answer TCSBRK and TCSBRKP.** `tcsendbreak()` asks
with TCSBRKP and `tcdrain()` with TCSBRK; the ioctl of a pty left both
unanswered. The reference's `tty_ioctl` hands both to `send_break`, which
answers 0 when the driver has no `break_ctl`, as a pty has not, and a
non-zero argument to TCSBRK sends no break anyway. LTP ptem01 sends a
break to the master and to the slave.

## How it was found

- dio_truncate passed in the scan of the round before and failed in the
  first scan of round 11. Alone, five times after the gate of that
  round: FAIL, PASS on its kernel; FAIL, FAIL on main's kernel of the
  time. The failing readers read non-zero bytes at offset 0, again at
  0, and at 3670016.
- A second probe took the truncate out of the picture (`diogrow`: a
  writer appends zeros with O_DIRECT while a reader with O_DIRECT reads
  the last whole chunk under the size it sees, on ground laid first with
  0xff and removed). On main's kernel it read zeros 971 times of 971:
  a growing file is not where a reader gets another file's bytes.
- The reading of the code: the batched direct reader resolves up to 512
  blocks of a window before it submits the requests, and drains them
  after; the truncate takes the big lock, frees the blocks and returns;
  the second file's append allocates them and writes them. The reader's
  request is served from blocks that have changed hands.
- ptem01: the output of the scan names the request (`tcsendbreak` on
  the master and on the slave); `tty_ioctl` and `send_break` in the
  reference say what it answers.

## The changes

- `fs/dio.rs` (new): the count of the direct requests of an inode in
  flight and its gate, one word on the inode (`Inode::dio_state`: the
  low bits count, the top bit is the gate). `Inode::dio_begin` counts a
  request and waits for the gate first; `gate` holds the gate and
  `DioGate::wait` waits for the count; the guards drop the count and
  lift the gate. One wait queue for every inode; a woken task asks its
  own inode's word again.
- `fs/ext4/file.rs`: the four entries of a direct read (read and pread,
  the pinned and the staged forms) count themselves before they take the
  lock of the description, before the size is read and a block is
  resolved, and stop when the device has delivered.
- `fs/ext4/mod.rs`: `ext4_setattr` holds the gate for a size change
  from before its flush, waits for the count, and lifts the gate after
  the big lock section.
- `fs/vfs.rs`: `vfs_fallocate` does the same for a punch hole.
- `fs/pty.rs`: TCSBRK and TCSBRKP answer 0.
- `kernel/src/tests/`: `dio_gate.rs` (10 rows: the word of an inode
  through its transitions) and `pty_break.rs` (10 rows).
- `docs/architecture/lock-ordering.md`: INV-LOCK-16, who sleeps holding
  what.
- `userspace/probes/probes.tar.gz`: `diogrow`.

## Verification

- The unit suites of the three architectures on the tree that lands:
  x86_64 3680 of 3680, riscv64 3781 of 3781, aarch64 3510 of
  3510 (the counts of the round before plus the 20 rows of this round).
- dio_truncate alone, five times on the debug kernel of this tree:
  PASS five times. With thirty-two readers (`-n 32`) and a number of
  cycles that does not end, on the same kernel: it runs to the end of
  its runtime and passes; on main's kernel of the time it fails at once,
  at 256 KiB.
- The families of path, descriptor and direct I/O (515 tests) on that
  kernel: no row differs from the full scan of round 11.
- ptem01 from FAIL to PASS alone; the 33 rows of the terminal and ioctl
  family: no other row differs.
## The gate

Tree `76db683ea`. Builds of the three architectures rc 0; the minimal
image boots with 2G; the riscv64 regression boot is clean.

- Unit suites: x86_64 3680 of 3680, riscv64 3781 of 3781, aarch64 3510
  of 3510.
- The families of path, descriptor and direct I/O (516 tests), three
  runs on each kernel in turn, the kernel of round 11 against this one:
  no row different between the kernels in any pair (each run 441 PASS,
  28 FAIL, 1 CRASH, 46 TCONF).
- LTP over the full list: 1166 PASS, 149 FAIL, 26 CRASH, 3 TIMEOUT,
  3 EXECFAIL, 1 WARN, 447 TCONF against 1166, 139, 26, 2, 3, 2, 457 on
  main. `ptem01` from FAIL to PASS. Twelve rows read worse in the
  scan; each was taken alone twice right after the gate:
  - `fanotify13` TIMEOUT and `fanotify14` to `fanotify23` FAIL in the
    scan; TCONF alone, `fanotify13` twice on each kernel, the others
    twice on this kernel. In the scan
    `fanotify13` spent its 30 s in the step that formats `/dev/loop0`
    with ext4, and the host was swapping out 586 pages per second in
    the ten minutes before 20:00 (`sar -W`), the first minutes of the
    scan. The ten tests after it ended with the status of a broken
    setup and an empty output; the three tests that end that way in
    every scan (`fallocate06`, `fs_fill`, `mount06`) were run by hand:
    the first two want a device image of 1 GB and the image has 454 MB
    free, the image fills the disk, and what they print to a file on
    the same disk is not written.
  - `select02` FAIL in the scan; PASS and FAIL alone on each kernel.
    The row is the sleep-precision test that passes at times and fails
    at others.
  - `msgstress01` FAIL in the scan, at its time limit; WARN alone on
    each kernel, as in the scan of main.
- Tier 1: 25 of 26 rows in band in the gate (`syscalls_per_s` 7900,
  `op_null` 65 ns, `op_clock_gettime` 88, `op_read` 385, `op_write`
  78), `fork_per_s` 0.13 against 0.07 ± 0.01. A first run alone, at
  21:37, was taken while another session of the host ran at a load of
  29 (four rows out of band) and is not used. Alone at 21:49 on a quiet
  host: 25 of 26 rows in band (`syscalls_per_s` 7908, `op_null` 67,
  `op_clock_gettime` 85, `op_read` 395, `op_write` 72), `fork_per_s`
  0.10. The kernel of round 11, taken alone the same way right
  after: 26 of 26 rows in band (`syscalls_per_s` 8340, `op_null` 66 ns,
  `op_clock_gettime` 81, `op_read` 381, `op_write` 69), `fork_per_s`
  0.07. The row counts the tasks the guest creates in the window,
  threads included. The window was traced on both kernels with
  `sched:sched_process_fork` of tracefs, two boots of each in turn,
  the window placed by `/proc/uptime` as the probe of Tier 1 places it
  (it began between 300.3 s and 301.0 s): every creation in the four windows
  is a thread that a worker thread of the FFRT pool of the OH userspace
  starts (`OS_FFRT_2_0`, then `_1` or `_2`) between 305.6 s and
  306.7 s, two and six on the kernel of round 11, two and four on this
  one. The band of the row is four or five creations, narrower than
  the spread of one kernel; the three runs above read four, six and
  eight. Neither change of this round is on the path of a clone.
- Tier 2, three pairs, the calibration equal in each (`p1_null` 0.050
  µs, `p1_clock` 0.070): no row is slower in two pairs. Outside 20%:
  in the first pair this tree is slower in `p5b_dgram_recv_peek` (1.713
  against 0.731 µs), `p5b_dgram_send` (1.192 against 0.721),
  `p5e_stream_send` (0.771 against 0.370), `p6_mkdrmdir` (41.6 against
  32.4), `p6_read_cached` (2.19 against 1.68) and `p6_unlink` (17.7
  against 11.8), and faster in `p5e_child_spin` (0.260 against 0.321);
  in the second pair faster in `p5e_child_spin` (0.270 against 0.361)
  and slower in nothing; in the third pair slower in `p3b_fault_cow`
  (1.252 against 0.791) and faster in `p5c3_stream_wrecv` (0.250
  against 0.661). The boards of one kernel alone cover those rows:
  this tree reads `p5b_dgram_recv_peek` 1.713, 0.731 and 0.711 and
  `p3b_fault_cow` 0.832, 0.641 and 1.252 on its three boards; main
  reads `p5c3_stream_wrecv` 0.240 and 0.661, `p4_fork_exit` 79.4 and
  47.8, `p6_read_cached` 1.91 and 0.98 on its own.
- The stock OH image: three boots of each kernel, six at the lock
  screen, no panic.

## Still open

- A direct read that comes during a truncate waits for the gate until
  the truncate is over. In the reference the truncate publishes the new
  size before its wait, and a read that starts after it reads at once,
  under the new size; here the size the direct readers see is the cached
  copy of the inode, which the truncate refreshes at its end.
- The count is per inode object. One object per on-disk inode is what
  the lookup of round 11 gives for a path lookup; a VFS inode made in
  another way (the view a write-back materializes when the cache holds
  none) has a word of its own.
- `pipeio` fails alone with the SIGTERM of the runner's time limit: a
  reader and a writer that open one FIFO with blocking opens wait for
  each other for good, because the open waits for the other end before
  it counts its own (`fifo_open_file`; the reference counts first and
  wakes the partners). The first fix of the next round.
- The band of `fork_per_s` in `docs/development/perf-gate-tier1.json`
  (0.060 to 0.090) covers four or five creations, and one kernel reads
  two to eight. The band is to be widened at the next update of the
  baseline.
- `bind04`, `mmap12` (needs `/proc/self/pagemap`), `prctl10` (CR4.TSD),
  `vma01`, `ptrace08` to `ptrace10` (the debug registers of a traced
  task), `uname01` and `newuname01` (the system name of `uname`): open.
