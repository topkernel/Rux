# The stock OH boot ran out of kernel heap: bisect, mechanism, essential fix (2026-12-12)

## Verdict

1. `main` stopped booting the stock OH image with **4de46184a** (12-11
   09:16, the revert of the ACL/xattr round). With the same images and
   the same parameters, the kernel built from the parent 44e537b0d
   reaches the lock screen and the one built from 4de46184a never does:
   3 boots each.
2. The boot dies of **kernel heap exhaustion during a directory walk**.
   init's restorecon library walks a tree of several hundred thousand
   files; every looked-up path leaves a dentry that holds its inode,
   nothing frees a dentry, and the heap runs out about 150,000 files
   in. 4de46184a only changed how far the walk gets: the dentry tree
   has never given an entry back.
3. Two changes on the way treated symptoms and are not part of the
   fix: `5ccb4b4d5` shrank the page cache from the slab path when a
   cache ran dry (the page cache is not what fills the heap: its data
   pages come from the zone allocator; reading a 1.2 GiB file on the
   unfixed kernel leaves the heap where it was), and a bounded inode
   cache search made the walk faster without bounding memory.
4. The fix gives the dentry tree and the inode cache the reference's
   shape (an entry nobody holds leaves) and gives the kernel heap a
   reclaim engine (watermarks, kswapd's pass, direct reclaim, a band
   for the allocations made under a lock). The reproducer that killed
   pid 1 now completes; the stock boot reaches the lock screen with no
   allocation failure.

## How the boots were taken

Every boot in this report uses the stock flow the demo video was
recorded with: `scripts/test/run-oh.sh <image dir> console` (release
kernel, q35, KVM, `-cpu max`, 8 GiB, 8 vCPUs, the unchanged images of
the image store, `-snapshot`). The stock image has no shell on the
console, so the screen is read once per second over the machine
protocol socket. The boot counts as reaching the lock screen when the
picture has been unchanged for 6 s, has the lock wallpaper's mean
brightness (150 to 161; the boot animation sits at 122 to 124) and a
non-empty clock area. The serial log is checked for `ALLOCTHROW`,
`Kernel panic`, `panicked at`, `BUG: hard lockup` and `DEADLOCK:`.

This is not the configuration the 12-11 retrospective took its boot
verdicts in (debug kernel, 4 vCPUs, a modified system image with an
extra disk and a console shell). A "clean boot" there did not imply a
boot here: every tree that report calls clean fails on the stock flow.

## First bad commit

| kernel | what it is | lock screen | notes |
|--------|------------|-------------|-------|
| 104214ff7 (12-09 06:51) | demo video kernel | reached (about 14 s) | no allocation failure |
| 72f03632c (12-10 22:50) | first mainline point after it | 66.7 s | |
| 346f3ed73, d3a2b2e41, a65ed08d8, 4f1434d43, 7e36c2519, f306b23d6 | mainline points between | 66.6 to 69.7 s | no allocation failure |
| 44e537b0d (12-11 07:44) | parent of the revert | 68.7 s, 68.6 s | no allocation failure |
| 4de46184a (12-11 09:16) | revert of the ACL/xattr round | never (3 of 3) | 10 `ALLOCTHROW` lines and 9 panic reports per boot |
| 08ff90452, c97e19048 | merges that carry the revert | never | |
| b64514979 | `main` on the morning of 12-12 | never | |

The bisect started from 104214ff7 (good) and c97e19048 (bad). Its
first run walked into the `fix-old-base` side branch; the commits there
sit on a 12-04 base without a week of boot fixes and all fail, which
says nothing. The table above lists mainline points only.

## What the failing boot does

1. `ALLOCTHROW heap: size=999424K free=0K`, then `PANIC: Allocation
   error`. The failing allocation is made from `sys_fstatat` (path
   buffer in `resolve_user_path`).
2. The allocation-failure path then overflows the 16 KiB kernel stack
   (`KERNEL STACK OVERFLOW: guard hit`, 696 bytes past the guard edge)
   and kills pid 1.
3. The lookups come from pid 1 inside its restorecon library
   (`librestorecon.z.so`): `getdents` plus
   `newfstatat(..., AT_SYMLINK_NOFOLLOW)` on every entry. Sampled
   names are SDK-style files (`test_path_hook.py`).
