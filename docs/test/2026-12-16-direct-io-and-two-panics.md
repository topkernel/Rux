# Direct writes and reads of 64 KiB and more hung, failed or returned old bytes; two kernel panics of the stock OH image

Date: 2026-12-16. Worktrees `stack16` (branches `kstack`, `dio-loop`)
and `binder-land` (branch `dio-resume`), integrated on branch `int-1216`
as sixteen commits on main `1b0023767`, and the probes `510de6df2` (the
futex round of the same day, `docs/test/2026-12-16-futex-unqueue.md`,
is three of the commits). Classes: a loop that made no progress while
holding a sleeping lock; a direct span over a cached block; descriptor
windows of the block device that overlapped; a submission refused for
capacity that failed instead of waiting; a byte count that did not
count what was served; a sleep record that outlived its timer; one
kernel stack frame of 4 KiB.

## Verdict

1. **A direct write of 64 KiB or more could stay in its block loop
   forever, holding the ext4 big lock.** The fast run of
   `ext4_write_at_core_src` is cut before the first block the buffer
   cache holds, and a run that is one cached block long is left with
   length zero for the per-block body to write through the cache. In
   the pinned-pages arm (64 KiB and more) that empty run passed the "run
   served" test and the loop restarted at the same block with the write
   position unchanged. Every other task of the file system then waited
   on the ext4 big lock. `431589e3d` requires a non-empty run for that
   test.
2. **The first block of a direct run was never compared with the
   buffer cache.** The split started at the second block and looked at
   the first only when the run was one block long. Once the buffer cache
   had evicted part of a file, a run whose first block was still cached
   went to the device whole: a direct read returned the disk's old bytes
   while a dirty buffer held the new ones, and a direct write was
   overwritten later by that dirty buffer's write-back. `c7c54b071`
   starts the split at the first block, for reads and for writes.
