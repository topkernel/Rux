# A destroyed object's binder node outlived it and took the next object at its address

Date: 2026-12-16. Worktree `binder-land`, branch `node-reuse`: three
commits on main `c3e780926`. Class: a lifetime defect that loses a call
to a service object the owner has already replaced.

## Verdict

1. **A node stayed in its owner's table after nothing held it.** The
   table was cleaned only when the owner exited. The next object a
   service allocated at the same address was found through the old
   node: the owner was asked to acquire it, and called, with the
   cookie of the destroyed object, and refused both
   (`ProcessSkeleton::IsValidObject`, "OnAcquireObject: N is invalid").
   On the stock OH image the system-ready callback that starts the lock
   screen was lost this way, and the image stayed on its logo (`dk1-5`,
   one boot of forty-eight on the landed kernel of 2026-12-15).
   `d2c732619` makes the node leave the table with its last reference.
2. **A node was matched by address alone.** The reference's
   `binder_translate_binder` returns `EINVAL` when the cookie of the
   flat object is not the cookie of the node at that address. Here the
   node was taken as it was, so a node that outlived its object lent
   its cookie to the next object at that address. `32a5723d8` refuses
   the transaction as the reference does.
3. **Both are covered by a reproducer and unit tests.** The probe
   fails on main's kernel in its first round and passes 200 rounds on
   the kernel of this branch; the reference kernel passes.

## How it was found