4. The memory does not come back because of two properties of the
   cache:
   - **Dentries are never reclaimed.** A lookup leaves a dentry under
     its parent (`children: BTreeMap<String, Arc<Dentry>>`), the
     dentry holds `Arc<Inode>`, and the dentry holds its parent. Only
     unlink, rmdir and rename remove a positive dentry.
   - **The inode cache cannot shrink while dentries exist.** An entry
     may leave only when nothing else holds the inode, so the cache
     grows past its cap and every new arrival runs the overflow search
     across all 1024 buckets under the cache lock with interrupts off,
     finding nothing.

Memory dumps taken about one minute into the boot (2 GiB of guest RAM
each, read over the machine protocol socket and scanned offline):

| kernel | cached inodes | held only by the cache and one dentry | lookups | evictions |
|--------|---------------|----------------------------------------|---------|-----------|
| 4de46184a | 113,626 | 113,588 | 1,002,239 | 5 |
| 44e537b0d | 69,064 | 67,864 | 819,188 | 17,270 |

The extra holder is the same word in every sampled inode: offset 0x98
of a dentry, its `inode` field.

Counters read through the debugger while the first walk runs (seconds
after QEMU start):

| kernel | t | cached inodes | lookups | evictions |
|--------|---|---------------|---------|-----------|
| 4de46184a | 8 / 20 / 44 | 85,316 / 117,204 / 151,478 | 737,598 / 1,039,555 / 1,337,374 | 5 / 5 / 6 |
| 44e537b0d | 6 / 24 / 36 | 50,167 / 90,805 / 105,953 | 604,440 / 1,136,579 / 1,371,996 | 13,965 / 25,875 / 32,315 |
| 104214ff7 | 5 / 14 / 21 | 50,970 / 95,359 / 112,831 | 529,166 / 926,249 / 1,091,343 | 173 / 178 / 178 |

All three kernels pin most of what they look up. The video kernel
survives because it reaches the lock screen at 14 s; the reverted one
is still adding entries at 44 s and runs out of heap.

## What the ACL revert changes (observed, not explained)

The two logs differ in the order init's work runs, not only in speed:

- 44e537b0d: second-stage init runs its mount helpers (resize2fs,
  e2fsck, check_module_update_init) at 0.38 s. At 45.5 s the ability
  manager reports `set samgr ready ret : failed` (one ability's start
  took 45,000 ms; one binder transaction took 49,040 ms). At 52.68 s:
  `restoreContentRecurse failed for '/mnt/sandbox', err 40`.
- 4de46184a: the same helpers run at 53.49 s, right after
  `active virtual InitQuickfix`; the allocation failures begin at
  once.

`err 40` is restorecon's own return code `SELINUX_FTS_ELOOP`: its
`fts` walk (`FTS_PHYSICAL`) met a directory whose device and inode
number equal an ancestor's (`FTS_DC`, a cycle through bind mounts) and
stopped (`selinux_restorecon.c`, `RestoreconRecurseFromParentDir`). In
the reverted boot no such line is printed before init dies.

Two readings fit these facts and were not told apart: the reverted
tree's walk of `/mnt/sandbox` finds no cycle (either the cycle is not
there yet when the walk passes, or the kernel reports the two visits
of one directory with different device or inode numbers), or it only
reaches that point later and dies first. A path-level comparison of
the two walks was not made. Either way the fatal part is in the
kernel: a directory walk must not be able to exhaust the heap.

## Reproducer

`scripts/test/walkprobe_boot.py` builds a private ext4 image whose
init is the probe `test/walkprobe.c` (archived in
`userspace/probes/probes.tar.gz`, restored by
`userspace/probes/extract.sh`) and judges the boot: exit 0 when the
probe finishes with every count at zero, 1 otherwise. `/tree` holds
4000 directories with 100 files each, every file with a `user.probe`
xattr; the tree is made on the host, because a kernel without dentry
reclaim cannot make it. The probe walks the tree with fts and calls
fstatat and lgetxattr on every entry, three passes; it records the
inode numbers on the first pass and compares on the others, creates
12,000 files in a tmpfs between the passes, reads `/proc/meminfo`
after every pass and asks for kernel buffers of 64 KiB to 4 MiB at
the end. 404,000 entries per pass, 1,212,000 in all; 2 GiB, 2 vCPUs.

    scripts/test/walkprobe_boot.py                     # the default release kernel
    scripts/test/walkprobe_boot.py --mt 180 --smp 8    # plus 180 s of lookups under reclaim

