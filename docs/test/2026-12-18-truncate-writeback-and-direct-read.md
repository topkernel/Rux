# A truncate and a write-back did not wait for each other, and a direct read reached the device before a write-back's new bytes

Date: 2026-12-18. Worktree `stack16` (branch `wb-land`), sixteen
commits on main `8766d5125`: `38852fc91`, `f249ab6b9`, `94c7ea5ad`,
`b57ab229d`, `93efe347d`, `0e9e77a63`, `7cd553452`, `eddea2018`,
`dfb1ddd5b`, `8cbae84af`, `c390e63d3`, `5f210f766`, `6d27bb0ae`,
`572681657`, `a0edee10e` and `511cdf3d6`. Classes: a write-back that
took the file's end outside the lock a truncate takes; a dirty bit
that two engines both thought was theirs; a caller that promised bytes
on the device without waiting for the flush carrying them; a mapping
published before its content; a lock-free walk of a tree that changes
under a lock; an eviction that made an entry disappear before the
write it owed.

## Verdict

**1. LTP ftest01, ftest05 and ftest07 failed on main
(`38852fc91`, `f249ab6b9`, `b57ab229d`, `7cd553452`).** The tests
write chunks of a file and truncate it from five processes. A
write-back read the file's size before it took EXT4_BIG_LOCK; a
truncate that ran in between freed the blocks, and the write took the
page for an extending write: a block where the freed one was, and the
file grown back to the page's end. The write-back has an entry of its
own now (`ext4_writeback_at_core`) that cuts the range at the file's
current end under the lock and stops at the first page that is no
longer the cache's live frame.

**2. A truncate left the cached inode copy at the old size, and the
flush of a dirty tail kept it there (`f249ab6b9`).** The truncate
stored its new size in the inode table and in the VFS inode, not in
the cached copy every read and flush is bounded by. The
delayed-allocation guard then saw dirty pages beyond the new size and
raised the cached size back. `ftlike` is the reproducer: five
processes, a size check after every write and truncate.

**3. A flush and a truncate did not wait for each other
(`94c7ea5ad`, `b57ab229d`).** A frame a flush has staged is in
write-back until the flush has written it, and a truncate or a punch
waits for the write-backs of the file to end before it takes the big
lock; the flush engine takes the big lock for its collection. Before,
a truncate retired the pages a flush of another process held, and a
staged page written after the cut landed in a block the truncate had
freed.

**4. The dirty bit of a frame was cleared by a flush that no longer
owned it (`93efe347d`, `0e9e77a63`, `eddea2018`).** The flush takes
the bit when it collects the page; a write that lands in the frame
during the flush marks it dirty again; a frame an invalidate retired
is not revived under a flush. Before, a write during a flush set a bit
that was already set, the flush's completion cleared it, and the bytes
never reached the device. The rules are unit tests
(`kernel/src/tests/page_cache_writeback.rs`).

**5. fsync, msync(MS_SYNC), sync_file_range, a direct read's
pre-flush and sync(2) returned while a flush of the file was in
flight (`dfb1ddd5b`, `8cbae84af`).** A page another flush carries is
not dirty, so a second flush does not find it. The callers wait for
the write-backs in flight (`ext4_write_and_wait_range`,
`wait_all_writeback_idle`) and make one more pass for the frames a
completed flush failed to write (INV-LOCK-14).

**6. LOOP_SET_FD and LOOP_CLR_FD took a sleeping mutex under a
spinlock (`c390e63d3`).** The flush of a file on the stacked
filesystem held the big lock and waited for the binding lock that the
detach held while it spun for the big lock. LTP writev03 reported
`DEADLOCK: spinlock stuck` on the loop device and every later request
of the device waited behind them. The order is EXT4_BIG_LOCK, the
device's `io_lock`, the binding lock (INV-LOCK-13).

**7. A direct read returned the bytes of a block's earlier life
(`5f210f766`, `6d27bb0ae`, `572681657`).** Three ways, found with the
`diostale` probe after LTP dio_read began to fail with the write-back
changes above:

- The block loop of a write inserted the new extent and made the
  block's buffer dirty afterwards. The direct reader takes a block
  whose buffer is absent or clean as one whose bytes are on the
  device. The buffer is made dirty first now.
