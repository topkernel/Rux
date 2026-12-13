# A failed fork copy kept its pages, and four defects found on the way

Date: 2026-12-14. Lane: ltp-fixes, worktree `swapfork`, branch
`fork-fail`, seven commits on `27d69d8eb` (`1a0a037da` to `6983f56d7`).
Class: a leak under memory pressure; stale data through a hole of a
file; data loss on riscv64 (a correction of the report of 2026-12-13);
a mapping removed under another thread; a count that was not what it
said (aarch64).

## Verdict

Five defects. The first is the one this round set out to fix; its unit
test found the second, the third and the fifth; the fourth is a fix that
another lane had made on 2026-12-13 and that had not reached main.

1. **A page-table copy that failed kept the tree it had built.** Every
   failure inside the fork's copy after the child's root was allocated
   returned without releasing the part of the tree it had built. The
   references and the map counts taken on the parent's pages, the
   page-cache pins, the swap slot references and the page-table pages
   stayed taken, on the three architectures. A fork that failed for
   want of memory under memory pressure made the pressure worse.

2. **A hole of a file read back the previous owner's bytes.** A
   `FileBuffer` (the content of the in-memory regular files) grows by
   64 KiB chunks taken from the page allocator. A page-backed chunk was
   taken without zeroing. `write(2)` past the end and `ftruncate(2)`
   promise zeros for the part nobody wrote, and a reader got whatever
   the block held before. The allocator's `__GFP_ZERO` flag, which is
   what asks for a zeroed block, was declared and ignored.

3. **riscv64 did not inherit the swap entry.** The report of 2026-12-13
   says the fork copy inherits a swapped-out page on three
   architectures. On riscv64 the code went into the loop over the
   table above the leaf table, where a swap entry never sits: the leaf
   loop still skipped it, and a riscv64 child still got a zero page
   where the parent had data in swap. x86_64 and aarch64 were right.

4. **A detach removed another attachment of the same segment.** LTP
   `shm_test` (thirty threads attaching and detaching shared memory in
   pairs) died with SIGSEGV in every scan. Two attachments of one
   segment at adjacent addresses were merged into one mapping record,
   and `shmdt` removed the whole record. The irqstack lane found and
   fixed it on 2026-12-13 (`edf19f951`, `ea75f2347` on its branch
   `boot-walk`), with the second defect of that test: an attach that
   names no address chose its address under a read hold and inserted
   the record later, so two threads got the same gap and the second
   attach failed with ENOMEM. The two commits are on main with this
   round; the rest of that branch is not.

5. **The aarch64 page-table ledger counted each frame twice.**
   `stamp()` raises the count when the bit is new, and the allocator
   raised it a second time; mapping a kernel page raised it once more
   for a leaf. `live_count()` reported that number as the live frames.
   The count was neither the frames allocated nor the frames alive.

## How each was found

**The copy.** The report of 2026-12-13 left it open. The failure has to
be driven deterministically to test it: a stale swap entry (an entry
that names a slot carrying no reference) stops the copy at that entry,
after every page below it was copied. The test maps one page in each
of 64 leaf tables, a gigabyte apart, and puts a stale entry behind the
last page. On the kernel before the fix the fork failed and the
page-table ledger stood at 276 frames against 146 before: 130 frames
stayed allocated, the copy's root, one upper table, 64 middle tables
and 64 leaf tables.

**The file hole.** The unit test `gap zeros` (a write at offset 4096
into an empty `FileBuffer`; the 4096 bytes below must read as zeros)
failed in the same suite runs: on x86_64 in one run of three with the
copy test before it, on riscv64 in two of two. It passed before by
luck of what the freed block held: the new copy test frees 194 frames
right before it, and the buddy hands the block freed last back first.
With the fix reverted, the strengthened test fails three rounds of
three, on x86_64.

