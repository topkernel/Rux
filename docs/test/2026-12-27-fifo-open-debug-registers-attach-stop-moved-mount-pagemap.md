A blocking open of a FIFO counts its end first; the debug registers of a
traced task; an attach to a stopped task waits for the trace stop; a moved
mount takes its row; `/proc/[pid]/pagemap`

Date: 2026-12-27; the gate closed on 2027-01-02. Worktree `ltp-exec`,
eight commits on main `6f6c55eaf`
(branch `ltp-r13`): five kernel changes and the archive of three probes.
Six rows of LTP go from FAIL to PASS: `pipeio`, `ptrace08`, `ptrace09`,
`ptrace10`, `mount06`, `mmap12`.

## Verdict

**1. A blocking open of a FIFO waited for the other end before it counted its
own.** A reader that blocks waited for a writer and a writer that blocks
waited for a reader, and neither was counted while it waited: two blocking
opens of one FIFO waited for each other for good, and a writer that did not
block found no reader and answered ENXIO. LTP pipeio (a named pipe, a writer
child and a reader parent that both block) was killed at the time limit of the
runner in every scan. The reference's `fifo_open` raises the counter of the
end it opens, wakes the partners, and only then waits (`wait_for_partner`) for
the counter of the other end to move.

**2. The debug registers of a traced task were not there.** `PTRACE_PEEKUSR`
and `PTRACE_POKEUSR` answered EIO for every word of `struct user` past the
register set. LTP ptrace09 writes DR0 and DR7 and was broken at the first
write; ptrace08 and ptrace10 read and write the registers too.

**3. An attach to a task that was already stopped returned before the task had
stopped for its tracer.** `PTRACE_ATTACH` queued a stop and returned at once;
the task left its stop and stopped for the tracer in its own time. A tracer
that wrote the task's registers right after the attach found nothing stopped
and got ESRCH (LTP ptrace08 and ptrace10). The reference sets
`JOBCTL_TRAP_STOP` and `JOBCTL_TRAPPING`, wakes the task, and returns from
`wait_on_bit` once the task is traced.

**4. A mount moved with MS_MOVE left its row behind.** The mount was attached
at the new target and a row was registered for it, and the row of the old
mountpoint stayed: the old path read as mounted and its unmount answered
EINVAL (LTP mount06 moves a mount and unmounts what is no longer mounted
there).

**5. `/proc/[pid]/pagemap` did not exist.** LTP mmap12 reads the entries of a
file mapping.

## How it was found

- pipeio: `pipeio.c` opens the named pipe with two blocking opens, a
  `wait_event_open` before the count in `fifo_open_file` said where the two
  waits met. The probe `fifoprobe` on the kernel of main: the three forms with
  two blocking opens did not come back within 8 s, and the writer that did not
  block answered ENXIO.
- ptrace08 to ptrace10: each was broken at its first write of a debug
  register, EIO for ptrace09 and ESRCH for the other two. The trace of the
  system calls of ptrace08 (tracefs, in the guest) showed the attach returning
  before its child had stopped again.
- mount06: its unmount of the old mountpoint answered EINVAL, and
  `/proc/mounts` still had the row.
- mmap12: its open of `/proc/self/pagemap` failed.

## The changes

- `fs/fifo.rs`: two more words on the peer count the opens of each end; the
  open counts its end and wakes the partners before it waits, and the wait
  watches the number of opens of the other end. An open that is interrupted
  takes its count back. A blocking reader waits only while no writer is open.
- `process/ptrace.rs`, `process/task.rs`: eight words on the task hold
  `u_debugreg[0..8]`; `get_debugreg` and `set_debugreg` answer as the
  reference's `ptrace_get_debugreg` and `ptrace_set_debugreg` (a breakpoint
  address in kernel space is EINVAL, DR7 is decoded without its reserved bits,
  there is no DR4 and no DR5). They are stored and answered; they are not
  loaded into the processor.