- Direct reads and the probes of indexed directories walked the
  extent tree with no lock while a write-back changed it under the
  big lock. A trace of one short read showed the per-block lookup
  returning EIO. A walk is validated against the tree's writers now
  (`TREE_STATE`, `TreeWrite`, `tree_read`; INV-LOCK-15), and a reader
  that keeps meeting a writer waits on the big lock.
- `evict_one` removed a dirty buffer from the hash and then wrote
  it. In that window a reader found no buffer and read the device,
  where the block still held its old content; with four chunks of
  32 MiB against a buffer cache of 8192 entries, the evictions never
  stopped. The eviction pins the victim, writes it while it is
  hashed, and unhashes it after.

## How it was found

ftest01, ftest05 and ftest07 were FAIL in the last three full scans
on main (in the scan before those, r23, two of them passed: the race
does not show in every run). `ftlike` (LTP's ftest01 loop with a check
of the size after every step and a history of the last steps) failed
on the kernel before the fixes in four runs with five children, with
3, 4, 4 and 5 of the 5 children failing; with one child it passed in
five seeds. A trace
with hardware watchpoints on the cached inode's size and the inode
table's size (`gdbtrace2.py`) gave the first two mechanisms.

With those fixed, LTP dio_read failed: the file is written buffered
and read direct, and the reader compared what it got with what the
writers had left. The `diostale` probe does the same with a check of
every chunk: the bytes it got were the 0x01 of the file's first fill,
the same page read back clean an instant later, and no page was dirty
once the writers had exited. A size probe (one byte read direct past
the end) ruled out a shrinking size in 14 runs. A trace of the
per-block lookup with hardware breakpoints caught the EIO. The
eviction window was found by reading `evict_one`, whose comment
described it; the probe went from 8 of 10 to 10 of 10 with the order
changed.

## The changes

| commit | change |
|---|---|
| `38852fc91` | the write-back entry cuts the range at the file's current end under the big lock |
| `f249ab6b9` | a truncate stores its new size in the cached inode copy |
| `94c7ea5ad` | a flush keeps its frames in write-back until it has written them; a truncate and a punch wait for them |
| `b57ab229d` | the flush engine collects under the big lock; a truncate checks for staged pages under the lock |
| `93efe347d` | a flush takes the dirty bit when it collects the page |
| `0e9e77a63` | a write into a frame under write-back sets the dirty bit again; a retired frame is not revived under a flush |
| `7cd553452` | the write-back stops at the first page that is no longer the file's |
| `eddea2018` | unit tests of the dirty-bit rules |
| `dfb1ddd5b` | fsync, msync(MS_SYNC), sync_file_range and a direct read's pre-flush wait for the write-backs in flight |
| `8cbae84af` | sync(2) waits for the write-backs in flight and makes one more pass |
| `c390e63d3` | the loop device's management ioctls run under the big lock |
| `5f210f766` | a block's buffer is made dirty before its extent is published |
| `6d27bb0ae` | a tree walk taken without the big lock is used only when the tree was quiet |
| `572681657` | a dirty buffer is written while it is still in the hash, then evicted |
| `a0edee10e` | unit tests of the walk validation |
| `511cdf3d6` | the `diostale` probe of the archive |

## Verification

The sixteen commits were gated twice: on the tree they were made on (`cd16cf6fd`; each commit built on x86_64, riscv64 and aarch64), and after the rebase onto `8766d5125`, with the four commits of the next round on top, on the tree `adbcc9746`:

