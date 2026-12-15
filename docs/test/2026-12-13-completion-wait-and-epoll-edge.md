# The stock OH image's boot stalls had two causes in the kernel, and one
# in the measurement

Date: 2026-12-13 (report written 2026-12-15, when the round reached
main with the binder round of that date). Lane: irqstack, branch
`boot-walk`. Twenty-five commits, `73db834cb` to `2c1a4c284`, on main
`3ff14e61f`. Class: two defects that stopped a boot before its console
came up; a busy wait that took one CPU for most of a boot; lost
edge-triggered events of three file types; five older defects, each
with its reproducer.

## Verdict

1. **A wake of an empty wait queue was decided without a fence**
   (`ea33e4dad`). `WaitQueueHead::wake_up` skips the list lock when
   the waiter count reads 0. The count is only changed under that lock,
   but the waker's condition store could still be in its store buffer
   when the load was satisfied, and a sleeper whose increment landed
   after that load could re-check the condition, miss the store and
   sleep on a completed event. On the image `msdp` slept in
   `IoCompletion::wait` for its 10 s deadline while holding the
   filesystem's big lock, twenty tasks waited on that lock with init
   among them, and no request was in flight. `empty()` confirms a zero
   reading with a second load after a full fence, as the reference
   requires before `waitqueue_active()`.
2. **The polling exit of the completion wait skipped the delivery
   drain** (`6e28897a3`). `wait` polls `done` for about 14 us before it
   sleeps and returned at once from there; for a direct read the
   completion is one of 64 in a heap array that the caller frees when
   `wait` returns. Measured: the walker's decrement landed in the next
   owner's count (20 overruns of 14 to 15 s in 180 s), or its wake took
   the list lock of memory that was no longer a completion, in the
   block device's interrupt: a hard lockup of that CPU and the 10 s
   deadline for every other reader. `wait` has one exit and it drains.
3. **The stack reaper busy-waited** (`fd9779a5d`). It went back to the
   top of its loop whenever its FIFO was non-empty, and an entry is
   released after HZ/2 of queue age: with threads exiting, the thread
   ran one CPU at 100% for most of the boot (4.85 CPU-seconds in the
   first 10 s). It arms a timer for the due jiffy of the oldest entry
   and sleeps.
4. **Edge-triggered epoll entries lost the next event of inotify,
   netlink and signalfd descriptors** (`506b678f2`, `748d87b92`,
   `43befbf34`). epoll emulates the edge with the mask an entry
   reported last time, and a producer clears it through the epoll
   notification; these three producers only woke their own wait queue.
   Captured on the image at 5.3 s into a boot: all eight CPUs idle,
   init parked in the event-driven epoll wait, every service waiting
   for init.
5. **The same unfenced read in the epoll registry's shard count**
   (`ce451e964`), found by an audit for the pattern of 1, not
   reproduced. **Its cost, and where it went** (`964f8b5b1`): the
   fence costs about 25 ns and a pipe event paid it twice; the pipe
   now notifies right after the wake of its own queue, which already
   ran a full barrier. Pipe ping-pong 0.305 against 0.301 on main's
   kernel of the day (process ping-pong 0.152 against 0.158); with the
   fence on every notification they were 0.361 and 0.188.
6. **The hard-lockup detector counted one sample twice**
   (`a1e0a5cd0`): one NMI can run the handler again with no second one
   sent, and two equal timer counts microseconds apart met the
   two-sample rule (`BUG: hard lockup - CPU#7 stuck for 0s!` in 3 of
   5 ordinary boots). A frozen count counts only between samples at
   least half a period apart.
