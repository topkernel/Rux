# A futex waiter that was woken in its wake window lost the wake: LTP pidns31's checkpoint timed out

Date: 2026-12-16. Worktree `irqstack` (branch `futex-unqueue`), landed
on `int-1216` as three commits on main `1b0023767`. Class: a decision
about queue membership taken outside the queue's lock.

## Verdict

**A waiter of `FUTEX_WAIT` read its woken mark without the bucket lock,
then took itself out of the chain.** A `FUTEX_WAKE` that arrived between
the two took the waiter out under the bucket lock and returned 1 for
it; the waiter then classified its own return by what else was pending:
a signal (it answered `EINTR`) or nothing (it queued itself again and
slept on). Nobody wakes it a second time. LTP's checkpoint library
(`lib/tst_checkpoint.c`) is a wake-only protocol, the word never
changes and `tst_checkpoint_wake` is done only when `FUTEX_WAKE`
returns 1, so pidns31 hit it: the parent is interrupted by the message
queue's `SIGUSR1`, the child's wake lands in the window, the parent
waits its 10 s and reports `ETIMEDOUT`. pidns16 and pidns12 use the
same checkpoint and show the same timeout. A second cost of the same
window: the waiter's unlink found nothing, printed `futex-remove-miss`,
and left the bucket slot taken for good.

`005da3cf9`: the decision comes out of the unlink, under the bucket
lock, as the reference's `futex_wait` does after `futex_wait_queue`
("If we were woken (and unqueued), we succeeded, whatever else"). A
waiter that is not in the chain and carries the mark was woken; one
that is not in the chain without the mark was removed by a requeue
path, its slot is freed; a slot that is no longer the waiter's is gone.
What the wait ended with is then looked at in the reference's order:
the timer, a signal, a spurious wake.

## How it was found

The full LTP scan of 2026-12-16 had pidns31 fail its checkpoint wait
with a 10 s timeout and pidns16 and pidns12 the same way, in some runs
and not in others. The checkpoint code waits on a futex word that no
one ever writes, so the wait can only end by a wake, a signal or the
timeout. The waiter's wake path had three steps in two lock sections:
read the mark (locked), release, unlink (locked). The reproducer
sweeps a wake over the first 12 us after a timer ends a 200 us wait,
and the same after a signal ends it.

## The reproducer

`test/futexsigwake.c`, `scripts/test/futexsigwake_boot.py`. Two
phases. Timer phase: 20000 waits of 200 us; the wake is sent 0 to 12 us
after the waiter's deadline, in steps of 250 ns; a wake is lost when
`FUTEX_WAKE` returned 1 and the waiter's wait did not end with 0.
Signal phase: 300 waits without timeout ended by a signal, the wake at
the same offsets. x86_64, KVM, q35, 2 CPUs, the release image.

| kernel | timer phase (20000 waits) | signal phase (300 waits) | `futex-remove-miss` prints |
|---|---|---|---|
| host (7.0.0) | 0 lost | 0 lost | |
| main `1b0023767`, run 1 | 30 lost, all with the wake 10.0 to 11.25 us after the deadline | 2 lost | 32 |
| main `1b0023767`, run 2 | 28 lost, the same offsets | 0 lost | 28 |
| with `005da3cf9`, run 1 | 0 lost | 0 lost | 0 |
| with `005da3cf9`, run 2 | 0 lost | 0 lost | 0 |

The hits sit where the waiter is between the mark's read and the
unlink: after its deadline the waiter is woken by its timer, reads the
mark (clear), and is on the way to the unlink when the sweep's wake
arrives.

The three LTP tests alone, on the kernel with the fix, five runs:
pidns12, pidns16 and pidns31 pass in each.

## The commits

- `005da3cf9` `sync/futex: a waiter that was woken in its wake window
  succeeds`.
- `8b447855d` `test: the futex signal-and-wake sweep probe joins the
  archive` (`test/futexsigwake.c`,
  `scripts/test/futexsigwake_boot.py`).
- `11fedb4c0` `sync/futex: the test support stores the chain's tail as
  an Option` (the unit suite's build failed on two stores; the release
  build never sees that code).

Unit test: `test_futex_unqueue`, seven cases
(`kernel/src/tests/futex_test.rs`). Suite on x86_64: 3307 passed, 0
failed.

## Gates

The fix is three of the commits of the landing of the same day; the
gate is the one of `docs/test/2026-12-16-direct-io-and-two-panics.md`.

## What is still open

Nothing of this round.