- Builds of x86_64 (debug and release), riscv64 and aarch64; the minimal system at 2G, 4G and 8G; the riscv64 boot check.
- The reproducers on the debug kernel, 27 runs, all PASS: `ftlike` with five children on one CPU and on two, with eight children, with a child holding 900 MB (three runs) and with the read-back of every written chunk (two runs); `diostale` with one chunk (five runs) and four chunks (five runs), no stale page after sync; the next round's `exthole` (three) and `kstackleak` (three).
- The unit suites: x86_64 3414 passed, 0 failed; riscv64 3526 passed, 0 failed; aarch64 3264 passed, 3 failed (the three `kprobe` argument capture tests that fail on main as well).
- LTP on the debug kernel. The list of the round (133 rows): 88 PASS, 10 FAIL, 27 EXECFAIL, 6 TCONF, 2 TIMEOUT, row for row the same as the run before the last three fixes. The full LTP list, on main's scan image with main's runner (`-I 4` for the tests that declare a long runtime): 1144 PASS, 166 FAIL, 27 CRASH, 2 TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF against main's 1137, 172, 26, 3, 3, 5, 449. Better: ftest01, ftest03, ftest04, ftest05, ftest07 and ftest08 (FAIL to PASS), getrusage04 (FAIL to PASS), msgstress01 (WARN to PASS). Worse: fanotify13 (killed by the runner's wall clock on both kernels, SIGTERM there and SIGKILL here) and send02 (3 of 4 subtests; FAIL in one of main's two scans of 2026-12-18 and 19 as well, and 4 of 4 alone, four times).
- Performance: Tier 1 on the release kernel: 25 of the 26 rows in band on the first boot (banners 1, panics 0, TERM 8, tick 100/s on both CPUs, null 56 ns, read 383 ns, write 72 ns, nanosleep p99 1.066 ms); `op_clock_gettime_avg_ns` read 108 ns against 85.5 ± 17.1, and by the rerun-once rule Tier 1 was taken again and read 84 ns, in band. The rerun's own row out of band was `fork_per_s` at 0.03 against 0.07 ± 0.01, a count of one to four forks in the window, which the first boot read at 0.07; the rerun ran with one other session's virtual machine on the host. Tier 2, same host, this tree's release kernel beside main `8766d5125`'s, the boards with equal `p1_null` and `p1_clock` rows (0.040 to 0.050 and 0.060 µs): 25 of the 28 compared rows within 4 percent or better. The first pair read `p6_mkdrmdir` 66.965 against 46.035 µs, `p6_unlink` 21.520 against 13.144 µs and `p6_write_fsync` 6289 against 5874 µs; four more boards of this tree and three of main were taken in one time window, with boards of the trees after 7, 14, 17 and 18 commits between them. Medians over all boards: `p6_mkdrmdir` 41.5 against 43.5 µs, `p6_unlink` 12.2 against 11.1 µs (+9.5 percent, inside the 20 percent band), `p6_write_fsync` 6078 against 6117 µs; one kernel's own boards spread as wide (the tree after 14 commits read 27.7 and 49.7 µs on `p6_mkdrmdir`), and the points after 7 and 14 commits read lower than both (28.9 to 33.7 µs). The first board was an outlier, not a regression.
- Thirty boots of the stock OH image on the release kernel: 29 of 30 reached the lock screen (24 at 10.1 s, 1 at 10.0 s, 4 at 8.0 s after the kernel's first line), with no panic and no slow start. Every boot of the series has `usb_host` segfault four times between 1.8 s and 2.0 s (a NULL pointer in `DdkListenerMgrAdd`: its listener list had not been initialized); in 29 the fifth instance comes up. In boot 27 it did not, the boot never completed and the animation stayed. The same four segfaults are in the series of 2026-12-15 on a kernel without these rounds; the crash is an open item, and so is the one boot in thirty that does not recover from it.

## Rows of the list that are not defects of this round

- fallocate04, fallocate05, fallocate06, diotest4, copy_file_range02 and link05 FAIL on main as well, with the same return codes.
- dio_truncate, dio_sparse, writev03, copy_file_range01 and diotest5/6 were killed by the wall clock of an older scan runner in the list of the round (30 s SIGTERM, 40 s SIGKILL); with main's runner they end by themselves and PASS on both kernels.
- fanotify13 and send02: see the full list above.

## Still open

- The reader's phase of the `diostale` probe is sometimes 10 to 30
  times slower than its usual 2 to 4 s (three of eight runs of one
  board: 41 s, 58 s, 77 s), with `ext4 dio gup: chain table full` on
  the console. The cause is not known; it was not checked whether main
  has it.
- One short read seen before the walk validation was in place hit
  neither of the two lookup-error arms of a trace; a second cause of a
  short read may exist.
- writev03 passes its four phases but takes 295 s against a limit of
  105 s: each phase runs its race loop until the time budget is gone
  (about 7 us per loop on tmpfs). Main times out on it as well.