On the kernel without the fix the probe dies after its first pass the
way the OH boot does (`ALLOCTHROW`, heap free 0 K, pid 1 killed).

From the repository, on the final kernel (the image built by the
driver in 9 s): without options PASS in 32.7 s, passes of 5.63, 4.66
and 4.68 s, every count zero; with `--mt 20 --smp 8` PASS in 41.5 s,
2.05 million lookups by seven threads with no mismatch, the maker
thread's 28,027 operations with none failed, heap free 17.7 to 23.5
MiB throughout.

## The fix

Per file the walk leaves about 3.4 KiB in the heap: the `Dentry`
object (1 KiB size class), the inode's attribute map node (1 KiB class:
the xattr is loaded when the inode is created), the inode object
(512 B class), a share of the parent's child map leaf, the name and
xattr strings. 400,000 files are about 1.3 GiB; the heap is 976 MiB.

Six commits, in order, each one building and passing the unit suite on
its own:

0. **The ACL/xattr round is back** (`3b0b1915a`, a revert of 4de46184a:
   the eager population of the ACL and extended attributes when an
   inode is created). It is the first bad commit undone, and the stock
   boot needs it (next section).
1. **small_alloc** (`67ea1d0cb`). The per-class active page list is
   doubly linked; an empty page leaves through its own two links. It
   used to be found by a walk from the head, capped at 8192 steps:
   harmless until something freed small objects in bulk, wrong from
   then on (past the cap the page went back to the buddy with the list
   still naming it).
2. **Inode cache** (`641dd5163`). 65,536 buckets, each the head of a
   chain whose link sits inside the inode (the reference's `i_hash`).
   No cap, nothing allocates in the cache, and an entry leaves when its
   last holder lets go (`icache_release`: the reference's `iput` that
   reaches a zero count). ext4's inode destruction no longer reads the
   disk: `vfs_unlink` marks an inode whose last link went (from the
   on-disk count, read before the operation completes), and the
   destructor frees only a marked one.
3. **Dentry reclaim** (`2e251cf79`). Every dentry goes on a list at
   insertion, oldest first, as a weak entry in 16 KiB chunks. A pass
   takes a leaf dentry that only its parent's map holds out of the
   map; the inode goes with the object. A dentry with children, held by
   a file, a task or a mount stays and goes to the end of the list;
   one used since the last pass gets one more round
   (`DCACHE_REFERENCED`). A removed dentry is parked for the existing
   reader-quiescent drain. The pass allocates nothing: it runs to
   satisfy an allocation.
4. **Heap reclaim** (`5a1ab5e0c`). The allocator keeps an exact
   free-page count with its bitmap. Watermarks min / low / high are one
   sixty-fourth of the heap and up (16 / 20 / 24 MiB at 1 GiB); one
   check per jiffy on the allocation path wakes kswapd below low.
   kswapd's pass over the heap runs dentry rounds until the heap is
   above high. Direct reclaim: the task whose allocation failed frees
   what nobody uses and retries, one direct reclaimer at a time, only
   where sleeping is allowed. The band above min is what the
   allocations made under a lock live on (next section). Four trace
   events in the reference's format (`mm_vmscan_direct_reclaim_begin`
   / `_end`, `mm_shrink_slab_start` / `_end`); `/proc/meminfo` reports
   Slab, SReclaimable, SUnreclaim and KReclaimable (were 0).
