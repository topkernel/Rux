# The sleeping mutex could lose a wake: tasks slept behind a free lock (LTP ftest01, ftest02)

Date: 2026-12-19, landed 2026-12-23. Worktree `stack16` (branch
`mutex-handoff`), nine commits on main `daa400730`: the reference
shape with its model and tests (`f1eca6756`, `15a41a6b5`,
`e63b0c344`, `f0d24c8ed`, `fc8048bd0`, `310e448bb`, `7e4596282`),
and two that its own gate made necessary (`43c2b8f97`, `ed14c5524`).
Classes: a hand-made lock protocol with a step in which the lock is
free and nobody owes a wake; and, in the replacement, a hand-over that
ran after the release and made two tasks owners of one lock.

## Verdict

**The hand-off protocol of `SleepMutex` (kernel/src/sync/mutex.rs)
could drop a wake, and since 2026-12-11 nothing bounded the stall.**
The protocol was hand-made: a wake token per waiter, a count of
waiters as the gate for newcomers, and a hand-off epoch. A release
woke the first waiter at every nesting level, also while the owner
still held the lock inside a nested section. The woken waiter spent
its token, failed, left the queue and was about to register again; if
the owner's outer release ran in that moment it found the queue empty
and dropped its wake (it only moved the epoch). The woken waiter
registering again and a newcomer arriving then both parked behind a
lock that was free. No owner was left, and a release was the
protocol's only waker.

Until `155c173ca` (2026-12-11) a 5 second self-wake timer ended such
a stall; that commit removed the timer, and the stall became
permanent. On the LTP ftest slice it came in about 3 boots of 100:
`EXT4_BIG_LOCK` free, five or six waiters in state D, every later user
of the file system behind them.

`SleepMutex` now has the shape of the reference mutex
(`kernel/locking/mutex.c`): one owner word with the owner's pid and
three flag bits (waiters, hand-off, pick-up), a FIFO wait list under
one spinlock with each waiter's node on its own stack (INV-SY-9), and
an unlock that frees the word first and then wakes the first waiter
under the wait lock, or makes that waiter the owner when the hand-off
is demanded. The first waiter that cannot take the lock demands the
hand-off; a nested release wakes nobody. There is no waiter count,
wake token or epoch any more: a waiter is on the list with its sleep
state set before it tries the lock, and the unlock finds it there.
Recursion by the owner, `lock_killable`, the RT hand-over and PI
registration, the force-release at `do_exit` and the spin degradation
for callers that cannot sleep are kept. A guard dropped by a task
that does not own the lock panics at the use site
(`SLEEPMUTEX-RELEASE-NOT-OWNER`) instead of corrupting the nesting
level.

**The first day of the new shape had a second defect, which its gate
found on the OpenHarmony image: 9 of 20 boots stopped at about 2 s at
that panic.** On an rt lock an unlock made the RT-class waiter it had
picked the owner also after the release exchange. Between the
exchange and the wait lock a caller that never queued could take the
free lock; the hand-over then rewrote that caller's owner word, and
the woken waiter took the lock as well: two tasks inside the ext4 big
lock. The reference never releases before a hand-over. An unlock now
hands the lock over only while the word still names it; the pick
decides whom it wakes, and an RT-class waiter asks for the hand-off
like the first waiter (the section "The second defect").

## How it was found

