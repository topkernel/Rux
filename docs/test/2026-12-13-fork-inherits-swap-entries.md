# A fork dropped every page that was in swap

Date: 2026-12-13. Lane: ltp-fixes, worktree `swapfork`, branch
`swap-fork`, two commits `bb66ad0c7` and `a0c8b2ebc` on `f74f198c4`.
Class: data loss. Found on the way, while attributing the tests that
follow `oom01` in a scan.

## Verdict

A child of a fork got zero pages where the parent had pages in swap.
The page-table copy of a fork skipped every entry that was not
present, on the three architectures; a swapped-out page is such an
entry. The parent kept its data; the child lost the content of every
page the parent had in swap, and so did everything forked from the
child.

Reproducer (`run/cgp/memhold3.c` of the ltp-fixes lane): a parent
fills 512 pages at a fixed address with a pattern and builds an
environment on the heap, waits 70 s, runs LTP `oom01` to swap its cold
pages out, and forks without touching anything itself:

| | Kernel before (`7ddc68a06`, main) | Kernel after (`a0c8b2ebc`) |
| --- | --- | --- |
| Pattern pages the child finds wrong, of 512 | 512 | 0 |
| Environment variables the child sees (the parent has 15) | 0 | 15 |
| The parent, after the fork | 0 wrong, 15 | 0 wrong, 15 |

In the LTP list the same defect shows as an empty environment. The
scan runner is pid 1 of the guest; `oom01` swaps its heap out; every
test it starts afterwards is a fork of it, and `execv` passes the
environment array it reads in the forked child. One boot on each
kernel, probes before and after `oom01`:

| Test | Before `oom01` | After `oom01`, kernel before | After `oom01`, kernel after |
| --- | --- | --- | --- |
| `envfork`, then `envprobe` (print the environment they were started with) | 8 variables | 0 | 8 |
| `ptrace06` (fourth in the list) | | FAIL: `execlp() failed` | PASS |

And in the full list `open12` (TCONF, `Couldn't find 'mkfs.ext2' in
$PATH`) and `openat02` (FAIL, `execlp() failed`) pass: they are the
15th and 19th test behind `oom01`.

## How it was found

After the populate loop of `mlock` was fixed (the report of the same
day), `oom01` passed, but `ptrace06` still failed when it ran behind
`oom01` in one boot (four runs of four) and passed when it did not
(two runs of two). The chain:

- `ptrace06` fails at `execlp() failed`: no `PATH`. A probe that prints
  its environment reads 8 variables before `oom01` and 0 after it, on
  the same kernel and through the same fork and `execv`.
- Not the exec: the probe before `oom01` goes through the same path.
- Not the swap-in of the strings: in the reproducer the parent's own
  environment and pattern are intact after the fork; only the child's
  copies are blank. A plain pattern buffer, with no environment and no
  exec, is wrong in 512 pages of 512.
- So it is the copy. `copy_page_table_cow`: `if !pte.is_valid() {
  continue; }`: every entry that is not present is left out of the
  child's page table, and a swap entry is not present by construction.
  The child's first access to the address finds no mapping and gets a
  zero page.

The same three lines were in the copy on aarch64 (`mm_ops.rs`) and
riscv64 (`arch/unsafe.rs`).

## The two commits

**`bb66ad0c7`: a slot carries one reference per page-table entry.** A
swap slot had a bitmap bit and no count: the first release cleared it,
whoever else still held the entry. Two cases depend on one entry naming
a slot from more than one page-table entry, and a fork that inherits
entries is one of them. The slot now counts as the reference's
`swap_map[]` does: the allocation carries the first reference,
`swap_duplicate()` takes one more, `swap_free_slot()` drops one and
releases the slot with the last. A swap-out counts one reference per
entry it replaced. In the unmap-first arm of the swap-out the partial
case (a mapping appeared between the mapcount check and the walk) did
no write while the entries it had replaced already pointed at the
slot; it writes now. The count is 32 bits: a page shared by any number
of processes takes that many references.