5. **The slab path's page-cache shrink goes** (`d94aa9c64`). `kmalloc`
   used to shrink the page cache synchronously when a cache ran dry
   (5ccb4b4d5, main's answer to the same exhaustion). The page cache
   is not what fills the heap, and the shrink made the reproducer's
   pass 6.1 to 6.7 s long against 4.0 to 5.0 s without it (two runs
   each, same image, same day); with the
   heap reclaiming for itself it is redundant.

## The reclaim engine alone does not bring the stock boot up

A kernel built from the series without its first commit (main's ACL
and extended-attribute code plus the reclaim engine) was booted once on
the stock flow: no lock screen in 120 s, the screen stays black, and
24 allocations fail (14 of 1.2 MiB, 6 of 256 KiB, one each of 164 KiB,
184 KiB, 1 MiB and 2.5 MiB; all from init's children), with 18 to 25
MiB free and no free block above 512 KiB. `drm: create_dumb failed
ret=-12` five times. The reproducer on the same kernel completes its
walks and fails every extended-attribute read (xattr_err 1,200,000):
without the round there is nothing that reads them.

Two things follow. The ACL/xattr round is not an optional extra of
this fix: main's boot is broken by its absence and by the unbounded
dentry tree together. And a multi-page request on a fragmented heap
still has no answer: dentries that stay (a directory's, one a file
holds) sit one to a slab page and keep the page from joining its
neighbours, so no block of 256 KiB or more forms although 25 MiB are
free. The heap has no compaction; the direct reclaim retries up to 256
rounds for such a request (it frees up to about 700 MiB that way) and
that was enough in every run of the complete series (44 multi-page
requests of 64 KiB to 4 MiB in each reproducer run, none failed) but
not there. Item 8 of the open list.

## Why the band above the min watermark

The first version of the reclaim passed the walk's three passes and
then lost pid 1 anyway:

    sys_read
      ext4_file_read_cached_dst
        fill_page_cache_batch
          drain_batch
            PageCache::insert_ext          BTreeMap node, 280 bytes
              handle_alloc_error           heap free 0 K

The node is allocated under the page cache lock. A task under a
spinlock cannot reclaim, so that allocation has to find memory. The
allocation that can reclaim took the heap's last pages instead: the
fast path hands out whatever is free, and the slow path runs only once
nothing is. The kernel was 317 direct passes and 144 kswapd rounds
into keeping the walk alive, and had nothing left for a locked
allocation.

The reference does not let it come to that: `__zone_watermark_fast`
sends a task that can reclaim to the slowpath when free memory is at
the min mark, before its allocation, and the mark is what the
allocations that cannot wait draw on. The same here: an allocation
that comes out of the band above min is followed by a reclaim pass
until the heap is above min again; an allocation under a lock takes
from the band. A pass that removes nothing runs once per jiffy at
most.

## Defects found and fixed on the way

All in the first versions of the reclaim; each has a test.

- The reclaim list was one doubling array. At 261,120 entries it asked
  for one contiguous 4 MiB block while 58 MiB were free in blocks of at
  most 16 KiB. Chunks of 16 KiB now.
- A first chunked version reported only the missing chunk of a new
  queue, not the missing room for it; the push found no slot.
- The pass put a dentry that stayed back at the end of the list without
  looking for room; on a full queue that is the push's assertion. The
  room check and the push are one critical section now.
- A count that bridged "room reserved" and "entry pushed" was left
  behind by a task that died in between, and the list then reserved
  forever (an empty queue: 0 + 0 > 0 is false). There is no count any
  more: the push that finds no slot leaves the lock, adds what is
  missing and looks again.
- A round whose park drain had to wait for a reader reported 0
  progress; the direct reclaim loop read that as "nothing left to
  free" and gave up. The round now waits for the drain (bounded) and
  reports the dentries it removed.
- The order in the direct reclaim's trace event underflowed for every
  allocation up to one page (a panic in the test build).
- A test called the pass with its own strong reference to a dentry:
  two holders, which is what a pass's own reference gives, so the pass
  took the dentry for unused. It had passed only because the park
  buffer happened to be full.

## Verification

The gated tree is `d94aa9c64cee5ba61bfed6b9e889ac95cb6a7626`, the series'
last commit, on origin/main `a61cfa6e4b7e968f9b1c0e66301be3df828c91c2`.
The tip that is pushed adds to `d94aa9c64` a test file under
`kernel/src/tests/`, documentation, two drivers under `scripts/test/`
and the probe archive; no other kernel source differs (the trees
compared with `git diff --stat`). The kernel carries its commit id and
its build time in the image (`kernel/build.rs`), so two builds are
never byte for byte equal. With those two strings replaced, the
release image built at the tip and the one Tier 1, pbench and the
reproducer from the repository ran on (`build d94aa9c64 release
2026-12-12 20:19:56`) are byte for byte equal (11,853,888 bytes), and
so are the ELF files of the tip's build and of the earlier build the
reproducer's three runs and the nine OH boots ran on (11,378,872
bytes).

| Check | Result |
| --- | --- |
| x86_64 / riscv64 / aarch64 build | rc=0 for each (x86_64 debug and release, riscv64, aarch64) |
| Unit suite x86_64 | 3203 of 3203 on the pushed tip (`1952a7b94`: the tree of `d94aa9c64` plus two tests under `kernel/src/tests/`); 3201 of 3201 on `d94aa9c64` |
| Unit suite riscv64 | 3318 of 3318 on the pushed tip; 3316 of 3316 on `d94aa9c64` |
| Walk reproducer | 3 of 3 runs: 404,000 entries per pass (4.1 to 4.9 s), no stat error, no wrong inode number, no failed attribute read (1,200,000), no failed large allocation (44 of 44); heap free 15 to 25 MiB at the end of a pass |
| Stock OH boot to the lock screen | 5 of 5: 36.1, 23.8, 24.9, 24.8, 25.8 s; no allocation failure, no panic, no deadlock report |
| Stock OH boot, 180 s, lock screen up at 178 s | 3 of 3; no allocation failure, no panic, no lockup report, no deadlock report in 180 s |
| riscv64 minimal-system boot | PASS with the driver's verdict: kernel banner, the shell's prompt after each of its three commands, the /proc listing, the loadavg line, no panic mark |
| x86_64 minimal-system boot (debug kernel) | 2 GiB, 4 GiB, 8 GiB: the probe ran at 0.3 s, no panic, heap region 976 MB in each |
| Lookups under reclaim (7 threads, 180 s, 8 vCPUs, two runs) | 6.63 million and 16.3 million full path lookups, each checked against the inode numbers of the first pass: no mismatch, no error, no bad attribute, no bad content; the maker thread's 278,883 creates, renames, unlinks, mkdirs and rmdirs in a tmpfs: no error beyond the expected ones; 3.5 million dentries reclaimed in the first run (4,285 direct passes, 576 kswapd passes) with no failed pass and no waiter giving up; no allocation failure, no panic |
| Page-cache probe (1.2 GiB read) | 1,288,491,008 bytes in 314,573 blocks: 0 bad, 0 short read, 0 read error (2 runs) |
| Stock OH boot, debug kernel (the plain debug build of `d94aa9c64`) | lock screen at 31.3 s; no allocation failure, no panic, no assertion, no deadlock report |
| Reproducer from the repository (`scripts/test/walkprobe_boot.py`) | A fresh image, built by the driver in 9 s: without options PASS in 32.7 s (passes of 5.63, 4.66, 4.68 s, every count zero); `--mt 20 --smp 8` PASS in 41.5 s (2.05 million lookups by seven threads, no mismatch; the maker thread's 28,027 operations, none failed) |
| `make verify`, step 4 (`kernel/verify`) | 1154 of 1154 |
| Performance gate Tier 1 | Two boots of the final kernel: boot clean, 24 of the 26 rows in band in each; the rows out of band are out of band on the base kernel too (detail below) |
| Performance gate Tier 2 (pbench) | Six boots, the release and the debug kernel of both trees: every row with an anchor within ±20 % or faster than it; against the base kernel of today three rows are slower by 7 to 12 % and one by 8 %, the rest equal or faster (detail below) |

`make verify`'s steps 1 and 2 (the sync check and the unsafe gate in
check mode) fail on the base tree and on this one with the same
findings: the 5 divergences between the kernel and the verify copies,
the ratchet's 22 lines about removed registry files, 3 hot-path print
sites, and regions without a ledger row (1550 on the base, 1549
here). The series adds none of them: `scripts/unsafe_gate.py --diff
a61cfa6e4` reports 16 new region ids, each with a row.

Each commit of the series builds and passes the x86_64 unit suite on
its own tree: 3179 / 3180 / 3183 / 3197 / 3201 / 3201 tests, no
failure (the trees the runs were taken on are the committed trees,
compared by tree hash). The test commit after it adds two tests of its
own: a tmpfs file keeps its content, mode and inode number across a
reclaim that takes its dentry, and a unix socket bound to a path is
connected to, accepted and written to after its dentry's reclaim.

The concurrent phase of the reproducer (`probe.mt=<seconds>` on the
kernel command line) is the lookup-under-reclaim test: the heap sits at
its watermarks for the whole run, so every lookup allocates where
reclaim is at work.

### Performance gate detail

Tier 1 (`scripts/perf-gate.sh --tiers 1`: one quiet OH boot of the
release kernel, q35, KVM, 4 GiB, 2 CPUs, settle 300 s, window 60 s):
two boots of the final kernel and two of the base kernel, taken in the
evening on the same host, one virtual machine at a time. The
nanosecond rows are in-kernel durations (trimmed means); each cell
gives the two boots in order.

| Row | Band | Final tree | Base `a61cfa6e4` |
| --- | --- | --- | --- |
| banners / panics / OOM / init exits | 1 / 0 / 0 / 0 | 1 / 0 / 0 / 0, 1 / 0 / 0 / 0 | 1 / 0 / 0 / 0, 1 / 0 / 0 / 0 |
| records left in the trace ring, per second | 7067 ± 1413 | 4574, 3951 (FAIL) | 4682, 5182 (FAIL) |
| census TERM | 7 ± 2 | 5, 4 (FAIL by one) | 5, 6 |
| census REFUSED | 0 ± 1 | 0, 0 | 0, 0 |
| jiffies rate, lowest CPU | ≥ 99.5 | 99.5, 99.5 | 99.5, 100.0 |
| idle share, % | ≥ 91.3 | 93.9, 97.0 | 27.0 (FAIL), 93.0 |
| context switches per second | 3446 ± 689 | 2832, 2919 | 2319 (FAIL), 3293 |
| forks per second | 0.07 ± 0.01 | 0.03 (FAIL), 0.07 | 0.38 (FAIL), 0.12 (FAIL) |
| RCU softirqs per second | 16.7 ± 3.3 | 16.4, 16.4 | 29.7 (FAIL), 22.5 (FAIL) |
| timer interrupts per second | 451 ± 90 | 453, 452 | 454, 449 |
| free memory, MB | ≥ 1441 | 1592, 1601 | 1818, 1813 |
| null call, ns | 67.0 ± 13.4 | 62, 73 | 72, 67 |
| clock_gettime, ns | 85.5 ± 17.1 | 86, 82 | 91, 82 |
| read, ns | 383 ± 76.6 | 452, 396 | 5852 (FAIL), 6457 (FAIL) |
| write, ns | 68.5 ± 13.7 | 71, 76 | 68, 68 |
| nanosleep 1 ms, p99 | 1.086 ± 0.217 ms | 1.057, 1.059 | 2.150 (FAIL), 1.291 |
| deadlock reports / task dumps / NMI backtraces | | 0 / 0 / 0, 0 / 0 / 0 | 1 / 1 / 1, 0 / 0 / 0 |

What the rows out of band say:

- **The syscall row does not measure the syscall rate on either
  kernel.** It divides the records left in the trace ring by the ten
  seconds of its counting window. The ring overflows on both kernels
  (35,737 to 49,776 records dropped of ten seconds), so the records
  left are what the ring holds, not what the system did. Events
  produced, the probe's own definition (records plus overrun): 8944
  and 7698 per second on the final kernel, 9159 and 10,160 on the
  base, against an anchor of 7067. The image makes more syscalls at
  that point of the boot than when the anchor was taken, and the final
  kernel makes 7 to 20 percent fewer than the base (open item 14).
- **The base kernel's read is 14 times slower, in both boots** (5852
  and 6457 ns against 396 and 452). On the base, `kmalloc` shrinks the
  page cache synchronously when a cache runs dry. Its first boot
  stalled right there: `DEADLOCK: spinlock stuck`, the spinner in
  `PageCache::shrink` and the holder in `evict_one_locked`, then a task
  dump and an NMI backtrace request, and 27 percent idle in the window.
  At the end of the window the base kernel holds 411 MB of page cache
  against the final kernel's 620 MB, which is what a page cache
  shrunk from the allocation path looks like. Which allocation inside
  the read takes that path was not traced call by call; the series
  removes the path (commit `d94aa9c64`).
