# The two timer slack options of prctl were swapped: LTP's nanosleep and clock_nanosleep tests never returned

Date: 2026-12-17. Worktree `ltp-hangs` (branch `ltp-hangs`), landed on
main `5d7040578` as one commit. Class: an option of a multiplexed call
bound to the wrong number, so that a call meant to read wrote.

## Verdict

**`prctl(PR_SET_TIMERSLACK)` is option 29 and `prctl(PR_GET_TIMERSLACK)`
is 30 in the reference's header; since 2026-12-04 the two arms of
`sys_prctl` were swapped.** A caller that only wanted to read its timer
slack therefore had the unused second argument of its call stored as
the slack. LTP's timer test framework (`lib/tst_timer_test.c`,
`timer_setup`) reads the slack at setup with no second argument, so the
register held whatever the call left there: 2^47-1 nanoseconds in the
runs looked at. `nanosleep_impl` rounds a request up to a multiple of
the slack, so the framework's first sleep of 1 ms was armed 140737 s
ahead, and nanosleep01 and clock_nanosleep02 were killed by their
watchdog at 30 s. prctl08 read 0 as the child's slack and prctl09 could
not set 200 us, for the same reason.

`383237e12`: the two arms take the reference's numbers and its code.
`PR_SET_TIMERSLACK` leaves a realtime task's slack alone and takes 0
as "back to the default"; `PR_GET_TIMERSLACK` returns the slack and
changes nothing.

## How it was found

The full LTP list had twenty tests killed by their watchdog. The two
clock tests were taken first because their last line before the kill
was the framework's own message:

```
tst_timer_test.c:369: TINFO: prctl(PR_GET_TIMERSLACK) = 0us
```

A slack of 0 is not a value the kernel hands out (the default is 50 us
and the reader rounds 0 up to 1 ns), so the call that printed it was
already wrong. The test's child sat in system call 35 (`nanosleep`)
with a timer of its own pending at an absolute time that never came
(10.24 s and 13.28 s after boot in two snapshots, both CPUs idle).

The clock and the timer wheel were checked before the call was: a
snapshot through the debugger shows the time-CSR track advancing, the
per-CPU monotonic ratchet moving and the one-shot timer armed again
after each expiry; a probe that sleeps 1 ms five thousand times, plain
and forked, takes 5.08 s on the same kernel. A breakpoint on
`nanosleep_impl` for the LTP child then showed the request and what it
was armed as:

```
NSLP#1 req={0 s, 1000000 ns}
ARM expires_time=1407378327794   (140737.832794 s)
```

3444240 (the time at the call) plus (2^47-1)/100 (the slack in ticks
of the 10 MHz time) plus one guard tick is 1407378327794: the request
had been rounded up to one multiple of a slack of 2^47-1 nanoseconds.

The commit that last touched the two arms is `8ce9d0a7b` of 2026-12-04
("fix PR_SET/GET_NO_NEW_PRIVS and TIMERSLACK option numbers"). Its
message says the numbers are 30 for the set and 29 for the get; the
reference's header says the opposite (`#define PR_SET_TIMERSLACK 29`,
`#define PR_GET_TIMERSLACK 30`). The NO_NEW_PRIVS half of that commit
(38 and 39) is right.

An earlier report from this lane said the kernel's clock was nearly
frozen. That was wrong: the probe that produced it compared a
microsecond clock against a millisecond limit (it printed 10078 ms for
a 10 ms interval). The clock was healthy; the call was not.

## The fix

`kernel/src/syscall/process.rs`, `sys_prctl`: the arm for 29 is the
set, the arm for 30 is the get. The set follows `kernel/sys.c`: nothing
for a task under a FIFO, round-robin or deadline policy; the default
slack for an argument of 0; the argument otherwise. The get returns the
slack.

What did not change, on purpose: the sleep rounds its length up to a
multiple of the slack. The reference does not do that; it applies the
slack as a range on the deadline (`hrtimer_set_expires_range_ns`), so
a sleep ends between its request and the request plus the slack. The
difference shows for a slack a caller set that does not divide the
length (1 ms with a slack of 300 us is 1.2 ms here and at most 1.3 ms
in the reference). No test in the list tells the two apart and it is
left as it is.