- `process/ptrace.rs`, `signal.rs`, `process/task.rs`, `process/exit.rs`: a
  request on the task (`ptrace_trap_stop`) makes its signal path stop for the
  tracer whatever the signal mask holds; `ptrace_stop` clears it once the task
  is stopped and wakes the tracer's queue; the attach sleeps there until then,
  or until a continue, a fatal signal, the tracer's death or a resume request
  withdraws it.
- `syscall/file.rs`: the legacy MS_MOVE path unregisters the row of the old
  mountpoint, as the `move_mount` path does.
- `fs/procfs/pagemap.rs` (new): the file, made at the read from the page
  tables of the task the description opened.
- `kernel/src/tests/fifo_open.rs` (nine rows), `ptrace_debugreg.rs` (seven
  rows).
- `userspace/probes/probes.tar.gz`: `fifoprobe`, `ptraceprobe`,
  `pagemapprobe`.

## Verification

Each row alone on the debug kernel of this tree, against the full scan of
round 12 (taken before the rebase onto `6f6c55eaf`; on the rebased tree the
six rows pass in the three runs of the families and in the full scan):

- `pipeio` from FAIL to PASS; the 30 rows of the pipe, FIFO and mknod family
  unchanged otherwise.
- `ptrace08`, `ptrace09`, `ptrace10` from FAIL to PASS; the 168 rows of the
  signal, wait, kill, ptrace, futex and scheduler families unchanged
  otherwise.
- `mount06` from FAIL to PASS; the 30 rows of the mount, unmount, chroot and
  mount-namespace family unchanged otherwise.
- `mmap12` from FAIL to PASS.
- The probes: `fifoprobe` passes its five forms (three timed out on main);
  `ptraceprobe` passes its turns of attach, three writes, a read, detach,
  continue and reap; `pagemapprobe` passes its 20 rows (the seek and read
  rules, an anonymous page, a file page, an unmapped page, the frame for root
  and hidden for a reader without CAP_SYS_ADMIN).
- The unit suites of the three architectures on the tree that lands: x86_64
  3696 of 3696, riscv64 3825 of 3825, aarch64 3554 of 3554. On the source of
  main (its `fs/fifo.rs` is the one the rows were first run against) the four
  rows of the blocked opens fail and the suite ends.
- The families of 775 tests, three runs on each kernel in turn, the kernel of
  main (`6f6c55eaf`) against this one: the six rows from FAIL to PASS in each
  of the three runs, and every other row the same on both kernels (632 PASS,
  43 FAIL, 7 CRASH and 93 TCONF on the kernel of main; 638, 37, 7 and 93 on
  this one, in each of the three runs).

## The gate

Tree `afe14a5cf` (the eight commits; the commit of the docs follows).

- Builds of the three architectures: rc 0. The minimal rootfs boots (2G). The
  riscv64 regression boot: rc 0, zero panics.
- Tier 1, two quiet boots of the release kernel (the second one for the two
  rows that were out of band in the first; no other virtual machine on the
  host at the start of each, and the Tier 1 boots of the OH stability lane
  beside the second one). In both: 1 banner, 0 panic, 0 OOM, 0 init exit;
  tick 100/s on every CPU; 1599 MB free; reclaim 0/s; census TERM 7 and 8,
  REFUSED 0; idle 97.0 and 98.3 percent; context switches 3275/s and
  3161/s; timer interrupts 458/s and 459/s; hrtimer softirqs 458/s and
  459/s; RCU softirqs 15.9/s and 15.8/s; null syscall 62 ns in both,
  clock_gettime 82 and 81 ns, read 393 and 404 ns, write 70 and 73 ns,
  nanosleep of 1 ms p99 1.046 and 1.038 ms. Twenty-four of the 26 bands pass
  in both boots. The two others are rates of what the image does in the
  window, and they take two values on every kernel. `syscalls_per_s` read
  8529 and 8887 here (above the band 7067 +- 1413) and 5710 on the kernel of
  main the same evening (in the band); of the 47 Tier 1 boots the two lanes
  have taken since December 23, 34 read 7346 to 9282 and 13 read 5185 to
  5756, and none reads in between. `fork_per_s` read 0.03/s here and 0.10/s
  on the kernel of main, against the band 0.07 +- 0.01; 15 of those 46
  boots are outside it (0.03 to 0.13). The kernel of main passes the other
  25 bands on its boot.