- **census TERM 4 against a band of 5 to 9, and forks 0.03 against
  0.06 to 0.08**, once each on the final kernel; the base kernel reads
  5 and 6, and 0.38 and 0.12. Both count what the image does during
  the boot; neither moved with the series.
- The base kernel's two boots are out of band on seven and four rows,
  the final kernel's on two and two.

Tier 2 (pbench, `--tiers 2`), six boots on the same host: the two
release kernels once each, the two debug kernels twice each. Medians
in µs; the anchors come from an older kernel and today's base kernel
is already 4 to 5 times faster than they are on the p1 and p2 rows,
so the comparison that says something about this series is the one
between the two kernels of today.

| Row | Release, final | Release, base | Debug, final | Debug, base |
| --- | --- | --- | --- | --- |
| p1 clock_gettime | 0.060 | 0.060 | 0.070, 0.070 | 0.070, 0.070 |
| p1 null call | 0.050 | 0.050 | 0.050, 0.050 | 0.050, 0.050 |
| p2 context switch | 0.160 | 0.145 | 0.240, 0.240 | 0.240, 0.245 |
| p4 fork + exec | 78.0 | 108.1 | 88.8, 86.2 | 127.8, 124.4 |
| p4 fork + exit | 43.0 | 44.3 | 49.1, 49.5 | 53.4, 47.3 |
| p5 pipe round trip | 0.210 | 0.210 | 0.230, 0.210 | 0.240, 0.210 |
| p6 stat | 0.371 | 0.371 | 0.381, 0.391 | 0.371, 0.381 |
| p6 open + close | 0.761 | 0.691 | 0.872, 0.862 | 0.781, 0.791 |
| p6 open + cached read + close | 1.052 | 0.942 | 1.212, 1.122 | 1.122, 1.052 |
| p6 getdents, one directory sweep | 33.1 | 32.9 | 36.1, 35.7 | 36.0, 36.4 |
| p6 append | 0.631 | 0.661 | 0.761, 0.902 | 0.741, 0.741 |
| p6 mkdir + rmdir | 39.0 | 138.5 | 45.5, 57.0 | 113.2, 112.8 |
| p6 unlink | 9.56 | 23.74 | 13.03, 13.79 | 27.42, 34.08 |
| p6 write 4 KiB + fsync | 6467 | 5957 | 7323, 6825 | 6192, 6913 |
| p7 sleep 1 ms | 3.40 | 3.38 | 3.64, 4.43 | 3.61, 4.50 |

