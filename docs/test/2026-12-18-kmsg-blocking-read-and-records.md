# /dev/kmsg: a blocking read ignored a pending signal, records came out without their facility and cut short, and a print of a dying task could silence the console

Date: 2026-12-18. Worktree `ltp-hangs` (branch `ltp-hangs`), five
commits on main `32bbecd43`: `759132c6f`, `b491d46ea`, `80c239de4`,
`e93b271a3` and `0d312e2bd`. Classes: an interruptible wait that goes
back to sleep without looking at the signal it was woken for; a record
interface whose edge inputs (a new reader, an overwritten record, a
short buffer, a seek) followed local habits instead of the reference's
rules; a diagnostic print in a context that must not be switched out.

## Verdict

**1. LTP kmsg01 was killed by its watchdog at 30 s in every scan
(`759132c6f`).** The test forks a child that reads a blocking
`/dev/kmsg` descriptor and kills it with SIGTERM. The reference's read
waits with `wait_event_interruptible` and answers `-ERESTARTSYS` when a
signal is pending. Here the wait was interruptible too, but the loop
went straight back to sleep, so the child never left the read. The read
ends now when a signal is pending.

**2. The checks behind that one failed as well (`b491d46ea`,
`80c239de4`, `e93b271a3`).** The test failed three more checks once it
reached them. A line written to `/dev/kmsg` by user space came back
with facility 0: the reference takes the level from the low three bits
of the `<N>` prefix and the facility from the rest, and gives
`LOG_USER` to a line with no prefix. A new reader started at record 0
instead of the first record the ring still holds. A reader whose record
the ring had overwritten was moved to the first record still in the
ring without a word; the reference answers `EPIPE`. A buffer too small
for the record got the head of the record; the reference answers
`EINVAL` and consumes the record all the same. `lseek` took an offset;
the reference answers `ESPIPE` for one, 0 for every supported seek, and
has its own rules for `SEEK_SET`, `SEEK_DATA` and `SEEK_END`. After
the three commits kmsg01 passes 11 of 11.

**3. Two boots of the Tier 1 image lost the kernel console for the
rest of the boot (`0d312e2bd`).** The last line on the console was cut
inside `TERM-DESCHED engaged`, a print of the scheduler's last
deschedule loop. The task that prints there is in a terminal state
already: a preemption in the middle of the print switches it out for
good, and what the print holds is never released. That is this CPU's
printk re-entrancy guard (every later record of that CPU is dropped) and
the console emit lock (every later console line is skipped). In that
state the Tier 1 rows that count console activity read far below their
bands (census 2 against 8, 5314 system calls per second against about
8000). The four prints of the loop run with preemption off now.

## How it was found

kmsg01 was killed by its watchdog at 30 s in every scan. With the
signal case fixed the test ran on to its first injected message and
rejected the facility it read back, then each of the other checks in
turn; each was compared with the reference's `devkmsg_open`,
`devkmsg_read`, `devkmsg_write` and `devkmsg_llseek`.

The console loss showed as a Tier 1 boot whose rows sat far below their
bands on a kernel whose diff touches none of those paths: census 2
against 8, 5534 system calls per second against about 8000, the
console silent from 0.49 s on. Its last console line was cut inside
`TERM-DESCHED engaged`. In that state a line written to `/dev/kmsg`
from the guest did not reach the ring, and no console line came after
it: the printk re-entrancy guard of one CPU and the console emit lock
were both still taken. The loop prints after the task has stored its
terminal state, so a task switched out inside the print is not run
again and releases neither. Short serial boots taken to measure how
often it happens: 2 of 15 on this round's kernel, 0 of 9 on main; the
prints are older than this round, and what raised the count was not
established.

## The changes

`kernel/src/printk.rs` (the `/dev/kmsg` file): a blocking read returns
`-ERESTARTSYS` when a signal is pending, as `wait_event_interruptible`
does. A record carries its facility; a line of the kernel's own has 0
and a line of user space has `LOG_USER`. A new reader starts at the
first record the ring still holds; that state of one open file
description is set from the file's open hook, which `80c239de4` adds
to the operations table (`kernel/src/fs/file.rs`, `kernel/src/fs/vfs.rs`).
A reader whose record was overwritten is set to the first record still
in the ring and gets `EPIPE`. A buffer too small gets `EINVAL` and the
record is consumed. `lseek` follows `devkmsg_llseek`.

