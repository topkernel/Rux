# A kernel stack was dropped at high fork rates, and a write left of every index key of an extent tree was never found again

Date: 2026-12-19. Worktree `stack16` (branch `wb-land`), four commits on
top of the sixteen of the day before, all on main `8766d5125`:
`490332b94`, `135da8148`, `64dcfe566` and `adbcc9746`. Classes: a
deferred-free queue with a cap and a time box that drops what does not
fit; a ported multi-step operation with one of its steps missing; a
size copied from the disk over a size that is ahead of it.

## Verdict

**1. A dead task's kernel stack was dropped at sustained fork rates
(`490332b94`).** The release waited in a queue of at most 1024 entries
for half a timer tick, and the oldest entry fell out when the queue was
full, with its stack and its five pages. LTP fork13 forks and reaps
17,000 times a second; the arena (43,691 stacks, 854 MB) was gone in
under three seconds, the test failed with `clone-fail errno 12`, and
every later test of the list ran with 13 MB of free memory. In the
replay of ftest01's 57 predecessors the failure followed fork13: the
segment of tests 1 to 22 reproduces it, tests 23 to 57 alone do not.

The release is shaped as the reference's CONFIG_VMAP_STACK
(`free_thread_stack`, `thread_stack_delayed_free`,
`thread_stack_free_rcu`): `defer_release` queues the stack's bottom
through `call_rcu`, the callback pushes it to a queue without a cap,
and the reaper frees the entries and sleeps on a wait queue.
`kstackleak` paced at 5,000 forks a second loses 856 MB in 60,000 forks
on the kernel before; at 1,000 a second it loses 420 kB in 20,000.

**2. A write into a hole left of every index key of a tree with a leaf
level was never found again (`135da8148`).** `ext4_ext_insert_written`
puts a new extent into the covering leaf; a block left of every key
goes to the first leaf, into its first slot. The index entry that
points at that leaf kept its old key, and a lookup of a block left of
every key is a hole. The block held the bytes and the file read zeros.
It only showed once the page had left the cache, which is why every
test passed while the page was still cached.

The reference corrects the indexes after such an insert
(`ext4_ext_correct_indexes` in fs/ext4/extents.c). The new
`ext4_ext_correct_indexes` does the same at every depth: the entry that
points at the leaf takes the leaf's first extent as its key, and so
does every entry above it while the one below is its node's first.

**3. The write core's tail lowered the cached size (`64dcfe566`).
`refresh_cached_vfs_inode` copied the disk inode's size into the cached
copy, and the disk size lags the cached one while buffered writes are
not flushed. Under memory exhaustion a write-through stored it, and
`fstat` then reported less than the file's end. The cached size is the
larger of the two now; only a truncate lowers it.

## How it was found

The report of the day before left ftest01, ftest05 and ftest07 failing
in the full list. The 57 predecessors were replayed in segments
(`run/ltpseq.py`): tests 1 to 22, which end at fork13, reproduce the
failure; 23 to 57 alone do not, and 1 to 11 alone do not.

Three earlier explanations were ruled out with hardware breakpoints
that never hit (`frame_is_live`'s two "not live" arms, the new-inode
path of `resolve_writeback_inode`), and the page cache hash was nearly
empty at the time of the test (32,605 empty, 113 retired, 50 live), so
the round of the day before was not the cause.

The kernel's memory line after fork13 showed `other_used` at 854 MB,
which is the whole stack arena (43,691 slots of five pages). A
read-only poll of the arena's counters through the gdb stub
(`run/gdbpoll.py`) saw the queue length at 667 to 987 of 1024 for the
first 2.5 seconds of fork13 and the live slots go from 0 to 43,690.

With the stack release fixed, the replay of the 57 predecessors passed
and ftlike with a child holding 900 MB (`ftl_press=900`) still failed:
the chunk a child had just written read back as zeros at step 78 in
every run. Breakpoints in the flush engine and the write core
(`run/reggdb.py`) caught page 0x12000 of the file: the flush staged
4096 bytes with the right content, the write core returned 4096, and
the extent insert for logical block 0x12 into physical 0x35c succeeded;
the root node's bytes were the same before and after (two index entries,
keys 23 and 65, depth 1), and all twelve lookups of block 0x12 that
followed returned a hole.

`exthole` reproduces it without pressure: eight single-block extents
give the tree a leaf level, writes go into the holes before and between
them, every write is fsynced and every block is read back with
O_DIRECT. On the kernel before, the three hole blocks and a block in
front of a tree of 1500 extents read as zeros; the buffered read-back
passed each time.