The other fourteen rows (three page faults, ten unix socket rows, the
tick row) read the same on both kernels within 6 percent.

- **Faster:** mkdir + rmdir 2.5 to 3.5 times (the ext4 inode destructor
  no longer reads the inode block), unlink 2.2 to 2.5 times, fork +
  exec 1.4 times.
- **Slower, the same in every pair: open + close by 10 percent** (70 to
  80 ns) **and open + cached read + close by 7 to 12 percent** (80 to
  110 ns). A seventh boot, on a kernel of this series without the ACL
  round (so that the permission check could be ruled out), reads the
  same two values as the final kernel (0.761 and 1.062), so the cost
  is the reclaim round's. It is in the code: the close of a file calls
  `icache_release`, which takes the inode cache's lock and finds the
  entry still held. One lock round trip per close (open item 15).
- **Slower: write + fsync by 8 percent** (5957 to 6467 µs on the
  release kernels; 6553 to 7074 as the means of the debug pairs). The
  kernel without the ACL round reads 5966. Two boots of the same debug
  kernel differ by 12 percent on this row, so this is not resolved
  (open item 16). Its p99 is better on the final kernel in the debug
  pair (0.25 against 1.07 ms, first boot of each).
- `p6 append` differs by 18 percent between two boots of the same
  debug kernel; the release pair reads the final kernel 5 percent
  faster.