7. **Older defects, each with its reproducer.** Two attachments of one
   shared memory segment merged into one record and a detach removed
   the neighbour (`49bc9f466`, LTP `shm_test` SIGSEGV; the two commits
   are on main since 2026-12-14); an attach that names no address chose
   its gap and inserted under two holds (`6983f56d7`); the directory
   lookup built an entry per name it passed (`73db834cb`: a cold
   `fstatat` over an 11867-entry directory 25.6 us instead of 337);
   `setns` left the cwd inside the sandbox it left (`9c4f478bb`); a
   path walk crossed a mount attached by a namespace created inside
   the walker's (`d3f451f8e`: init's `restorecon /mnt/sandbox` walked
   a nested path for 3.5 s on every boot); a datagram sender took its
   cached peer's lock twice and spun on it with interrupts off
   (`368a6c6e8`: hilogd's send thread at 0.9 s in 1 boot of 100, the
   screen stayed black); the zone's free lists were singly linked
   (`1cbcce5b7`: 64k frees whose buddies sat deep in the order-0 list
   took 7351 ms before and 40 ms after, and the monopolist line of the
   scheduler tick appeared in 7 of 167 captured boots, all abnormal);
   a mapping that replaced another left a hole between the teardown and
   the install (`1adddfeee`: the C library of the image overlays a
   slice of its CFI shadow 4.5 to 8.2 thousand times per boot, and the
   `__cfi_slowpath` segfault was in 44 of 100 boots); `mremap` with
   `MREMAP_FIXED` installed the destination before its content existed
   (`5879115ab`: a reader read 50 to 62 thousand half-copied pages in
   20000 rounds of the reproducer on an intermediate build, none with
   the fix); `SO_PEERCRED` and `SCM_CREDENTIALS` carried the thread id
   of the sender (`2c1a4c284`: the pid is the process id now, as
   `task_tgid` makes it; `test/peercred.c` read thread ids in 7 of 7
   answers before and the process in 7 of 7 after). And `mremap` no
   longer prints its fixed moves (`86690d3a6`).

## Reproducers

Guest sources in `userspace/probes/probes.tar.gz` under `test/`, boot
drivers in `scripts/test/`.

| Probe | Before | After |
| --- | --- | --- |
| `iowait_boot.py` (four tasks looping on direct 4 KiB reads, 180 s) | 8 stalls of 10 s | none |
| `etedge_boot.py`, 200 rounds per producer | pipe 200, inotify lost at 2, uevent lost at 2, sigfd lost at 2 | 200 on each; host kernel 200 on pipe and sigfd |
| `dgramre_boot.py` | the first send never returns, the watchdog prints its line | 200 of 200 rounds delivered |
| `freewalk_boot.py` | 7351 ms | 40 ms (38 ms without a merge) |
| `movefix_boot.py`, 20000 rounds | the reader dies in round 1 | zero words 0 (5 of 5), half-copied pages 0 (5 of 5) |
| `mntns_boot.py` | the probes of the two namespace fixes fail | pass |

## The stock image in series

100 boots of the kernel with the first six items (`43befbf34`), each
run to 25 s and judged by the screen: 84 reach the lock screen (it
appears at 10.5 s); of the other 16, 10 show it at 20.7 s, 4 are still
at the logo at 25 s, one is the datagram deadlock and one goes to the
home screen with no lock screen. No panic, lockup or late timer in the
100. With the free lists and the two mapping fixes as well
(`e20927a00`), 54 boots: 51 reach the lock screen (39 at 10.1 s, 6 at
11.1 s, 3 at 12.1 s, 2 at 13.1 s, one at 20.1 s), 2 stay at the logo
and one goes to the home screen with no lock screen.

## Gates

The round reached main together with the binder round, and the gate
of 2026-12-15 covers both (`docs/test/2026-12-15-binder-read-and-branch-landing.md`):
builds on the three architectures, the minimal system at 2G, 4G and
8G, the unit suites, Tier 1 and LTP over the full list. Tier 2's pipe
and socket rows read higher than main's kernel there because item 3
took a CPU away from the probe: the report of 2026-12-15 has the
boards.

## What is still open

- The kernel console prints nothing between 5.6 s and 13.5 s of a
  normal boot while the applications start; that silence is not an
  idle window.
- The edge-triggered emulation stands on every producer's own
  notification (D-39). A binder descriptor is polled per thread and
  has no notification: with EPOLLET the same loss is to be expected.
  No reproducer, not changed.
- On 29 of 70 boots a thread of a service faults in the C library's
  CFI slow path (`__cfi_slowpath+0x86`), survives because a handler is
  installed and leaves no crash log. Pre-existing on main; not
  attributed.
- The console interleaves characters between concurrent writers and
  drops bytes of a long output.
- Stalls of 0.4 to 2 s on the read and the write path under load, no
  reproducer yet.
- The gain of the lock-free empty check over taking the lock has not
  been measured on this rig.
- The stack release keeps a time box and a FIFO of 1024 entries in
  place of the reference's grace period; entries past the cap leak
  their stack (about 2000 exits per second for as long as the FIFO
  holds: `test/stackchurn.c` reaches the out-of-memory state in 5 to
  9 s on a 2 GiB guest).