The boots that stayed on the logo had three lines of one millisecond
in the image's log: two `BinderInvoker: OnAcquireObject: <cookie> is
invalid` and one `GeneralServiceSendRequest: <cookie> is invalid`. The
image's `ProcessSkeleton::IsValidObject` looks the cookie up in the
process's object table and finds nothing, so the acquire and the call
are dropped; the system-ready callback that starts the lock screen is
one of them, `bootevent.lockscreen.ready` never fires and the boot
animation does not exit.

On the kernel side the cookie is the node's. `translate_object_locked`
looked a node up by (ptr, owner) and never compared the cookie, and
`proc.nodes` was cleaned only when the process exited
(`nodes.retain`). The reference (`drivers/android/binder.c`) has three
rules that were missing:

- the read side frees a node that has no weak and no strong reference
  left in the refless arm of `BINDER_WORK_NODE` ("refless node
  deleted");
- `binder_dec_node_nilocked` takes a node that nothing holds out of its
  owner's table once the owner was told of no reference
  (`rb_erase` after `binder_dequeue_work_ilocked`), and
  `binder_cleanup_ref_olocked` takes the reference out before it
  lowers the weak side;
- `binder_translate_binder` refuses an object whose cookie is not the
  node's.

The two fixes of the 2026-12-15 round (a reference given back when its
buffer is freed, one transaction per blocking read) removed the other
ways the image lost this callback. After them the logo stalls that
were left had these lines, which is how this one was separated from
them.

## The commits

- `d2c732619` `ipc/binder: a node leaves its owner's table with its
  last reference`. `node_unreferenced` is the rest of
  `binder_dec_node_nilocked`: a node whose owner has a reference
  reported goes on the owner's list with its work and wakes a reader,
  as before; a node whose owner was told of nothing leaves the table
  when no handle, no local count and no oneway transaction holds it.
  The read side (`node_report`), the release of the oneway slot and
  the end of a transaction's pin on its target reach the same decision.
  Unit tests: a node goes with its last reference; a node the owner
  was not told of goes at the decrement, and the next object at the
  address gets a node of its own.
- `32a5723d8` `ipc/binder: an object with another cookie does not take
  an existing node`. The transaction fails, the kernel names the two
  cookies (a protocol-error path, not the happy path), and the stale
  node is lowered as after `binder_put_node`. Unit test: an object
  sent with another cookie is refused, and the next object at the
  address gets a node of its own.
- `9db108259` `test: the node-reuse probe joins the archive`.
  `test/bindernodereuse.c` in `userspace/probes/probes.tar.gz`, and
  `scripts/test/bindernodereuse_boot.py`.

## The reproducer

`bindernodereuse.c`: a service registers an object X at an address,
a client acquires it; the service frees X and registers a second
object C at the same address, and the client acquires C and sends it
one transaction per round (200 rounds). The verdict counts the
transactions that do not reach the node the client addressed and the
replies that do not come back. Two cases, each in its own process:
"seen", the owner has read the release of the first object before the
address is used again; "unseen", it never read the acquire commands of
that object.

| Kernel | Result |
| --- | --- |
| Reference kernel 7.0.0 (`binder_linux`) | 3 of 3 runs: both cases, 200 of 200 rounds |
| main `c3e780926`, release | both cases fail in round 0: 2 acquires not seen by the node the client addressed, 1 reply from another node |
| this branch, release | both cases, 200 of 200 rounds |

The other binder probes of the archive (binderrefs, binderoneread,
binder_acquire_order) pass on the kernel of this branch.

## OH boot series

Thirty boots of the stock image on this branch's release kernel
(`run/ohseries-nodefix1.out` of the irqstack lane): 29 reach the lock
screen (27 at 10.1 s after the kernel's first line, one at 9.0 s, one
at 8.0 s); one (the eighteenth) ends in a kernel panic at 3.5 s that
is older than this branch and is not a binder one
(`NSLPARK-DEAD-TIMER`, a sleeper's wake timer left the wheel without a
fire; it is the next round's subject). The series of the kernel
without this fix (`land3`, thirty boots) read 28 lock screens, one
stall on the logo and one boot without a lock screen; neither of those
two appears in this series. Thirty boots do not tell a rate of one in
fifty apart from zero: the probe and the unit tests are the evidence
for the fix, the series shows no regression.

## Gates

`run/gate-nodefix.sh` of the irqstack lane on the tip `9db108259`;
every step's rc is 0.

| Step | Result |
| --- | --- |
| x86_64 debug, x86_64 release, riscv64, aarch64 build | rc 0 |
| minimal system at 2G, 4G, 8G | rc 0, no panic |
| riscv64 regression boot (minimal rootfs, scripted serial) | PASS |
| unit suite x86_64 / riscv64 | 3280 of 3280 / 3392 of 3392 |
| Tier 1, release image, quiet boot | 24 of 24 rows in band |
| Tier 2, pbench, release image, two CPUs | one board, below |
| LTP, full list | PASS 1100, FAIL 185, CRASH 26, EXECFAIL 28, TIMEOUT 4, TCONF 448, WARN 4; no kernel panic |

Tier 1 against the previous gate's run (the kernel of 2026-12-15,
rebased): census TERM 8 against 6, REFUSED 0, tick 100 against 99.5 per
second, idle 96.3 against 97.8 percent, null call 65 against 76 ns,
clock_gettime 82 against 82, read 394 against 415, write 70 against
68, nanosleep of 1 ms p99 1.067 against 1.068 ms.

Tier 2, medians in microseconds, against the previous gate's board of
the kernel without this round (both release images, both with the null
call at 0.050): clock_gettime 0.060 against 0.070, context switch
0.150 against 0.160, pipe ping-pong 0.310 against 0.310, datagram
sendto 0.521 against 0.691, datagram recv with peek 0.611 against
0.701, stream write 0.350 against 0.341, stream sendto 0.341 against
0.341, stream recv 0.230 against 0.230, the other six rows within 8
percent.

LTP against the lane's baseline `r22` (1,795 tests): PASS 1100 against
1097; worse on 4 (getrusage04, pidns12, select02; proc01 from POISON
to FAIL), better on 10 (cgroup_core01 to 03, oom01 to 04, open12,
openat02, shmt08). Against the previous scan of the landed tree (PASS
1119): 25 worse and 8 better. Twenty-two of the 25 are one block of
the list (`dio_truncate` to `dup204`) whose binaries were not exec'ed,
"I/O error" each: the lost-completion family of the image's block
device, which `r22` read as 28 too and the previous scan as 3; the
other three are `pidns12` (a checkpoint wait that timed out, the
futex wake its waiter does not get; the next round after the panic),
`select02` (a sleep-precision threshold, under load on the host at the
time) and `dio_read` (killed at its time limit).

The twenty-nine were rerun alone, twice, on the same kernel. `pidns12`
and `select02` pass both times: their failures came with the load of
the full scan. Of the block of twenty-two, 21 pass in the first run
and 20 in the second: `dio_truncate` runs into its own time limit both
times, and `diotest1` fails its file compare once (the first block it
read back held the bytes of the ninth: a direct read that returns
other data than the file's, the family `dio_read` shows on the landed
tree with bytes that should be zero; the direct read path is not
touched by this branch and is a separate round). `getrusage04` and
`proc01` fail both times as on the landed tree (a system-time
threshold; 31 known entries), `dma_thread_diotest` is TCONF (the image
has no block device of 1.3 GB), and `dio_read` is killed at its time
limit both times.

## What is still open

- The panic of the eighteenth boot (`NSLPARK-DEAD-TIMER`) and the
  user-space segfault of an IPC thread at 3.5 s that precedes it (two
  boots of thirty) are not this round's; they are the next one's.
- A direct read that returns other data than the file's (`diotest1`
  once in two isolated runs, `dio_read` on the landed tree's scan) is
  older than this branch and is not a binder one; it is to be run down
  on its own.
- The kernel's message of the cookie mismatch is a `pr_info` on a
  protocol-error path. The image's own logs name the cookies as well;
  whether the image produces such a transaction outside the stale-node
  case is not known.
