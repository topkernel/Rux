# remap_file_pages kept a removed shared memory segment alive, and the ext4 instance registry stopped at eight filesystems

Date: 2026-12-17. Worktree `ltp-hangs` (branch `ltp-hangs`), two
commits on main `54190decb`. Classes: a call emulated by the reference
as a sequence of steps, answered here from a flag that sequence does not
see; a table that stands for the liveness of a kind of object, with a
fixed number of rows.

## Verdict

**1. `remap_file_pages()` on a System V shared memory mapping answered
0 for as long as the mapping lived, after the segment was removed
(`7caa125db`).** The reference emulates the call by unmapping the range
and mapping the file back (`do_remap_file_pages`). The unmap drops one
attachment and destroys a segment marked for removal when that was its
last one, so the map back has no id left and the call fails with
`EIDRM`. Here the call asked the slot's `deleted` flag alone, and an
`IPC_RMID` on a segment that is still attached only marks it. LTP
shmctl05 repeats the call until it stops returning 0: it was killed by
its watchdog at 30 s in every scan.

**2. The registry of live ext4 instances had eight rows
(`fc60e236d`).** The `sync(2)` resolvers turn a page-cache `fs_id`
into the filesystem through it. Every freshly formatted loop image
that is mounted is a new instance and takes a row, and a row is never
given up (the loop instances are never freed). In one run of the LTP
list eleven of its eighteen chunks printed "instance registry full",
up to 32 times; from then on every later instance was refused by the
resolvers, which answer from the inode cache alone for it. No loss was
reproduced from the refusal (below). The table grows now.

## How it was found

The scan's serial log of shmctl05 showed the test's first `shmat` at
0.19 s and then nothing until 30.19 s, when the timer's catch-up line
appeared and the framework reported the kill. An earlier note of this
lane called that a 30 s stall of the kernel from boot. It was the
test's own loop: two threads, one attaching a segment and repeating
`remap_file_pages()` until it fails, the other removing the segment
and making a new one under the same key. The removal only marks an
attached segment, so the call never failed.

The registry warning is in the serial log of most chunks that mount
devices. The partition of one run by the first warning of each chunk
shows that it is not what fails those tests: 16.4 percent of the rows
before the warning fail, 16.1 percent after. What the refusal breaks
is the path that needs it: dirty pages of an inode that is not in the
inode cache.

## The changes

`kernel/src/ipc/sysv_shm.rs`: `remap_file_pages(shmid)` is the unmap
half of the emulation. The mapping is the last attachment of a marked
segment: the segment is destroyed here and the caller unmaps the range
and answers `EIDRM`, as the reference leaves the range unmapped when
the map back fails. Otherwise the unmap and the map back cancel out:
the segment stays, with the times of the close and of the reopen. The
id is gone: `EIDRM`.

`kernel/src/fs/ext4/mod.rs`: the registry is a locked vector of
addresses with no fixed capacity. The lookups are on the `sync(2)`
paths only.

## Verification

Each test alone on a debug kernel, x86_64 with KVM:

| Test | Before | After |
|---|---|---|
| shmctl05 | killed by the watchdog at 30 s, in every scan | 1 passed, 2 of 2 alone; passed in the full list |

The unit suite's two new groups pass on x86_64, riscv64 and aarch64:
`ipc shm remap file pages` (12 checks: a live segment, a marked one
with another attachment, the last attachment, an id that is gone) and
`ext4 instance registry` (28 checks: 12 instances resolve, the ninth
included; an unregistered one does not).

The registry, with a probe (`regprobe`, a guest program not in the
tree): one image, formatted once, attached to a fresh loop device and
mounted ten times in one boot.

| Kernel | "registry full" lines in ten mounts |
|---|---|
| main `54190decb` | 4 (from the eighth instance on) |
| this tree | 0 |

**No loss was reproduced from the refusal.** On the ninth instance the
probe writes 8 MB with a pattern, by `write` and, in a second run, by
a shared mapping, then makes 2048 other files, calls `sync`, unmounts,
attaches the device again and reads the file from the new instance:
0 bad blocks of 2048 on both kernels. So the fix removes a wrong
refusal and a warning; it did not change a result a probe could see.