**The riscv64 entry.** The copy test runs on every architecture. On
riscv64 it failed in its first form with `failed=false`: the fork went
through the stale entry instead of stopping. The inheritance stood in
the wrong loop.

**The detach.** `shm_test` crashed alone on both kernels of the
previous round (CRASH and TIMEOUT, the same fault). The fix was on
another lane's branch; the two commits apply to main unchanged and
carry 18 suite tests.

**The ledger.** The copy test run on aarch64 failed with 260 frames
left in the count for the 130 the copy had built: the count was raised
twice per frame. The suite is not part of the routine gates on
aarch64; it was run for this round because the copy test reaches
code that has a copy on each architecture.

## The commits

**`1a0a037da`: `__GFP_ZERO` zeroes the block.** `alloc_pages` zeroes
every page of the block when the flag is set, where the reference's
`prep_new_page` does it. Nothing else changes. Suite test `__GFP_ZERO`:
a dirty order-4 block is released while its buddy is held (so it
cannot merge and is the next block handed out), taken again without
the flag (the bytes are still there) and with it (zero); an order-6
block and one page with the flag come back zeroed.

**`53e93b9bb`: a `FileBuffer` chunk is asked for zeroed.** The heap
fallback was zeroed already. The `gap zeros` test fills a chunk
through a buffer, drops it, and reads the gap of the next one, three
rounds.

**`90b40290a`: the inheritance moves to the leaf loop on riscv64**
(`arch/unsafe.rs`), where the other two architectures have it.

**`ed6c04f92`: the aarch64 ledger counts each frame once.** `stamp()`
is the only raise, and `live_count()` reports the stamps that were not
returned, as the x86_64 and riscv64 ledgers count their bitmaps.

**`ba4b06a43`: the copy releases the tree it built.**
`copy_page_table_cow` hands the root back through a `partial`
argument; the caller releases it (`mm_struct::release_partial_fork_tree`)
with the walk a child's exit runs. The caller holds no lock at that
point: x86_64 takes its per-leaf sections inside the walk; on riscv64
and aarch64 the walk runs under the parent's PTE section and the VMA
read guard, and the release runs after both are gone, since the
teardown takes PTE sections of its own and may schedule. The parent
keeps the pages the copy had downgraded to read-only + COW; they are
the parent's own again and the next write takes the COW fault that
reuses them.

**`49bc9f466`, `6983f56d7`: the two commits of the irqstack lane**
(`edf19f951`, `ea75f2347` there). The merge rule of mapping records
asks for offset continuity for every type that has a backing object,
as `can_vma_merge_after` and `_before` do, so two attachments of one
segment stay two records; `shmdt` removes the records of its own
attachment as `ksys_shmdt` walks them; an attach that names no address
is placed and inserted under one write hold (`add_vma_placed`), as
`do_shmat` holds `mmap_write_lock` across `get_unmapped_area` and
`mmap_region`.

## Verification

Unit suites, the image on tmpfs: x86_64 3242 of 3242, riscv64 3357 of
3357. On aarch64 the four new groups pass (`fork copy failure`,
`__GFP_ZERO`, `gap zeros`, `shm attach pair`); the suite there stops
at `ext4 extent tree walk` with a kernel fault and reports three
`bpf: kprobe` assertions, on main's tree as well (group 244 there,
247 here): older than this round and not in the routine gates.

The new tests against the kernel before each fix, on x86_64:

| Test | Kernel before the fix | With the fix |
| --- | --- | --- |
| `fork copy failure` | FAIL: ledger 146 before, 276 after the failed fork | PASS |
| `__GFP_ZERO` | FAIL: `same_block=true kept=true zero=false` | PASS |
| `gap zeros` | FAIL, 3 rounds of 3 | PASS |
| `fork copy failure` on riscv64, before the leaf-loop commit | FAIL: `failed=false` | PASS |