## Corrections to the 12-11 retrospective

- "OH boots clean again 2/2" was measured in the debug/trace
  configuration only. On the stock flow the same trees never reach the
  lock screen.
- 4de46184a is listed there as an ACL revert "convicted by the other
  lane's OH A/B battery". On the stock flow it is the commit that
  broke the boot. Its own evidence came from the debug/trace
  configuration as well, and it was pushed without a boot on the stock
  flow.
- The report's process gap 1 ("landed without an OH boot") applies to
  the revert too.
- The reason the revert gave, an eager ACL read that holds the big ext4
  lock until the boot stalls, is not what the stock flow shows once the
  caches can shrink: with the same eager read in place the stock boot
  reaches the lock screen in every boot of the final tree (table below),
  no deadlock report. Whether that stall exists in the debug/trace
  configuration on the fixed line was not looked at (open item 9).

## Open items

1. The xattr of every inode is loaded when the inode is created (1 KiB
   class per file). The reference loads it on first use. Lazy loading
   would take about a third off the cost of a walk.
2. `Dentry` is 512 bytes and lands in the 1 KiB class.
3. Why the ACL revert changes what init does (section above).
4. Boot time: the lock screen comes at 23.8 to 25.8 s in four of five
   boots of the final tree and at 36.1 s in the fifth, against the
   video's 14 s. The spread is not bisected.