The size check of ftlike then failed with a size below the file's end
("after writing chunk 64 the size is 1017856, the end of the file is
0xf9000", the disk size 0xf8800 against the cached 0xf9000), which led
to the write core's tail.

## The changes

| commit | change |
|---|---|
| `490332b94` | a kernel stack is released behind an RCU grace period; the release queue has no cap and drops nothing; the reaper sleeps on a wait queue |
| `135da8148` | a leaf's new first extent lowers the index key above it, at every depth |
| `64dcfe566` | the cached size is never lowered by the write core's tail |
| `adbcc9746` | the `kstackleak`, `exthole` and `rwcoh` probes, and ftlike's `ftl_press` and `ftl_watch` options |

## Verification

Gate on the rebased tree `adbcc9746` (the twenty commits of the two days):

- Builds of x86_64 (debug and release), riscv64 and aarch64, the three kernel commits of this round each on the three architectures; the minimal system at 2G, 4G and 8G; the riscv64 boot check.
- The reproducers on the debug kernel: `kstackleak` three runs PASS (60,000 forks as fast as possible: 244 kB lost); `exthole` three runs PASS (the three hole blocks and the block in front of the 1500-extent tree read back from the device); `ftlike` with a child holding 900 MB, five runs PASS; `rwcoh`, `diostale` ten runs PASS.
- The unit suites: x86_64 3414 passed, 0 failed; riscv64 3526 passed, 0 failed; aarch64 3264 passed, 3 failed (the three `kprobe` argument capture tests that fail on main as well).
- The full LTP list, on main's scan image with main's runner (`-I 4` for the tests that declare a long runtime): 1144 PASS, 166 FAIL, 27 CRASH, 2 TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF against main's 1137, 172, 26, 3, 3, 5, 449. Better: ftest01, ftest03, ftest04, ftest05, ftest07 and ftest08 (FAIL to PASS), getrusage04 (FAIL to PASS), msgstress01 (WARN to PASS). Worse: fanotify13 (killed by the runner's wall clock on both kernels, SIGTERM there and SIGKILL here) and send02 (3 of 4 subtests; FAIL in one of main's two scans of 2026-12-18 and 19 as well, and 4 of 4 alone, four times).
- Performance: Tier 1 on the release kernel: 25 of the 26 rows in band on the first boot (banners 1, panics 0, TERM 8, tick 100/s on both CPUs, null 56 ns, read 383 ns, write 72 ns, nanosleep p99 1.066 ms); `op_clock_gettime_avg_ns` read 108 ns against 85.5 ± 17.1, and by the rerun-once rule Tier 1 was taken again and read 84 ns, in band. The rerun's own row out of band was `fork_per_s` at 0.03 against 0.07 ± 0.01, a count of one to four forks in the window, which the first boot read at 0.07; the rerun ran with one other session's virtual machine on the host. Tier 2, same host, this tree's release kernel beside main `8766d5125`'s, the boards with equal `p1_null` and `p1_clock` rows (0.040 to 0.050 and 0.060 µs): 25 of the 28 compared rows within 4 percent or better. The first pair read `p6_mkdrmdir` 66.965 against 46.035 µs, `p6_unlink` 21.520 against 13.144 µs and `p6_write_fsync` 6289 against 5874 µs; four more boards of this tree and three of main were taken in one time window, with boards of the trees after 7, 14, 17 and 18 commits between them. Medians over all boards: `p6_mkdrmdir` 41.5 against 43.5 µs, `p6_unlink` 12.2 against 11.1 µs (+9.5 percent, inside the 20 percent band), `p6_write_fsync` 6078 against 6117 µs; one kernel's own boards spread as wide (the tree after 14 commits read 27.7 and 49.7 µs on `p6_mkdrmdir`), and the points after 7 and 14 commits read lower than both (28.9 to 33.7 µs). The first board was an outlier, not a regression.
- Thirty boots of the stock OH image on the release kernel: 29 of 30 reached the lock screen (24 at 10.1 s, 1 at 10.0 s, 4 at 8.0 s after the kernel's first line), with no panic and no slow start. Every boot of the series has `usb_host` segfault four times between 1.8 s and 2.0 s (a NULL pointer in `DdkListenerMgrAdd`: its listener list had not been initialized); in 29 the fifth instance comes up. In boot 27 it did not, the boot never completed and the animation stayed. The same four segfaults are in the series of 2026-12-15 on a kernel without these rounds; the crash is an open item, and so is the one boot in thirty that does not recover from it.

## Correction to the report of 2026-12-18

That report's ftest verdict named the write-back and truncate races as
the cause of ftest01, ftest05 and ftest07. Those races are real and
their reproducer failed before their fixes, but the full list kept
failing on the three tests after the sixteen commits: the causes in the
full list are the stack leak and the index key above. The three tests
pass in the full list with this round.

## Still open

- MemFree after a fork test is 5 to 9 MB lower than before it. It is
  not the stack release: a kernel without this round loses 420 kB in
  20,000 forks at 1,000 a second and 528 kB in 12,000 at 200 a second
  (about 25 bytes a fork). The source is not known.
- The first run of ftest01 after the stack fix hung for 150 s once; it
  was killed by the driver and has not been seen again in five runs of
  the same sequence.
- `diostale`'s reader phase is sometimes 10 to 30 times slower than its
  usual 2 to 4 s (see the report of the day before).
- `usb_host` of the stock OH image segfaults four times in every boot
  (its listener list is walked before it is initialized), and about one
  boot in thirty does not recover from it. The cause is not known yet:
  its PnP manager's initialization returns before the list is made (the
  sysfs scan fails, or a property is missing), or the device interface
  is attached ahead of the manager.