**`a0c8b2ebc`: the child inherits the swap entries of its parent.**
This is `copy_nonpresent_pte()` for a swap entry: the child's entry is
the parent's, and `swap_duplicate()` takes the reference for it. A
slot that carries no reference means the entry is stale; the fork
fails instead of installing it. The reference answers EIO for that
fork; here the failure of the page-table copy reaches the caller as
ENOMEM, the errno it reports for every failure of the copy.

## Verification

The reproducer on the kernel before, on the first build of the fix
(uncommitted, `7ddc68a06` plus the change) and on the final image:

| | Before | First build | Final (`a0c8b2ebc`) |
| --- | --- | --- | --- |
| Pattern pages the child finds wrong | 512 of 512 | 0 | 0 |
| Environment variables the child sees | 0 | 15 | 15 |

Unit suites: x86_64 3216 of 3216 (one test added, `swap slot
references`: the allocation's reference, four entries, the slot
released with the last reference, an extra release is a no-op, a stale
entry takes none, a page shared by a thousand processes); riscv64
3331 of 3331.

The full LTP list of 1795 tests on the final image (scan r25),
against r24 on main `f74f198c4`'s kernel: PASS 1101 against 1097, FAIL
183 against 186, CRASH 27 against 26, TIMEOUT 3 against 5, TCONF 448,
EXECFAIL 28, WARN 4. No kernel panic, no lost boot, no journal abort
in the 19 boots.

| Test | r24 | r25 | Alone, this kernel | Alone, kernel before | Reading |
| --- | --- | --- | --- | --- | --- |
| `open12` | TCONF | PASS | | | the environment is back behind `oom01` |
| `openat02` | FAIL | PASS | | | the environment is back behind `oom01` |
| `kmsg01` | TIMEOUT | FAIL | | | the class of r22 is FAIL |
| `renameat01` | FAIL | TCONF | | | the class of r22 is TCONF |
| `select02` | FAIL | PASS | | | a timing check that fails on either kernel |
| `send02` | FAIL | PASS | | | not reproduced alone in the previous round either |
| `shm_test` | TIMEOUT | CRASH | CRASH, TIMEOUT | CRASH, CRASH | the same defect on both kernels; the class depends on how the harness ends it |

## Gates

All on the final image (`a0c8b2ebc`). The kernel before it is main
`f74f198c4`, whose kernel is the one built at `7ddc68a06`.

| Check | Result |
| --- | --- |
| Builds | x86_64 release, x86_64 debug, riscv64, aarch64: rc 0 |
| Unit suites | x86_64 3216 of 3216; riscv64 3331 of 3331, twice |
| Boot regression of `make ci` | x86_64 with KVM and riscv64 with TCG: PASS |
| Stress phase of `make ci` | fsfuzz window of 240 s, no panic (PASS) |
| LTP sample of `make ci` | PASS, 10 rows in the tool's summary, no failure |
| LTP, the full list of 1795 tests, debug kernel (r25) | PASS 1101 against 1097 on main; no kernel panic, no boot lost |
| Tier 1, release kernel | 25 of 26 rows in band: boot clean, census TERM 6 and REFUSED 0, tick 100 per second on both CPUs, idle share 97.4 (floor 91.3), context switches 2898 per second, reclaim 0, free memory 1591 MB (floor 1441); null 67 ns, clock_gettime 86 ns, read 395 ns, write 69 ns, nanosleep of 1 ms p99 1.047 ms. The syscall-rate row (3949 against 7067 ± 1413, 37,442 records dropped by the trace ring) is the tool defect of the report of 2026-12-12 |
| Tier 2, pbench | every row within ± 20 percent of main, two boards each, interleaved (below) |

Tier 2 in µs, medians; the tool's own anchors are the round-7 re-bank
and read eight rows FAIL on the fast side, as in the report of the
cgroup round.