## Verification

LTP on x86_64 with KVM, each test alone on a debug kernel before and
after:

| Test | Before | After |
|---|---|---|
| nanosleep01 | killed by the watchdog, slack read as 0 us | 7 passed, slack read as 50 us |
| clock_nanosleep02 | killed by the watchdog | 7 passed |
| prctl08 | 6 passed, 4 failed ("Child process current_value is 0") | 10 passed |
| prctl09 | killed ("prctl set timerslack 200us failed") | 7 passed |

The measured waits of the framework after the fix (nanosleep01, then
clock_nanosleep02): 100 ms asked, 100.026 to 100.052 ms and 100.032 to
100.051 ms taken; 1 s asked, 1000.030 to 1000.040 ms and 1000.038 to
1000.043 ms taken.

The full LTP list (1795 tests) on the scan kernel of the fixed tree,
against the last accepted run, the tree of `624d98489`
(`irqstack/run/ltp-int.txt`):

| | Passed | Failed | Killed by a signal | Scan timeout | Not configured |
|---|---|---|---|---|---|
| Before | 1121 | 189 | 27 | 2 | 449 |
| After | 1126 | 184 | 26 | 3 | 449 |

Four rows are better (the tests above). Two rows that failed in the
last run under host load pass again (send02, setrlimit06). Two rows
were worse in this scan and were rerun alone: pselect01 failed one of
its seven waits with two other virtual machines of other sessions on
the host and passes 3 of 3 alone; fanotify13 was a scan timeout here
and killed by a signal in the last run, and alone it is skipped 2 of 2
(the kernel has no file handles by name, `AT_HANDLE_FID`).

The merge gate: builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 (all passed)
and riscv64 (all passed). Tier 1 of the performance gate on the release
image: 25 of 26 rows in band with one virtual machine of another
session up (`syscalls_per_s` 5604 against a floor of 5654), and 26 of
26 alone on the host (`syscalls_per_s` 8303, null call 66 ns,
`clock_gettime` 86 ns, read 406 ns, write 67 ns, 1 ms `nanosleep` p99
1.059 ms, tick 100 per second).

## What else the watchdog family showed

- **sigtimedwait01 and sigwaitinfo01 are not a kernel defect.** The
  guest's LTP is built with musl, whose `sigtimedwait()` repeats the
  call after `EINTR` (`do ret = do_sigtimedwait(...); while (ret ==
  -EINTR);` in musl 1.2.5; the loop is in the test binary at
  0x431050). The first case of both tests waits for exactly that error
  from a wait on an empty set while a child sends `SIGUSR1` every
  100 ms, so it can never end. A breakpoint count shows the test
  process entering `rt_sigtimedwait` again after each signal. The
  kernel's side is right: the same six cases in a static probe built
  with glibc return `EINTR` after 0.100 s, return the signal number
  with the sender's pid and `SI_USER`, and work for a blocked signal
  too. The same probe built with musl never returns (60 wake-ups in
  6 s).
- **inotify03 blocks in the read after an unmount**: the unmount
  reports no `IN_UNMOUNT` and `IN_IGNORED`. Separate change.
- **The guest's `/bin/sh` is toybox and has no `read` builtin**: every
  `read` answers "No such file or directory" with status 127, from a
  file, a pipe or a here-document. Shell tests of the list that read
  a line fail for that reason and not for the kernel; which ones, is
  not counted yet.
- `hres-gate stuck` is printed once per CPU on a healthy boot: its
  counter takes every expiry interrupt for a stuck one, and its rate
  limit compares jiffies with 10 MHz ticks. The print is wrong, the
  timer is not. Not changed here.
- `/proc/<pid>/wchan` names a symbol that is not where the task sleeps
  (`resolve_vpid` for a task in `nanosleep`). Not changed here.

## Not covered

A `PR_SET_TIMERSLACK` on a task under a realtime policy: the unit
suite's runner is not such a task and LTP has no test for it.