The LTP list of 1795 tests on the final image (scan r26, debug kernel),
against r25 on main `27d69d8eb`: PASS 1102 against 1101, FAIL 182
against 183, CRASH 26 against 27, TIMEOUT 4 against 3, TCONF 448,
EXECFAIL 28, WARN 4, POISON 1. No test is reported worse; no kernel
panic, no boot lost (19 boots, one banner each), no journal abort.

| Test | r25 | r26 | Reading |
| --- | --- | --- | --- |
| `shmt08` | FAIL | PASS | two attachments of one segment are two records |
| `shm_test` | CRASH | TIMEOUT | runs to the wall clock of 30 s with no fault: 0 `segfault` lines against 3 |

`shm_test` is an endurance test (30 threads, 1000 rounds each); its
class is the wall clock from here on.

## Gates

All on the image of `b6db243a1`. The seventh commit changes aarch64
code only: the x86_64 image built at `6983f56d7` differs from the one
measured in its banner alone (the commit id and the build time; 30
bytes of the debug image, 13 of the release image). The kernel before
is main `27d69d8eb`, whose kernel is the one built at `a0c8b2ebc`.

| Check | Result |
| --- | --- |
| Builds | x86_64 release, x86_64 debug, riscv64, aarch64: rc 0; each of the seven commits builds on its own |
| Unit suites | x86_64 3242 of 3242, twice; riscv64 3357 of 3357, twice (the image on tmpfs: 0 stall lines, 0 journal aborts) |
| Boot regression of `make ci` | x86_64 with KVM and riscv64 with TCG: PASS |
| Stress phase of `make ci` | fsfuzz window of 240 s, no panic (PASS) |
| LTP sample of `make ci` | PASS, 10 rows, no failure |
| LTP, the full list of 1795 tests, debug kernel (r26) | PASS 1102 against 1101 on main; no test reported worse; no kernel panic, no boot lost |
| Tier 1, release kernel | 24 of 26 rows in band in the isolated rerun: boot clean, census TERM 5 and REFUSED 0, tick 100 per second on both CPUs, idle share 97.9 (floor 91.3), context switches 2939 per second, reclaim 0, free memory 1600 MB (floor 1441); null 62 ns, read 398 ns, write 68 ns, nanosleep of 1 ms p99 1.074 ms. Out of band: the syscall-rate row (4464 against 7067 ± 1413, 42,587 records dropped by the trace ring), the tool defect of the report of 2026-12-12, on every kernel; and clock_gettime, 111 in the chain and 109 in the rerun against 85.5 ± 17.1 (below) |
| Tier 2, pbench | every row within ± 20 percent of main, two boards each, interleaved (below) |

Tier 2 in µs, medians; the tool's own anchors are the round-7 re-bank
and read seven rows FAIL on the fast side, as in the reports before.

| Row | Main, two boards | This round, two boards | Mean |
| --- | --- | --- | --- |
| fork + exec | 84.7, 84.0 | 84.1, 84.0 | − 0.4 % |
| fork + exit | 46.2, 46.3 | 46.3, 46.3 | + 0.2 % |
| COW fault | 0.631, 0.661 | 0.641, 0.631 | − 1.5 % |
| anonymous fault | 0.010, 0.010 | 0.010, 0.010 | 0 |
| null call | 0.050, 0.050 | 0.050, 0.050 | 0 |
| clock_gettime | 0.070, 0.070 | 0.070, 0.070 | 0 |
| context switch | 0.230, 0.230 | 0.230, 0.230 | 0 |
| stat | 0.371, 0.381 | 0.371, 0.371 | − 1.3 % |
| open + close | 0.701, 0.711 | 0.701, 0.701 | − 0.7 % |
| open + cached read + close | 1.022, 0.962 | 0.962, 1.022 | 0 |
| getdents | 35.7, 36.0 | 35.7, 35.5 | − 0.7 % |
| append | 0.902, 0.902 | 0.902, 0.902 | 0 |
| mkdir + rmdir | 50.9, 71.7 | 56.2, 69.6 | + 2.7 % |
| unlink | 13.9, 24.0 | 13.7, 15.1 | − 24.1 % |
| write + fsync | 6012, 6293 | 5793, 5700 | − 6.6 % |
| sleep of 1 ms | 4.473, 4.497 | 4.497, 4.497 | + 0.3 % |