- Tier 2: five boards of this kernel, four of the kernel of main and three
  of the kernel built at the first, the third and the fourth kernel commit
  of the branch; p1_null 0.050 and p1_clock 0.070 on all twelve. The mean of
  each row over the five boards is between 0.87 and 1.15 of its mean over
  the four: context switch 0.155 to 0.170 against 0.165 us; copy-on-write
  fault 0.651 to 0.671 against 0.651 to 0.671 us; fork and exec 73.977 to
  74.619 against 74.108 to 75.941 us; pipe round trip 0.320 to 0.341 against
  0.301 to 0.320 us; mkdir and rmdir 36.8 to 52.2 against 40.4 to 50.8 us;
  write and fsync 6004 to 10145 against 5871 to 6758 us. Six rows step out
  of 20 percent in single pairs between the two kernels, and each of them
  differs by more than 20 percent between two boards of one kernel:
  `p5b_dgram_send` (0.341 once and 0.691 to 0.701 three times on the kernel
  of main), `p5c_stream_write` (0.331 to 0.431 on this kernel, 0.340 and
  0.341 on the other), `p5e_child_spin` (0.271 and 0.281 against 0.361 and
  0.370 on the kernel of main), `p6_mkdrmdir`, `p6_write_fsync` (one board
  at 10145 us, the others 6004 to 7702) and `p7_sleep1ms` (3.495 to 4.380).
  `p6_unlink` differs as much between boards of one kernel (11.3 to 17.4 us)
  without stepping out between the two. The three boards of the earlier
  commits show the same two values (`p5e_child_spin` 0.271, 0.361, 0.350).
- The full list (1,795 rows): 1171 PASS, 143 FAIL, 26 CRASH, 3 TIMEOUT, 3
  EXECFAIL, 2 WARN, 447 TCONF, against 1166, 148, 26, 3, 3, 2 and 447 on the
  kernel of main. Six rows from FAIL to PASS (the six above) and one from
  PASS to FAIL (`getrusage04`: a SIGCHLD the test did not expect reached it
  while it ran; the project guide lists the test among the flakes of a
  loaded host). `getrusage04` alone, twice on each kernel: PASS all four
  times.
- The OpenHarmony image: three boots per kernel, all six without a panic and
  at the lock screen. The third boot of this kernel printed one segfault of
  the `OS_IPC` thread of hiview at 3.77 s, at the point of the boot where the
  notes of the OH stability lane meet it (three of 84 boots in one of their
  series, two of 30 in another); this boot went on to the lock screen.

## Still open

- The debug registers are stored and answered, not loaded into the processor:
  a hardware breakpoint or watchpoint a tracer sets does not trap.
- `MAP_POPULATE` is accepted and does not fault the pages in (`pagemapprobe`
  prints it on its last line). LTP mmap12 only reports a page that is not
  present.
- A tracee whose group stop was in effect when the tracer attached runs on
  after the detach here: the stop took the SIGSTOP of the attach as its
  signal. In the reference that SIGSTOP stays pending, as its source reads
  (not run on a reference kernel), and the tracee is in its group stop again
  after the detach, until a continue.
- `remap_file_pages01` (the remapping of a shared file mapping is not
  implemented), `prctl10` (CR4.TSD), `vma01`, `uname01` and `newuname01` (the
  system name of `uname`): open. `mmap16` is broken at its setup, which fills
  a filesystem: not looked into.