The full LTP list (1795 tests) on the scan kernel of the fixed tree,
against the last accepted run (the tree of `54190decb`):

| | Passed | Failed | Killed by a signal | Scan timeout | Not configured |
|---|---|---|---|---|---|
| Before | 1126 | 184 | 26 | 3 | 449 |
| After | 1129 | 181 | 26 | 3 | 449 |

Three rows are better and none is worse: shmctl05, and select02 and
send02, which failed in the last scan and are intermittent (both pass
alone there, see the previous report).

The rest of the merge gate: builds of x86_64 (debug and release),
riscv64 and aarch64; the riscv64 boot check; the unit suite on x86_64
(3348 passed), riscv64 (3460 passed) and aarch64 (3198 passed, 3
failed: the three `kprobe` argument capture tests of the previous
report, not looked at yet). Tier 1 of the performance gate on the
release image, host without another virtual machine: 26 of 26 rows in
band (`syscalls_per_s` 7761, null call 68 ns, `clock_gettime` 82 ns,
read 386 ns, write 66 ns, `nanosleep` of 1 ms p99 1.095 ms, tick 100
per second on both CPUs, census 8 and 0). one pbench
board of this kernel against one board of main taken right after it,
host without another virtual machine: every row within 20 percent or
better, except `p6_unlink`, 10.26 on main against 12.33 us here (+20.2
percent). Both boards were taken once more with main first: `p6_unlink`
13.73 against 10.49 us, `p6_openclose` 0.651 us on both, `p6_mkdrmdir`
45.0 against 38.8 us. The row did not repeat; it is the swing of one
board. In that second pair the only row past 20 percent is
`p5e_child_spin` (0.25 against 0.341 us), which in the first pair ran
the other way (1.75 against 0.35 us): the pipe and socket rows depend
on which CPU the two tasks land on. In the first pair `p1_null` was
equal on both boards (0.050 us) and `p1_clock` read 0.070 on main
against 0.060 us here; in the second both were equal (0.050 and 0.060
us).

## What else this round showed

- **Ten "hangs" are tests the scan runner does not let finish.** The
  runner kills a test at its wall clock of 30 s (40 s with `SIGKILL`).
  fork13, mmap1, mmap3, msgstress01, writev03, mallocstress, netstress,
  dio_sparse, dio_truncate and starvation declare a run time of 60 to
  1800 s and loop until it is over, then pass. fork13 run by hand was
  cycling through fork, exit and wait after 22 s; the fork probe
  measures 68 us per fork (about 14,700 per second) with a stable
  number of tasks. The framework shortens a run with
  `LTP_RUNTIME_MUL`; the runner sets none. Their "killed" is the rig's
  limit, not a verdict.
- **`kmsg01` and `getrusage03` are kernel defects, both located.**
  The `kmsg01` fix is the next round (the test passes 11 of 11 on the
  working tree); the `getrusage03` fix is not written. `kmsg01`: a blocking read of
  `/dev/kmsg` went back to sleep with a signal pending, so the child
  its parent kills with `SIGTERM` never left the read; a line written
  by user space was recorded with facility 0 where the reference
  records `LOG_USER`; a buffer too short for a record got the head of
  the record instead of `EINVAL`; a reader whose record was overwritten
  did not get `EPIPE`; `lseek` had no `SEEK_DATA` and took an offset.
  `getrusage03`: a child that exits while its parent has `SIGCHLD` set
  to `SIG_IGN` stays a zombie; POSIX and the reference reap it at once,
  and the test's wait for it to disappear never ends.
- **`VmRSS` of a process grows by 12 kB per fork.** The fork probe
  read 4.79 GB after 400,000 forks in a 2 GB machine, while `MemFree`
  stayed flat from the 80,000th fork on and the number of tasks did
  not move: the counter is wrong, not the memory. Not looked at yet.
- **The loop instances are never freed.** Each freshly formatted loop
  image that is mounted leaves its `Ext4FileSystem` behind for the life
  of the boot. The registry has no capacity limit any more; the leak
  stays, as before this change.