**The clock_gettime row of Tier 1 is out of band on main's kernel
too.** It read 77 to 91 ns in twelve runs from 2026-12-12 to 00:17 on
2026-12-14, 86 on the kernel before this round among them. Since 02:46
on 2026-12-14 it reads 107 to 123. Release kernels built from the two
source trees in the same hour, the standard tool, interleaved:

| Run | Main `27d69d8eb` | This round `b6db243a1` |
| --- | --- | --- |
| clock_gettime, ns | 123, 107 | 109, 114 |
| null call, ns | 58, 62 | 61, 66 |
| read, ns | 421, 387 | 378, 377 |
| write, ns | 66, 68 | 68, 68 |

And the binary that read 88 ns at 21:50 on 2026-12-13 (the release
kernel of `f74f198c4`, still in the ltp-fixes worktree) reads 116 at
05:51. The kernel is not what moved: the same bytes read 88 and 116.
The other rows did not move with it, and neither did pbench's
(clock_gettime through the vDSO reads 0.070 µs as it did yesterday).
The cause is not found. Checked and unchanged: the host's frequency
policy (`amd-pstate-epp`, `balance_performance`, since boot), the
memory of the guest (backed by huge pages), the images, the probe and
the tool. Two census rows (`idle_pct`, `fork_per_s`) failed once on
each side of the four runs: boot-to-boot noise, equal on both.

The eleven rows of P5 (pipes and sockets) read 0.230 to 0.541 µs and
differ by at most 3 percent. The rows this round touches are the fork
rows, the fault rows (the allocator's flag test) and the file rows
(the chunk); the largest difference among them is the 24 percent on
the fast side of `unlink`, where one board of main read 24.0 against
13.9.

## What is still open

- Three tests reported TIMEOUT are slow by their own code or by the
  list, not hung: `ht_affinity` sleeps 34 s (ten `sleep(1)` per CPU in
  two loops, on two CPUs), `shmat1` is an endurance test of 24 hours
  by default (1000 iterations with `usleep(1)`), and `fanotify13`
  formats a loop device in a boot where an earlier test left one
  attached, in a clean boot it stops at 0.7 s. The scan runner's 30 s
  wall clock is the limit they meet; it needs a per-test value.
- A write to a loop device node (`loop_file_write`) reads every 4 KiB
  block and writes it back synchronously; the reference buffers block
  device writes. It is the slow part of every `mke2fs` on a loop
  device in the list. Not measured yet.
- **Tier 1's clock_gettime row reads 107 to 123 ns since 02:46 on
  2026-12-14, against 77 to 91 before, on the same kernel binary**
  (section "Gates"). It is the gate's baseline that no longer holds;
  the cause is to be found before the row can be re-anchored.
- `proc01` stops the boot it runs in (no output for 240 s; the scan
  parks it as POISON in every scan, r25 and r26 included). Not looked
  into yet; it is the one test of the list that hangs.
- `ext4` keeps a registry of 8 live instances for the writeback
  resolver; with more mounted, the ninth and later are refused by the
  resolver. The scans print `ext4: instance registry full (8 slots)`
  in boots where earlier tests left loop filesystems mounted.
- The other entries that are not present are still not inherited (a
  migration entry); there is no swap cache; `VmSwap` reports 0.
- On aarch64 the unit suite stops with a kernel fault at `ext4 extent
  tree walk` and has three `bpf: kprobe` assertions failing, on main's
  tree too. The gate builds aarch64 and does not run its suite.
- The rest of the irqstack lane's branch `boot-walk` (24 more commits)
  is not on main.