5. The allocation-failure path overflows the kernel stack when it runs
   on top of a deep syscall frame.
6. The release build's `tracing_on` defaults to 0; the reference's is 1
   from boot. An event enabled through `events/*/enable` records
   nothing until `tracing_on` is written.
7. A long boot at the lock screen prints `BUG: hard lockup - CPU#N
   stuck for 0s!` zero to two times (seven 180 s boots of the final
   kernel: four with, three without; the logs of mainline points before
   this series have them too). The program counter is in a user task's
   system call and the stuck time is 0 s, so the report is the
   nmi-watchdog's and not a lockup this round introduced. Not touched.
8. An allocation made under a spinlock when the heap is really full
   (nothing left to reclaim) still fails, and a multi-page request on
   a fragmented heap fails while 25 MiB are free (section above).
   Before this change both points were reached with hundreds of MiB of
   reclaimable cache held in the dentry tree.
9. The debug/trace configuration of the 12-11 reports (debug kernel,
   modified system image with a console shell) was not booted again on
   the fixed line. The debug kernel was, on the stock flow (table above).
10. The lock-free path walk's liveness gap is still open on `main`:
      a plain last release of a dentry frees it at once, and only the
      mutator paths that remember to park protect a reader that holds a
      raw pointer (the 12-11 retrospective's panic family; its fix,
      DeferredArc, was reverted that night and is not on `main`). The
      reclaim pass parks what it removes and frees nothing outside the
      existing drain protocol, but it removes dentries far more often
      than unlink did, so the gap is reached more often. Two runs of the
      concurrent phase (23 million lookups by seven threads while the
      pass removed 3.5 million dentries) show none of it; that is
      evidence, not a proof.
11. `hres-gate stuck: ... streak=100` is printed five to eight times in
   every boot that reaches the lock screen, around 9 to 11 s, one line
   per CPU. The kernel of the demo recording prints it seven times
   (20.1 to 26.0 s in its log); the kernels of 12-10 and 12-11 print it
   never because they stall or die before that phase. It is the
   existing monitor in `expire_hres_inline` (100 timer interrupts in a
   row whose earliest deadline is within one tick), and it fires in the
   seconds when the services start together. Not this round's, not
   touched.
12. On the variant without the ACL round init's children ask the kernel
   heap for one contiguous 1.2 MiB block, 14 times in 120 s. What that
   allocation is was not identified (the failure line of the release
   kernel carries no stack). With the round in place no boot of the
   final tree prints an allocation failure (9 boots to the lock screen
   and 7 reproducer runs on the final kernel).
13. Reading a 1,229 MiB file on a 2 GiB machine leaves `Cached` at
   487,284 kB and `MemFree` at 485,856 kB from the 512 MiB mark on (the
   page-cache probe's meminfo lines). The round does not touch that
   limit; noted as it is.
14. Tier 1's syscall row divides the records left in the trace ring by
    the seconds of its counting window. The ring overflows on both
    kernels (about as many records dropped as kept), so the reading is
    the ring's capacity in records and not the syscall rate: 3779 to
    5182 a second against a band of 5654 to 8480, on the base kernel
    as on the final one. Records plus overrun, the probe's own count
    of events produced: 7698 to 10,160 a second. The row should count
    events produced, and its anchor should be taken again on that
    basis.
15. A file's close calls `icache_release`, which takes the inode
    cache's one lock, walks the hash chain and finds the entry still
    held by its dentry: one lock round trip per close, and one lock
    for the whole cache. pbench reads it as 10 percent on open + close
    (0.691 to 0.761 µs) and 7 to 12 percent on open + cached read +
    close. A count read before taking the lock, or a lock per bucket,
    would take the cost away; neither is done here.
16. pbench's write + fsync reads 8 percent slower on the final kernel
    (5957 against 6467 µs on the release kernels). The kernel without
    the ACL round reads the base's value, and two boots of the same
    debug kernel differ by 12 percent on this row, so the difference
    is not attributed.
17. At the end of the Tier 1 window the final kernel's heap holds
    761 MB against the base kernel's 463 MB (slab 607 MB, of which
    157 MB are dentry and inode objects). The difference is not broken
    down; the attribute maps the ACL round loads with every inode are
    the likely part, and they are counted with the slab that is not
    marked reclaimable although they go with their inode. Free memory
    stays in band (1592 and 1601 MB against a floor of 1441).