`kernel/src/sched/sched.rs`: `schedule_dead_never_returns` prints its
four diagnostics with preemption off; a reschedule requested meanwhile
is honored by the `schedule()` that follows.

## Verification

kmsg01 alone, before: killed at 30 s; after: 11 of 11.

The full LTP list (x86_64 with KVM, 1795 rows). On `e93b271a3`: 1130
passed, 180 failed, 26 killed by a signal, 3 scan timeouts, 3 not
executed, 4 warnings, 449 not configured, against the last accepted
run (main `32bbecd43`): 1129, 181, 26, 3, 3, 4 and 449. One row is
better (kmsg01); none is worse. On `0d312e2bd`, the tree that lands:
1130, 180, 26, 3, 3, 4 and 449. Two rows are better (kmsg01;
getrusage04, which is intermittent); one is worse (select02: 19 passed
and 2 failed in the scan, against a pass before). select02 alone on the
same kernel afterwards: 2 passed of 2 with the host otherwise idle, 1
passed of 2 while another virtual machine ran on the host. Its failing
check compares measured select times against a threshold; it is a
timing test.

Builds of x86_64 (debug and release), riscv64 and aarch64; the riscv64
boot check; the unit suite on x86_64 (3349 passed), riscv64 (3461
passed) and aarch64 (3199 passed, 3 failed: the three `kprobe`
argument capture tests of the round before).

Tier 1 on the release image. Four runs of this round's kernels:

| run | kernel | rows out of band |
|---|---|---|
| first | `e93b271a3` | `fork_per_s` 0.03 (band 0.07 +- 0.01), `op_write` 83 ns (band 68.5 +- 13.7) |
| rerun | `e93b271a3` | `fork_per_s` 0.03, and the console loss of verdict 3 (`census_term` 2, `syscalls_per_s` 5534) |
| third | `0d312e2bd` | `syscalls_per_s` 5313 (band 7067 +- 1413), `fork_per_s` 0.05, `op_clock_gettime` 109 ns (band 85.5 +- 17.1) |
| fourth, host otherwise idle | `0d312e2bd` | none: 26 of 26 in band |

The fourth run: system calls 8266 per second, `fork_per_s` 0.07, null
call 70 ns, `clock_gettime` 86 ns, read 388 ns, write 70 ns,
`nanosleep` of 1 ms p99 1.074 ms, tick 100 per second on both CPUs,
census 8 and 0. The three earlier runs each had different rows out of
band, in the direction of a slower machine. That points at the load of
the host and not at the change, which touches none of the measured
paths; the number of forks of the whole boot was the same on this
kernel and on main (1010 against 1012). It was not established what
the load was. Main of the
time on the same idle host, seven minutes later, was in band in every
row too: system calls 8319 per second, `fork_per_s` 0.07, null call 68
ns, `clock_gettime` 82 ns, read 383 ns, write 71 ns, `nanosleep` of
1 ms p99 1.052 ms.

Tier 2, three pairs of boards against main, each pair with equal null
call and `clock_gettime` rows. First pair: one row past 20 percent,
`p6_write_fsync` 6945 against 5730 us. Second pair: `p6_write_fsync`
6324 against 5587 us (13 percent), and one other row past 20 percent,
`p6_unlink` 11.69 against 9.39 us, which in the first pair ran the
other way (10.70 against 12.15 us). Third pair, the tree that lands
against main: no row past 20 percent. The two rows that moved are
known to swing between single boards; the diff of this round touches
no path of either.

## Rows of the list that are not defects of the kernel

The same binaries from the image, run unprivileged on the reference
kernel of the host, with the image's libraries: rt_sigprocmask01,
rt_sigaction01, rt_sigsuspend01, vma05_vdso, openfile, shmat1,
ht_affinity, recvmmsg01, sigtimedwait01, sigwaitinfo01 and
nfs05_make_tree fail there the same way. The three `rt_*` rows die on
any kernel: the test library installs a signal action without a
restorer and the test library of the image is built without one.
acct02_helper and the cpuctl and sched_* helpers are programs other
tests call, not tests.

## Still open

getrusage04 and select02 are intermittent in both directions.
`p6_write_fsync` and `p6_unlink` swing past 20 percent between single
boards; a board is taken as evidence only next to a board of main with
equal `p1_null` and `p1_clock` rows.
