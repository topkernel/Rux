# An unmount reported nothing to inotify, and an unaligned extent buffer stopped the aarch64 unit suite

Date: 2026-12-17. Worktree `ltp-inotify` (branch `ltp-inotify`), two
commits on main `cb955b5e4`. Classes: a teardown path that did not run
the notification the interface promises; a typed view formed before its
alignment precondition was checked.

## Verdict

**1. `umount` reported no `IN_UNMOUNT` and no `IN_IGNORED` to the
watches on the filesystem that went away (`cc45cb7ed`).** The reference
reports both for every watch and drops it when the superblock shuts down
(`fsnotify_unmount_inodes`). LTP inotify03 mounts the scratch device,
watches a directory of it with `IN_ALL_EVENTS`, unmounts it and then
reads the events with a blocking `read`: the read never returned and the
test was killed by its watchdog at 30 s.

**2. A node buffer one byte off the alignment of its fields was read
through typed references (`5897ea43b`).** `node_header` forms a
`&Ext4ExtentHeader` from a byte pointer, and so does every entry after
it. The debug build of the unit suite for aarch64 checks the alignment
of a reference; its extent tree walk test hands the walker a buffer
shifted by one byte and the suite stopped there:

```
PANIC: misaligned pointer dereference: address must be a multiple of 0x4 but is 0xffffc00044200001
```

The walker now answers `EIO` to a buffer that is not aligned for its
fields, before any view of it is formed. In this test the buffer was
shifted by one byte on purpose; a buffer the block layer hands out was
not seen unaligned in any run.

## The changes

`kernel/src/fs/inotify.rs`: `notify_unmount(fs_id)` queues `IN_UNMOUNT`
and `IN_IGNORED` for every watch of the filesystem and removes the
watches. `kernel/src/fs/vfs.rs`: `vfs_umount` and the three exits of
`vfs_umount_object` call it when no other mount of the same filesystem
instance is in the mount table any more (a bind mount still attached
keeps the instance alive, as the reference's superblock stays alive).
The instance is told apart by `fs_id`, the per-instance identity the
watch registry is keyed by.

`kernel/src/fs/ext4/extent.rs`: `extent_node_step` starts with the
alignment check (`node_aligned`: the strictest of the header's, the
extent's and the index's alignment). The unit test's shifted-buffer case
keeps its meaning (now `EIO` before any view) and a wrong magic on an
aligned buffer is added, so the two reasons for `EIO` are told apart.

## Verification

Each test alone on a debug kernel, x86_64 with KVM:

| Test | Before | After |
|---|---|---|
| inotify03 | killed by the watchdog at 30 s (blocking `read` after the unmount) | 3 passed, twice |
| aarch64 unit suite | `PANIC: misaligned pointer dereference` in the extent tree walk test | 3158 passed, 3 failed (the three `kprobe` argument capture tests, below) |

The full LTP list (1795 tests) on the scan kernel of the fixed tree,
against the last accepted run (the tree of `cb955b5e4`, the timer slack
round):

| | Passed | Failed | Killed by a signal | Scan timeout | Not configured |
|---|---|---|---|---|---|
| Before | 1126 | 184 | 26 | 3 | 449 |
| After | 1126 | 184 | 26 | 3 | 449 |

Two rows are better: inotify03 passes 3 of 3, and pselect01 passes
again (it failed one of its waits in the last run with two other virtual
machines of other sessions on the host). Two rows were worse in this
scan and were rerun alone:

- **send02 passes 5 of 5 alone** (two on this kernel, three on the last
  accepted one): its failure in the scan was host load.
- **select02 is intermittent on both kernels.** Under the scan runner
  alone it fails 2 of 2 on this kernel and 1 of 3 on the last accepted
  one; run directly it fails 1 of 3 and 1 of 4. The failing samples are
  its two longest sleeps (25 ms and 100 ms: "select() slept for too
  long"). Not a change of this round; what makes a long sleep come back
  late in one boot of four is not known.

The rest of the merge gate: builds of x86_64 (debug and release), riscv64
and aarch64; the riscv64 boot check; the unit suite on x86_64 (3308
passed) and riscv64 (3420 passed). Tier 1 of the performance gate on the
release image, host without another virtual machine: 26 of 26 rows in
band (`syscalls_per_s` 8249, null call 70 ns, `clock_gettime` 85 ns,
read 384 ns, write 66 ns, `nanosleep` of 1 ms p99 1.055 ms, tick 100
and 99.5 per second, census 8 and 0). Tier 2: one pbench board of this
kernel against one board of the last accepted kernel taken in the same
quiet window (`p1_null` and `p1_clock` equal on both, 0.050 and 0.060
us): every row within 20 percent or better. The three largest changes
for the worse: `p6_mkdrmdir` 41.4 to 47.1 us (+13.6 percent),
`p6_read_cached` 0.872 to 0.962 us (+10.3 percent) and
`p5f_stream_dwait` 0.321 to 0.350 us (+9.0 percent); `p7_sleep1ms` went
from 4.264 to 3.332 us.

The gate ran on the tree of `5897ea43b`. The two commits were then
rebased to reword one comment (`0ee6333c1`, `f5e3f5c5a`): no code
differs.

## What is still open

- **The aarch64 unit suite has three failing tests after the panic
  point**: `bpf: kprobe lastval captured arg0`, `kprobe parity cell 0`
  and `kprobe parity cell 1` (`bpf` program argument capture at a
  kprobe). They were behind the panic; not looked at yet.
- **inotify07 and inotify08** are stopped by their setup: the framework
  mounts overlayfs over the scratch device and that mount fails with
  `EINVAL` here. Not an inotify defect.
- **A detached mount.** `MNT_DETACH` leaves the registry at once here
  and the watchers of the filesystem are told it went away at that
  moment, while open files keep the filesystem alive. The reference
  reports the unmount when the last reference to the superblock goes.
  No test of the list tells the two apart.