3. **On the PCI block device the descriptors of one chain could be
   written into the window of a chain still at the device.** Three
   defects in the window bookkeeping did it: the overlap test compared
   each head with the wrong chain's length (right for two 3-wide chains,
   wrong for a 3-wide chain against a 66-wide one); the synchronous read,
   write and flush paths filled their descriptors before they checked
   the window; and a refused reservation kept its descriptor numbers, so
   the next chain started inside a live chain's window. The device then
   took a chain whose head was another chain's data descriptor and
   stopped with "virtio-blk missing headers"; every later request failed
   and the tasks waiting on them never returned. `b3de7af69` and
   `50510f8ea` fix the test, the order, and the reservation (a refused
   chain writes nothing and gives its numbers back; the held budget
   sees a classic chain's three descriptors).
4. **A submission the device's ring refused for capacity was retried at
   once three or five times and then failed with `EIO`.** The ring holds
   256 descriptors for every caller together and one direct read packs
   up to 248 per window; with two or more such readers, or a write-back
   beside one, the next submission was refused, and the retries all fell
   inside the flight time of one large chain. What that did: a direct
   read with two or more threads ended where its data stopped, a read of
   one page through the staged path answered 0 for a failed first block
   (which every reader takes for the end of the file), and in the full
   LTP scan one refused journal write under ftest01 aborted the journal
   (`jbd2: journal aborted (errno -5)`) and the file system answered
   `EROFS` for the rest of the boot. `124ffd2f8` makes a task that may
   sleep wait for the next completion of the disk and try again, up to
   the completion wait's 10 s; the reference never fails a request for a
   full queue (`virtqueue_add_split` answers `-ENOSPC`,
   `virtblk_fail_to_queue` makes that `BLK_STS_DEV_RESOURCE`, and the
   block layer queues the request again).
5. **The batched direct read returned fewer bytes than it delivered.**
   A piece served outside the chains (a partial block, a block whose
   buffer the cache holds, a hole) added its bytes to the served count
   while earlier runs of the window were only recorded; the drain then
   set the count to the end of what it served and the piece's bytes
   beyond it were lost. A read of 64 blocks whose last ten came block
   by block returned 54 with every page delivered, and reads of 20
   pages to 16 MiB lost the same ten blocks. The cut of a run also
   stopped at any cached block, so a direct read of a file that had
   been written buffered was served mostly block by block. `bd9c3f7b1`
   drains the window before such a piece is served, looks at the piece
   again where the data stopped, cuts at dirty buffers only, and
   resolves a run again after a drain in the middle of the loop.
6. **A batched direct read that had delivered nothing answered 0, the
   end of the file, where the device had refused the request**
   (`0cf541257`). Every exit now reports nothing delivered as an error;
   the reference's direct I/O returns its error before it counts bytes
   (`iomap_dio_complete`).
7. **A nanosleep that a signal interrupted could put its task to sleep
   after its wake timer was deleted; the scheduler's park check then
   panicked (`NSLPARK-DEAD-TIMER`).** The signal branch of
   `nanosleep_impl` cancelled the timer and then copied the remaining
   time out; the copy can fault, and a fault that has to read a file
   page sleeps. `8f581b4ef` (the lane's `71b873a6c`) ends the sleep
   record with its timer, as the reference's `hrtimer_nanosleep` clears
   `task`.
8. **Every ext4 write carried a 4 KiB frame it did not need.** The
   pinned-pages write window (32 completions of 128 bytes) was a local
   of `ext4_write_at_core_src`; its frame was 5304 bytes. With the
   scheduler's exit notification (SIGCHLD to a signalfd watched by
   epoll) running on top of an open that flushed dirty pages through the
   write core, the 16 KiB kernel stack overflowed, the task was killed
   holding a spinlock, and the machine stopped. `08d39087c` (the lane's
   `3684738a5`) moves the completions to the heap; the frame is 728
   bytes.
9. **`bread_async` waited for another caller's in-flight buffer while
   holding the cache bucket lock** (`e0c6909e4`). That wait sleeps,
   which under a raw lock is the scheduler's `SCHEDULE-BRACKET-LEAK`
   panic, and the completion that should end the wait takes the same
   lock. The reference's `__wait_on_buffer` holds no lock. Found by
   reading; no run has reached the branch.
10. **A task's name was copied without its padding** (`255ea3aa2`).
    `set_comm` wrote one NUL and left the rest of the 16 bytes as they
    were, and `prctl(PR_SET_NAME)` handed it the whole buffer although
    `strncpy_from_user` returns the name without its NUL, so bytes of
    the caller's memory after the name became part of `comm`. The stock
    OH image's `usb_host` service has "usb_host", a NUL, then " PATH=/"
    in its `comm`, and the kernel's segfault report printed all of it.
    The reference's `__set_task_comm` is `strscpy_pad`.

## How each was found

**The loop.** The direct I/O check (`test/dioverify.c`) stopped making
progress with 64 KiB buffers and eight threads; with 8 KiB buffers it
passed. The kernel's task dump (sysrq through `/proc/sysrq-trigger`)
showed seven of the eight workers asleep in the ext4 big lock and one
running in the write core. Two gdb samples of that worker were both in
the same block loop: one at the cache probe, one at the extent lookup
that starts an iteration. The first sample was misread for a while: the
program counter stood in `RawSpinlock::lock`, and only the disassembly
showed it was the function's entry, before the first compare-exchange,
not the wait loop.

**The split.** With the loop gone the same check ran to the end and
reported old bytes in 55 to 59 of 80 iterations: mostly in the buffered
read-back, sometimes in the direct read. The buffer cache holds 4 KiB
buffers and was evicting part of the files while the check ran; the
read twin of the fast run has the same split and the same first-block
gap.

**The descriptor windows.** The 8 MiB shape failed differently: reads
returned `EIO`, then QEMU printed "virtio-blk missing headers" and the
threads waited forever. The driver gained a QMP capture: after a hang it
asks the monitor for the queue's state, for the chain the device took
last, and for physical-memory dumps of the three rings
(`scripts/test/dioverify_boot.py`). The device's chain began with a
1-byte writable descriptor (a response) followed by data descriptors:
the table at that head had been rewritten by another chain. The avail
ring showed heads 66 apart with one jump of 216: refused reservations
between published chains.

**The refused submission.** With the windows fixed the full LTP scan of
that tree failed differently: under ftest01 the journal aborted
(`errno -5`) and nine tests after it got `EROFS` where they could not
make their files. ftest01 alone aborted the journal in 2 of 2 runs. The
submission path tried three times at once and answered `-EIO`. A new
probe (`test/diopress.c`: threads that read with `O_DIRECT` while
processes write, fsync, create and remove) made it repeatable in 20 s:
with four readers and four writers, 25839 short reads and the abort
before the fix, and 20439 short reads after it (those are the next
item's).

**The byte count.** The placement probe (`test/dioplace.c`: where the
bytes of directly written units are wrong on disk, in one direct read
per unit and in one direct read per page) found direct reads of one
page returning 0 in the middle of a file. Reading the reader then
showed the count: a matrix of 38 direct reads over a file written
buffered (`diopress_boot.py --matrix`, offsets 0 to 238 pages, lengths
16 pages to 16 MiB) came back short for 10 reads before the change and
full for all 38 after.

**The nanosleep record.** One boot of a 150-boot series of the stock
image panicked with `NSLPARK-DEAD-TIMER`; the same panic had been seen
once on 2026-12-07 and left open. The reproducer (`test/nspin.c`) puts
a cold file page under the remaining-time copy and storms the task with
signals: on the kernel without the fix it panics in 6 s with the boot's
text and stack.

**The frame.** Boot 91 of the same series overflowed the kernel stack
in `open(O_TRUNC)`: the write core flushed dirty pages from inside the
open, and on that stack the scheduler processed another process's exit
notification. Frame sizes came from the prologues of the release image
(pushes and the `sub` from `%rsp`).

**The task name.** The series' serial logs carried nine segfaults of
`usb_host` in every boot whose `comm` printed as "usb_host PATH=/...":
the report printed 16 bytes, and the service's own buffer had " PATH=/"
after the name.

## The commits

- `005da3cf9` (from the irqstack lane) the futex fix, `8b447855d` its
  probe, `11fedb4c0` its test support; see the futex report.
- `08d39087c` `fs/ext4: the GUP write window keeps its completions on
  the heap`.
- `8f581b4ef` `syscall/time: an interrupted nanosleep ends its sleep
  record with its timer`.
- `ba493af8d` `fs/ext4: the batched direct read resumes where its data
  stopped` (the window's descriptor budget left runs unserved; the
  outer loop re-records them instead of returning a short read).
- `819198153` `test: the cold-page sleep and the deep kernel stack
  probes join the archive`.
- `431589e3d` `fs/ext4: a direct write run that the block cache holds
  is served by the per-block body`.
- `c7c54b071` `fs/ext4: a direct run is split at its first cached
  block, the first block included`.
- `b3de7af69` `drivers/virtio: the descriptor window overlap test
  compares each head with the other chain's length`.
- `50510f8ea` `drivers/virtio: a chain that is not published writes
  nothing and gives its descriptors back`.
- `124ffd2f8` `drivers/virtio: a submission refused for capacity waits
  for a completion instead of failing`.
- `0cf541257` `fs/ext4: a batched direct read that delivered nothing is
  an error, not the end of the file`.
- `e0c6909e4` `fs/bio: the in-flight buffer wait runs outside the
  bucket lock`.
- `255ea3aa2` `process: a task's name is zero-padded, and the segfault
  report prints it to its NUL`.
- `bd9c3f7b1` `fs/ext4: the batched direct read counts what it served,
  and a clean cached block does not stop a run`.
- `510de6df2` `test: the direct I/O probes and the truncate reproducer
  join the archive`.

## The reproducers

All are x86_64, KVM, q35, the release image, `scripts/test/*_boot.py`
of the same names.

**Kernel stack, `test/kstackdeep.c`.** Three processes on one CPU: one
opens files with `O_TRUNC` (the dirty pages the writer left are written
from inside the open), one writes the next file's pages, one forks
children that exit at once and watches `SIGCHLD` through a signalfd in
an epoll set; 20 s.

| kernel | result |
| --- | --- |
| main `1b0023767` | after 0.42 s `KERNEL STACK OVERFLOW: guard hit ... overflow depth>=72 bytes past the guard edge`, `KILLING TASK pid=309 comm=kd`, then `DEADLOCK: spinlock stuck` (2 of 2 runs; the chain is the boot's: write core, block read, scheduler; exit notification, signalfd, epoll, page allocation) |
| with `08d39087c` | 20 s, 2009 rounds, 37,091 children, no overflow (2 of 2 runs) |

The frame of `ext4_write_at_core_src`: 5304 bytes before, 728 after.

**nanosleep, `test/nspin.c`.** A cold file page under the remaining-time
copy, a signal storm, nanosleeps without timeout.

| kernel | result |
| --- | --- |
| main `1b0023767` | `NSLPARK-DEAD-TIMER` after 6 s, the panic text and stack of the boot (page fault, file page read, I/O wait, schedule) |
| with `8f581b4ef` | 5 s of the cold phase: 406,286 sleeps, 23,616 interrupted, no panic |

**Direct I/O, `test/dioverify.c`.** A file is written with `O_DIRECT`
(block i holds the byte i), read back with `O_DIRECT`, copied to a
second file with direct writes, and both are read back buffered, every
iteration in fresh files.

| shape | loop fix absent | loop fix only | up to `50510f8ea` | with `bd9c3f7b1` |
| --- | --- | --- | --- | --- |
| 64 KiB x 40 blocks, 8 threads, 10 iterations, 2 CPUs | stops after 1214 to 1395 steps, one writer in the loop, seven in the ext4 big lock (11 runs) | 80 iterations, 56 and 59 wrong | 80 iterations, 0 wrong (2 runs) | 80 iterations, 0 wrong (2 CPUs and 8 CPUs) |
| 8 KiB x 20 blocks, 1 thread, 50 iterations | passes | passes | passes | passes (2 and 8 CPUs) |
| 8 MiB x 8 blocks, 4 threads, 2 iterations, 8 CPUs | `EIO`, "virtio-blk missing headers", threads wait forever | the same | no hang, no device error (3 runs); the data check fails | 8 of 8 iterations right (2 runs) |
| 8 MiB x 8 blocks, 2 threads, 2 iterations, 8 CPUs | not reached | not reached | not reached | 4 of 4 iterations right |

**Readers against the journal, `test/diopress.c`.** Threads read a
32 MiB file with `O_DIRECT` while processes write a page and fsync, and
make and remove a file now and then; 20 s.

| kernel | four readers, four writers | 38 reads over a file written buffered |
| --- | --- | --- |
| `50510f8ea` | 25839 short reads, `jbd2: journal aborted (errno -5)` | not taken |
| with `124ffd2f8` | 20439 short reads, no abort | not taken |
| with `255ea3aa2` | 20439 short reads | 10 reads short |
| with `bd9c3f7b1` | no error in two runs, no abort, the file system takes a new file at the end | 38 full |

**Where the bytes go, `test/dioplace.c`.** Eight 8 MiB units per
worker, with `bd9c3f7b1`: no page wrong on disk, in one direct read per
unit or in one direct read per page, with four workers as threads and
as processes (8 CPUs), and with two and one worker (2 CPUs).

## OH boot series

The stock OH image, the release image of `510de6df2`, thirty boots
judged by the screen: the lock screen in 30 (27 at 10.1 s, 3 at 8.0 s;
main's series of the previous round: 10.1 s), no panic, no lockup line,
no late timer. The nine segfaults of `usb_host` in every boot are still
there (a call through a null pointer at one address, 3 processes x 3
crashes); with `255ea3aa2` the report names the service.

## Gates

Tree `510de6df2`. x86_64 debug and release, riscv64 and aarch64 build;
the minimal system boots at 2G, 4G and 8G; the riscv64 regression boot
passes. Unit suites: 3307 of 3307 on x86_64, 3419 of 3419 on riscv64.

LTP over the full list, debug image: 1121 pass, 189 fail, 27 crash, 3
do not execute, 2 time out, 449 not configured, 4 warn (main's scan of
the same list: 1100 pass). 24 tests better, among them `dio_read`,
`diotest1`, `2`, `3`, `5`, `6`, `dirty`, `dirtyc0w`, `dirtypipe`, `doio`,
`dup01` to `dup07`, `dup201` to `dup204`, `pidns12`, `select02`. Of the
8 worse: `dio_sparse`, `dio_truncate`, `diotest4` and `dirtyc0w_shmem`
now run and fail where main's scan could not execute them;
`fanotify13` is killed at the wall clock where it timed out, and
`shmat1` crashes with signal 11 where it timed out; `send02` and
`setrlimit06` pass twice alone. No journal abort in the scan.
`ftest01`, `ftest05` and `ftest07` fail as they do on main (below).

Tier 1 of the performance gate, release image: 23 of 24 rows in band on
the gate's run (`clock_gettime` 108 ns against 85.5 +- 17.1). In two
isolated reruns that row is 85 and 87 ns, and the rows that were out in
one rerun are in band in the other (syscalls per second 4848 then 8268
against 7067 +- 1413, census TERM 3 then 6 against 7 +- 2). Fork per
second read 0.03, 0.07 and 0.10 against 0.07 +- 0.01: one fork of the
60 s window is 0.017, more than the band. Null call 60 to 72 ns, read
385 to 392 ns, write 65 to 70 ns, nanosleep of 1 ms p99 1.05 to 1.09 ms,
tick 99.5 to 100 per second on both CPUs.

Tier 2, release image, two CPUs, the null call at 0.050 us on every
board, two boards against the board of the tree before the five commits
(`50510f8ea`): 25 of 27 rows within 9 percent on both boards, among
them pipe ping-pong 0.300 and 0.310 against 0.301, context switch 0.160
and 0.165 against 0.155, stream write 0.351 and 0.341 against 0.331,
fork and exec 73.7 and 75.0 against 75.3, write and fsync 6347 and 6381
against 6366. The other two moved in both directions: mkdir and rmdir
47.6 and 30.7 against 35.4, unlink 16.2 and 9.6 against 12.2.

## What is still open

- **`ftest01`, `ftest05` and `ftest07` fail on main as well**: after a
  truncate `fstat` reports a size the truncate replaced, a chunk never
  written in the iteration reads back data, and a read below the end
  of the file returns 0. They were taken for a regression of this round
  at first; the scans of main (`r22`, `nodefix`) fail the same way. The
  reproducer `test/ftlike.c` is the pattern of ftest01 with every step
  checked: one child passes at five seeds, five children (each on a
  file of its own, on 1 CPU as on 2) fail after the first or second
  truncate, and pass without fsync, sync, truncate and fstat. A
  hardware watchpoint (gdb) on the cached inode's size showed two
  causes, neither fixed yet: (a) the write-back of dirty pages judged
  its pages against the size before the ext4 big lock, and a truncate
  that ran in between left the write core to take a page past the new
  end for an extending write (a new block where the freed one was, the
  file grown back to the page's end); (b) after a truncate the
  cached size is lifted to the end of the file's dirty pages
  (`refresh_inode_cache`'s delayed-allocation guard) when another
  process's flush holds those pages pinned. Two changes for them are on
  branch `wb-trunc` and take the probe from 28 to 1024 steps; they are
  not complete.
- `usb_host` of the stock image calls through a null pointer nine times
  in every boot; the crash logs are not taken yet.
- The kernel stack's other large frames: `schedule_mode` 1808,
  `send_signal_locked_info` 920, `BuddyAllocator::alloc` 712,
  `process_deferred_exit_pid` 664.
- A clean buffer of a block that was freed stays in the buffer cache
  (`drop_block` drops dirty ones only); whether a reallocated block can
  be read through it is not verified.
- `dio_sparse` and `dio_truncate` time out and `diotest4` fails; they
  did not execute in main's scan.