1. The LTP ftest01 and ftest02 scans of the OH stability round hung
   in about 3 boots of 100 (7 stalls in 230 boots of the slice on
   main's kernel). A dump of a stalled boot showed the file system's
   big lock free with five or six of its waiters asleep.
2. The loom file of the verification model said so itself: with three
   or more waiters the old protocol has interleavings that strand a
   waiter, and the 5 second timer bounds them. The timer was removed
   from the kernel on 2026-12-11; the model kept it. The sync check
   reported `sync/mutex_model` out of sync on main for eleven days.
3. The model reproduces the strand step by step, with no timer
   (`kernel/verify/src/sync/mutex_model_test.rs`,
   `legacy_protocol_strands_the_woken_waiter_and_a_newcomer`), and
   the same steps in the kernel's new protocol deliver the lock.

## The strand, step by step

The owner is in a nested section (depth 2) and one waiter is counted
and parked.

1. The inner release frees nothing but wakes the first waiter.
2. That waiter spends its token: the lock is held, so it fails. The
   waiter is off the queue, before its next registration.
3. The outer release finds the queue empty: its wake is dropped and
   only the hand-off epoch moves. The lock is free.
4. A newcomer is refused by the gate (the woken waiter is still
   counted) and registers with a snapshot of the new epoch; the woken
   waiter registers again with the same snapshot.
5. Two waiters are counted, neither holds a token, nobody owns the
   lock, and no release will ever run. Both park for good.

Without the newcomer the woken waiter is rescued (it is the only one
counted, so its registration may take the free lock), which is why
the stall needs three parties and is rare.

## The changes

| commit | change |
|---|---|
| `f1eca6756` | `SleepMutex` in the reference's shape: owner word with flags, FIFO wait list under `wait_lock`, hand-off and pick-up, the use-site panic for a release by a non-owner; the four unsafe blocks of the list and `unsafe impl Send for WaitList` in `kernel/src/sync/unsafe.rs` |
| `15a41a6b5` | the `VW-EXT4LOCK` line of the on-demand report prints the owner word's queue bits (`flags=` instead of `wokenflag=`) |
| `e63b0c344` | the verification model follows the kernel's steps (`try_step`, `unlock_step`, `handoff_step`, `owns`; INV-M0 to INV-M6); the old protocol stays as `legacy::TokenMutexState`, the planted bug |
| `f0d24c8ed` | unit tests of the sleeping mutex |
| `fc8048bd0` | the loom harness sets its preemption bound through the builder's field (loom 0.7.2 has no method of that name; `e63b0c344` did not compile under `cfg loom`) |
| `310e448bb` | the `mutexstrand` probe joins the archive |
| `7e4596282` | every wait of a unit test's thread on another thread has a bound (`spin_until`) |
| `43c2b8f97` | the hand-over after the release is gone: an unlock hands the lock over only while the word still names it; an RT-class waiter asks for the hand-off; `handoff()` checks the releaser's word. The loom model carries RT mode and keeps the old shape as the second planted bug; the unit suite gains the rt hand-over check |
| `ed14c5524` | the release checks that its task owns the lock on every path (the nested release too, and when there is no level); the guard names its taker and the place |

## Verification

Gate on the tree of the nine commits on main `e6f98e737`
(`run/gate-mutex2.log`; landed as `ed14c5524`, rebased onto
`daa400730`, which adds one documentation commit). The gate before
the hand-over fix (`run/gate-mutex.log`, the tree of 2026-12-22
before the fix) passed every step but the OpenHarmony series, which
is where the second defect showed.

- The stall on the target: the LTP ftest slice on the new debug
  kernel, x86_64 and KVM, 150 boots, 0 stalls
  (`run/ftestcatch-hm.log`, 2026-12-19). Main's kernel on the same
  slice: about 7 stalls in 230 boots. At 3 stalls per 100 boots the
  chance of 0 in 150 is about 1 percent.
- The `mutexstrand` probe (`scripts/test/ftlike_boot.py --src
  test/mutexstrand.c --name mutexstrand --marker "STRAND PROBE
  RESULT:"`): the work shape of ftest01. It did not hit the stall in
  26 boots on the kernel before the fix (`run/strand-main1.series`,
  `run/strand-main2.series`). It stays as the load of the class.
- The model: `python3 scripts/verify_sync_check.py sync/mutex` is in
  sync. The verification crate: 1158 tests pass.
- loom, preemption bound 3, no timer: twelve scenarios pass in 9 s
  (`run/gate-mutex2.d/host-checks.log`); the old protocol in the same
  shape ends with `STRAND: waiter ... parks behind a free lock`, and
  the first day's hand-over after the release ends with `two owners:
  pid 3 holds the lock, pid 2 takes it`.
- kani: the step invariants for every representable word and INV-M5
  for every disciplined sequence of five operations, four proofs
  (`run/kani-mutex.log`).
- The unit suites: x86_64 3508 passed, 0 failed; riscv64 3609 passed,
  0 failed; aarch64 3347 passed, 3 failed (the three `kprobe`
  argument capture tests that fail on main as well). The nine checks
  of the mutex group pass on all three.
- Builds of x86_64 (debug and release), riscv64 and aarch64; the
  minimal system at 2G, 4G and 8G; the riscv64 boot check.
- The full LTP list (1,795 tests, x86_64 and KVM): 1147 PASS, 163
  FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 4 WARN, 0 POISON, 449 TCONF,
  against 1144, 163, 26, 3, 3, 5, 2, 449 in the scan of the last
  accepted gate (the kernel of the HDF round): nothing worse, three
  better. The eight tests of the ftest family pass; in that scan
  ftest02 and ftest05 were parked after each had stopped the scan
  once. Against the scan of the first gate, the kernel before the
  hand-over fix (1142, 167, 26, 3, 3, 5, 0, 449), nothing is worse and
  five are better: the four timing tests that failed there
  (`clock_gettime01`, `getrusage04`, `pselect01`, `pselect01_64`) and
  `msgstress01`. The four timing tests, run twice more in isolation,
  pass 4 of 4 and 3 of 4 (`getrusage04` failed once; a precision test
  that flakes under host load).
- Tier 1 on the release kernel, two boots: 25 of the 26 rows in band
  each time. `syscalls_per_s` 7966 and 7634 and `fork_per_s` 0.07, out
  of band in the first gate, are in band now; null 63 and 66 ns, read
  387 and 384 ns, write 67 and 69 ns, nanosleep-1ms p99 1.068 and
  1.049 ms; census TERM 7 and 6, REFUSED 0; tick 100/s on both CPUs.
  The first boot had one foreign VM up at its start, the second was
  the isolated rerun on a quiet host. The row out of band both times
  is `op_clock_gettime_avg_ns`: 106 and 115 ns against a band of
  85.5 ± 17.1. It is not the change. On the same host in the hour
  after, with no other VM up, main's kernel of the day read 108 and
  112 ns and the kernel of the branch before the hand-over fix read
  109 ns (`run/t1-ab.out`); that same kernel had read 80 ns twelve
  hours earlier. The row comes in two levels on this host, 78 to 94 ns
  and 107 to 116 ns, whatever the kernel: on 2026-12-19 between 17:17
  and 18:35 six boots read 107 to 116, two of them on main's own
  kernel (116 and 110). `clock_gettime` takes no sleeping mutex, and
  read and write equal the first gate's (388 and 70 ns; here 387, 384
  and 67, 69 ns). The vCPU threads sat on host CPUs 0 to 4 and 16 to
  18 in all three boots of the comparison (`run/t1-ab-psr2.out`);
  which of the two levels a boot gets is not settled (a follow-up for
  the perf gate, not for this change).
- Tier 2 beside main's release kernel of the HDF round, one pbench
  board each in the same gate run, this kernel's first and main's
  right after it (microseconds): `p1_null` 0.050 against 0.050,
  `p1_clock` 0.060
  against 0.060, `p2_ctxsw` 0.170 against 0.165, `p4_fork_exit` 40.35
  against 40.45, `p4_fork_exec` 72.53 against 73.11, `p5a_pipe` 0.291
  against 0.310, `p6_stat` 0.351 against 0.351, `p6_openclose` 0.651
  against 0.661, `p6_getdents` 31.75 against 32.24, `p6_mkdrmdir`
  35.54 against 36.79, `p6_unlink` 13.23 against 12.30, `p6_append`
  0.671 against 0.761, `p6_write_fsync` 5996 against 5911,
  `p7_sleep1ms` 4.240 against 4.287. Every row is within 20 percent of
  main's board or better (the widest: `p6_unlink` 7.5 percent higher,
  `p6_append` 12 percent lower). In the three boots of the comparison
  the null syscall read 56 and 59 ns on main's kernel, 67 on the
  kernel before the fix and 66 on this one in the isolated boot
  (band 67 ± 13.4). The gate script also prints FAIL for seven pbench
  rows against its own anchor, the debug-class board of the SP-7 round;
  its note says to treat those as a lead, and every median is below
  that anchor, six of the seven by four times or more.
- The OpenHarmony image, x86_64 and KVM: 30 boots reached the lock
  screen, none stopped at the logo and none panicked: 8.0 s once, 9.0 s
  seven times, 9.1 s five times, 10.1 s seventeen times. One boot
  started late (the host's doing) and was replaced
  (`run/ohseries-mutex2.out`).

## The second defect: a hand-over after the release

**How it was found.** The first gate passed its builds, boots, three
suites, the LTP list and the perf tiers, and then its OpenHarmony
series stopped: boots 4 to 7 of 7 ended at the logo at about 2 s
(`run/ohseries-mutex.out`). Two more series of the same kernel with
the release check printing the guard: 9 of 20 boots stopped with

    SLEEPMUTEX-RELEASE-NOT-OWNER: pid 542 drops a guard of EXT4-BIGLOCK taken by pid 542 ... owner word 0x43101 (pid 1073)

The task that dropped the guard was always the task that had taken
it, one task per pid: not a guard handed to another task and not a
duplicate pid. The owner word named another task with queue bits set.

**The trace.** A ring of the last lock events of the ext4 big lock
(a hunt instrument, removed again) showed one round
(`run/ohstall-mfx2-1-serial.log`; pid in hex: 0x22e 558, 0x2a9 681,
0x243 579, 0x453 1107):

    take       pid 681  depth 1  owner 0x2a901  file.rs:1169
    drop       pid 681  depth 1  owner 0x2a901  file.rs:1169
    free-slow  pid 681  depth 0  owner 0x2a901  file.rs:1169
    released   pid 0    depth 0  owner 0x1
    take       pid 579  depth 1  owner 0x45305  mod.rs:2670
    handoff-to pid 1107        owner 0x45305
    drop       pid 579  depth 1  owner 0x45305  mod.rs:2670   -> panic

681 releases the lock (the owner word is the waiters bit alone). 579,
which never queued, takes the free lock. 681's unlock, now under the
wait lock, hands the lock to 1107, the RT-class waiter it had picked,
and rewrites the owner word 0x24301 (579) to 0x45305 (1107, with the
pick-up bit). 579 runs on as the owner, 1107 takes the pick-up: two
owners. 579 is the first to release and finds 1107's word.

**The cause.** The unlock released the word first and took the wait
lock after, as the reference does, so that later callers can go on at
once. Under the wait lock it handed the lock over when the hand-off
was demanded or when its pick was an RT-class waiter. The second
condition is the kernel's own extension of the reference (the
reference's `struct mutex` has no priority hand-over; PREEMPT_RT
replaces it by rtmutex), and it ignored what the first condition
implies: after the release the lock belongs to whoever takes it. The
reference never releases before a hand-over: `__mutex_unlock_slowpath`
hands over only with `MUTEX_FLAG_HANDOFF` set, and then it leaves the
owner word in place; `rt_mutex_unlock` changes the owner under
`wait_lock` without releasing first.

**The fix** (`43c2b8f97`).

1. An unlock hands the lock over on the hand-off branch only, where
   the word still names the releasing task.
2. An RT-class pick without the hand-off demanded is the waiter the
   unlock wakes and routes the boost to. It takes the free lock; when
   a caller got there first, it asks for the hand-off as the first
   waiter does, and that caller's unlock makes it the owner.
3. `handoff()` checks that the word names the releasing task and that
   no hand-over is pending (the reference's two warnings there) and
   panics otherwise (`SLEEPMUTEX-HANDOFF-NOT-OWNER`).
4. The release checks its owner on every path (`ed14c5524`): also on
   the nested release, where a wrong task used to lower the owner's
   level silently, and also when there is no level.

**Why the model did not catch it.** The loom harness said RT mode
"only changes WHICH waiter an unlock hands the lock to; the hand-off
itself is the same step", and left it out. RT mode also changed when
the step ran. The model now carries RT mode's control flow and keeps
the first day's shape as a second planted bug
(`rt_handover_after_release_makes_two_owners`: an RT-class waiter
queued, a third caller that takes the free lock between the release
and the wait lock; it passes when a take finds the other task's
guard). The take check is new in the model: a guard per task, from
its take to its release. The in-section counter of the scenarios
alone missed the second owner in the interleaving loom reaches first,
where the first owner has left the section before the second enters
it; there the old shape fails at its release check instead.

**Verified.** loom: the three rt scenarios (an RT-class waiter with a
caller at the lock; the same with a nested owner; an RT-class waiter
that is killed) pass on the fix, together with the eight earlier ones
and the two planted bugs. Unit suite: the rt hand-over check, 300
rounds of a holder that lets go once a waiter is queued, an RT-class
waiter that must come through every round, and a caller taking and
releasing the lock in a loop. Target: the gate's series of the
final kernel, 30 of 30 boots at the lock screen and no panic.

## Found on the way

1. **A model out of sync is a finding.** The model had kept a timer
   the kernel lost, so it stayed green while the kernel could strand;
   the sync check said so and was left red. The coding standard takes
   the rule (section 9, rule 19).
2. **A hand-made lock protocol with a wake token.** The token made
   the woken waiter leave the queue before it held the lock, which is
   the step with no waker. The coding standard takes the rule
   (section 3, rule 25).
3. **The first version of the killable check stopped the suite.** A
   spawned thread waited for a flag that only the runner sets, and the
   runner (the boot task, pid 0) runs again only when every kernel
   thread is blocked or finished (section 9, rule 7). The roles now
   coordinate among themselves and the runner only polls.
4. **A model that leaves out a mode leaves out when its steps run.**
   The coding standard takes the rule (section 9, rule 19) and the
   hand-over rule (section 3, rule 25).
5. **Two boots of the fixed kernel stalled at the logo while the host
   was compiling:** the `usb_host` crash the image has (a null pointer
   in `DdkListenerMgrAdd`), no kernel line. On a quiet host the same
   kernel reached the lock screen in 9 of 9 boots. A busy host makes
   that stall more likely; it is not read as a kernel regression
   without the kernel's own lines.
6. **EIO from `mkdir`, `create` and a flush in two suite runs outside
   the gate** (one check in the first, nine in the second), with no
   kernel line: the block layer's 10 second wait prints when it
   times out and no timeout happened, so the device had answered with
   an error. The host was out of memory during both runs (21:10 to
   21:35: 2 to 3 GB free, 8.6 to 10.9 GB of swap in use, load 22 to
   28). On the quiet host the same image passes 3486 of 3486 in the
   gate. Logs: `run/gate-mutex.d/suite-x86_64-second.log`,
   `run/gate-mutex.d/suite-rerun-freshimg.log` (the second is a byte
   copy of the first image, stopped at group 290).

## Not verified

- The stall is gone by count: 150 boots against a rate of 3 percent.
  A longer series on the LTP slice, and one on riscv64 and aarch64
  (the hunt ran on x86_64 with KVM), was not taken.
- Whether the wait of `fdreapd` for an RCU grace period is the same
  class was not looked at.
- The hand-over fix is checked by the model (every interleaving of
  three and four tasks at preemption bound 3), by the unit check and
  by the OpenHarmony series. A target stress with RT threads
  contending for the file system's big lock was not taken; the LTP
  list has no such test, and the rt hand-over check of the unit suite
  is the load of the class.
- The sync check stays red on main for `mm/vma`, `mm/vma_manager` and
  `sync/spinlock`; the unsafe gate reports 1551 regions outside the
  ledger on main, and this change adds four blocks and one `Send`
  implementation to that list (`kernel/src/sync/unsafe.rs`).