| Row | Main, two boards | This round, two boards | Mean |
| --- | --- | --- | --- |
| fork + exec | 85.8, 85.1 | 87.7, 85.9 | + 1.6 % |
| fork + exit | 46.7, 46.9 | 48.4, 46.5 | + 1.4 % |
| COW fault | 0.651, 0.651 | 0.671, 0.621 | − 0.8 % |
| null call | 0.060, 0.050 | 0.050, 0.060 | 0 |
| clock_gettime | 0.070, 0.070 | 0.070, 0.070 | 0 |
| context switch | 0.235, 0.235 | 0.235, 0.235 | 0 |
| stat | 0.381, 0.381 | 0.381, 0.381 | 0 |
| open + close | 0.781, 0.791 | 0.791, 0.711 | − 4.5 % |
| open + cached read + close | 1.112, 1.142 | 1.132, 1.042 | − 3.5 % |
| getdents | 36.1, 36.7 | 36.3, 36.2 | − 0.5 % |
| append | 0.761, 0.771 | 0.751, 0.902 | + 7.9 % |
| mkdir + rmdir | 44.8, 48.9 | 45.4, 57.4 | + 9.8 % |
| unlink | 11.5, 11.3 | 11.5, 13.8 | + 10.9 % |
| write + fsync | 5638, 6489 | 5804, 6422 | + 0.8 % |
| sleep of 1 ms | 3.611, 3.751 | 3.728, 4.473 | + 11.4 % |

The eleven rows of P5 (pipes and sockets) read 0.210 to 0.541 µs and
differ by at most 4 percent. The fork rows are the ones this round
touches. The rows on the slow side move with one board of four: the
second board of this kernel read append 0.902, mkdir + rmdir 57.4,
unlink 13.8 and sleep 4.473 where its first board read 0.751, 45.4,
11.5 and 3.728, as main's did.

**One unit run in the gate chain failed, and it is the host's disk.**
The riscv64 run of the chain ended in `jbd2: journal aborted (errno
-5)` and five filesystem tests behind it; one x86_64 run of the
evening before did the same with nine. What happens: a synchronous
block request waits for its completion past the 10 s deadline, is
failed with EIO (the block layer's timeout), and the journal aborts
and the filesystem turns read-only. Before the deadline the driver
prints a line per stalled request (`VW-POLLSTALL`). The image of the
unit suite is a file on the host's system disk, and the suite's
`fsync`-heavy tests wait on it. Counted, one run each:

| | Main | This kernel |
| --- | --- | --- |
| x86_64, four runs each, image on the host disk | 1 failed (277 lines in that run); the others 11, 82, 19 | 2 failed (265, 197); the others 19, 17 |
| riscv64, two runs each | 0 failed; 63, 22 lines | 0 failed; 146, 26 lines |
| x86_64, image on tmpfs | | 0 failed, 0 lines, 3216 of 3216 |

A fifth x86_64 run on main did not end in 413 s: at 64 s of guest time
the suite, which takes 3.6 s, was still going, with 453 lines. With
the image on tmpfs the stalls are gone: they are the host disk's
latency, and the kernel's timeout turns a long one into an error.

## What is still open

- **A page-table copy that fails leaves what it built.** Every
  failure inside `copy_page_table_cow` after the root was allocated
  (a page-table page that cannot be had; now also a stale swap entry)
  returns without releasing the child's partial tree: the references
  the copy took on the pages it had reached, the page-table pages, and
  the slot references. A fork that fails for want of memory under
  memory pressure makes the pressure worse. On main before this round;
  the next fix.
- The other entries that are not present are still not inherited: a
  migration entry of the compactor (the reference copies it and takes
  a page reference), a marker. Not checked whether the compactor
  leaves one in a user page table while a fork can run.
- There is no swap cache. A page that stays mapped somewhere and is
  swapped in from its entry becomes a second copy of the page.
- `/proc/<pid>/status` reports `VmSwap` as 0 and the page map does not
  report swap entries.
- **A block request that waits past its 10 s deadline fails with EIO
  and aborts the journal** (section "Gates"): the reference's shape
  (a timed-out request is failed, and the filesystem turns read-only
  on the error). It makes a unit run on this host depend on the host
  disk's latency: one in four on the system disk, none on tmpfs. The
  unit suite should run with its image on tmpfs here.
- The scan driver files a result by test name: a list with a name
  twice keeps the later result for both rows. The serial log is the
  record for such lists.
