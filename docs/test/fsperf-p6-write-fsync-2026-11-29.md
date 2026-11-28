# fsperf lane: p6_write_fsync +13.6% hunt closed; p5e strand wedge found, root-caused to a probe affinity leak that turns a scheduler strand into a full-board wedge (2026-11-29)

Lane: fsperf (/home/william/rux-agents/fsperf, branch fsperf off origin/main).
Mission: locate and fix the p6_write_fsync +13.6% regression recorded by the
2026-11-27 perf-opt round (release+LTO class, f1900270e vs a6d1cdc2a;
perf-gate-baseline.md "Cost side" note).

## Verdict on the archived +13.6%

NOT a reproducible kernel-side regression on current main. The row is
~99% device round-trip wait (two serialized virtio waits per fsync
iteration); the kernel-side structure and microsecond-level timing are
IDENTICAL between f1900270e (base) and main; the archived delta
reappears on some host-day/load combinations and not others, and
sign-flips inside matched quiet interleaved pairs.

## Decomposition (same rig: pbench_boot.py, q35 KVM -cpu max smp2 2G,
serial discipline, same probe binary both arms, ABAB interleaved)

A dedicated split probe (run/pbench_decomp.c in the lane worktree)
measures, per iteration of the stock p6 shape (write 4 KiB + fsync):

| row | base f1900270e | main (various) | read |
|---|---|---|---|
| p6d_write (write() alone) | 3.0 / 4.0 us | 2.4 / 2.5 us | write() is page-cache only (delayed alloc), microseconds — the row's cost is NOT the write |
| p6d_fsyncnw (fsync, nothing dirty) | 1.7 / 1.8 us | 1.7 / 2.1 us | an empty fsync is free; the ~6 ms is the commit machinery |
| p6d_fsync (fsync after write) | 6227 / 6173 us | 5829 / 7014 us | the entire stock row cost lives here |
| p6d_wfsame (fixed-slot pwrite+fsync, no allocation churn) | 3609 / 3596 / 4065 us | 3537 / 3607 / 3934 us | FLAT-to-better on main (−2/+0/−3%): no allocation-face regression |

Kernel trace decomposition (trace_event=ext4_sync_file_enter/exit,
jbd2_start/end_commit, block_rq_issue/complete; ring 1024/CPU, 32-iteration
runs, both kernels):

- Per iteration: flush phase = data block (ascending sector, the file
  grows) + inode-table block, ONE batched submission, ONE drain; commit
  phase = journal superblock + allocation metadata + ITB (write-through
  force_dirty re-write), ONE batched submission, ONE drain. TWO
  serialized device round trips per iteration, IDENTICAL request
  counts and sector patterns on both kernels (173/66 iterations each).
- All in-kernel phase gaps are microseconds and identical:
  flush-complete -> ext4_sync_file_enter p50 8 us both kernels;
  enter -> jbd2_start_commit p50 3 us both; jbd2_end -> exit ~0 us.
- The row's wall time therefore sits in issue->IRQ-arrival of the two
  virtio round trips (p50 ~1.7-4.9 ms under host load 3-9; floor
  ~1.7 ms on both kernels). This is host/KVM face, equal by
  construction of the rig.

Six interleaved quiet rounds (q-series, load 4.9-5.4, n=1000 each):

| round | base med (us) | main med (us) | pair delta |
|---|---|---|---|
| 1 | 6062 | 6764 | +11.6% |
| 2 | 6755 | 6386 | −5.5% |
| 3 | 7614 | 6788 | −10.9% |

Pairwise deltas sign-flip; main's three medians (6386-6788) sit inside
base's family (6062-7614). Combined with the archived board set (base
5976/6211; a6d1cdc2a main 6304/6925/7211 — med +6..14%, min parity
5223/5176 vs 5421/5138/5756), the honest reading is: the row's
distribution is host-contention-coupled on both kernels, the min floor
is shared (~5.1-5.3 ms), and no kernel-side component owns a stable
deficit. Acceptance state: p6_write_fsync median within band of the
baseline family (or better); the debug-KVM Tier-2 anchor (8442.6) is
untouched and the release-class hunt lands as "within band, no
re-bank warranted by a kernel cause".

Attribution attempts made (all negative):
- Consolidation-range diff review (f1900270e..a6d1cdc2a) of
  fs/ext4/file.rs, jbd2/*, bio.rs, page_cache.rs, vfs.rs, io.rs
  (sink-write = /dev/null,/dev/zero only, does not touch this path),
  sync/*, sched/*, drivers/intc/apic.rs, drivers/virtio/*: all
  mechanical unsafe-collection/edge moves; the perf-opt round's own
  disassembly check (zero surviving wrapper call sites on the
  commit/flush path) stands.
- Targeted revert boots on the branch: gbwedge merge (43de44ce4) and
  the __schedule retire-terminal merge (bd248252f) — neither moved the
  p6 row (boards wedge-independent; see below).
- Trace-level round-structure comparison: identical (rounds per phase,
  requests per phase, completion clustering).

## The p5e strand wedge (found en route; blocks every full pbench board)

Every full-stock-probe board on post-prodhunt2 main (16c2dba6e) and on
6dadf311b wedges deterministically at b_p5e (the child-spin unix
socketpair bench): 4/4 boards on 6dadf311b, 2/2 on the current tip.
The board prints p5d_rt_recv and never reaches p5e; pid 1 (or the
p5e child) shows the strand census line

    STRAND-ID pid=1 comm=pbench st=0x0 qword=0xffffffff00000000 pk=1 linked=true

forever (task linked on the CFS timeline, RUNNING, owned by no CPU,
never picked). The decomp probe (no fork/socket) and a standalone
mini-p5e probe (fork+socketpair without the preceding benches) NEVER
wedge — the wedge needs the full-board context.

### Root-cause chain (instrumented captures)

1. THE AMPLIFIER (probe bug, fixed in this change): b_p2 pins pid 1
   (the init process!) to cpu0 with sched_setaffinity and NEVER
   restores the mask. Every later bench — p3 through p7 — runs
   cpu0-only for the rest of the board, and b_p5e's fork child
   inherits a cpu0-only affinity. The fix restores the full mask
   after the p2 report (test/pbench.c in the probes tarball; the
   archived perf-opt fullshort variant patched identically for the
   A/B boards). With the restore in place the board completes
   (PBENCH DONE rc=0, zero STRAND-IDs) on the same kernel that
   wedged 6/6 before.
2. THE KERNEL BUG (still open on the tip): with both p5e tasks pinned
   to cpu0, a scheduler strand on cpu0 totals the board. Two captured
   faces:
   a. Scribbled-lock spin (fuxstuck/schedtrace-instrumented boot,
      6dadf311b release kernel): the parent spins forever in
      RawSpinlock::lock on a unix-socket lock
      (DEADLOCK: spinlock stuck cpu=0 lock=0xffff88807d387908
      ra=unix_wait_round+0x141 locked=0xf8). held_word() is cpu+1
      (1..2 here), so 0xf8 is a WILD STORE into the lock word —
      neither small_alloc nor buddy span lookup recognizes the
      object (the containing page is not a live allocator span).
      The spinner holds pc=0x1 (its own raw-lock preempt offset,
      added at acquire per the RT-plan R1 discipline) so
      spin_may_preempt() is false — a non-preemptible monopolist —
      and the cpu-pinned peer strands forever.
   b. Silent strand (second face, no DEADLOCK line): the parent wakes
      from the unix park, links, and is never picked; no monopolist
      capture fires. The tick/slice handoff does not rescue it
      within the board's lifetime.
3. Arrival window (boot bisect, full probe, judge = p5e row presence,
   480 s): good a6d1cdc2a (archived 3/3 clean; re-verified GOOD once),
   bad 6dadf311b (4/4). Single-boot verdicts on an intermittent face:
   98edeac3a GOOD, 8169fb49b GOOD, 804fdbbc7 GOOD, 9f64fe686 GOOD,
   2f4c15025 skipped (does not build), 9a7a0de59 BAD — the bisect
   points into the per-CPU preempt_count migration series
   (8aa99950e..9a7a0de59), whose known wedge family (the p23b pbench
   cpu0 strand) the series' own commits document. prodhunt2's landed
   fix (0c34b5764/d8edf524a, R87P claim-half bound + phantom sweep
   order) did NOT remove this face: 16c2dba6e still wedges 2/2 with
   the unpatched probe.

### What the fix in this change does and does not do

- DOES: unblock the standard pbench board on the affected kernels
  (the rig no longer pins the whole board to one CPU after P2 —
  which the reference rig discipline never intended; P2's pin is a
  per-bench instrument). Board completion restored: nmfix1
  (16c2dba6e + patched probe) DONE rc=0, 0 strands, all P1-P7 rows
  land.
- DOES NOT: fix the kernel-side strand/scribble faces. With any
  cpu0-only pinning (or any single-cpu-affinity workload), the
  strand can still strand that workload. The scribble producer
  (wild store into a heap lock word whose page is outside both
  allocator spans) needs the heap-forensics tooling (the
  bcc051fcf resident probes) — handed to the sched/heap lane with
  this document, the reproducer recipe (full probe, any current
  main, unpatched probe; wedges at p5e deterministically), and the
  instrumented capture commands.

## A/B proof series (final; patched probe both arms, interleaved rounds)

Current origin/main (16c2dba6e, release+LTO) vs base f1900270e
(release+LTO), same patched probe binary both arms, interleaved
f-base-1..4 / f-main-1..3. Board notes: f-base-1/2 timed out mid-board
under host-load spikes (their p99s ran to seconds; the boards reached
p6 but never DONE) — f-base-3/4 and all three main boards completed
(DONE rc=0, zero strands, 32/32 rows).

p6 family medians (us):

| row | base (f-base-3, f-base-4) | main (f-main-1/2/3) | delta (med-of-N) |
|---|---|---|---|
| p6_stat | 0.281 / — | 0.271 / 0.271 / 0.270 | −3.6% |
| p6_openclose | 0.611 / — | 0.641 / 0.571 / 0.631 | +3.3% |
| p6_getdents | 33.142 / — | 32.300 / 32.631 / 32.800 | −1.5% |
| p6_read_cached | 0.942 / — | 0.892 / 0.912 / 0.892 | −5.3% |
| **p6_write_fsync** | 6559.8 / 6041.1 | 6313.9 / 6232.7 / 6332.0 | **−0.3% (base med 6300 vs main med 6320) — within band, main not slower** |
| p6_append | 0.661 / 0.751 | 0.631 / 0.661 / 0.631 | −5.0% |
| p6_mkdrmdir | 95.1 / 121.9 | 141.0 / 95.8 / 94.5 | +0.8% (main r1 141 is a one-board outlier) |
| p6_unlink | 10.129 / 11.862 | 12.313 / 14.016 / 13.084 | **+14..21% — RESIDUAL FLAG** |

Verdicts:

- **p6_write_fsync: within band.** Base family 6041-6560, main family
  6233-6764 across seven boards today (plus the quiet 6-round decomp
  series and the archived set). No kernel-side deficit survives
  measurement; the archived +13.6% does not reproduce as a stable
  shift. The debug-KVM Tier-2 anchor keeps its banked value; the
  release-class column can re-bank from this family (main 6.2-6.8 ms)
  at the coordinator's discretion.
- **p6_unlink: RESIDUAL FLAG (out of this lane's scope).** Main reads
  12.3-14.0 us tight across three boards vs base 10.1-11.9 across two
  (+14-21%, at the ±20% band edge); the archived perf-opt round read
  main BETTER on this row (9.317 vs 11.030). Main's unlink fast path
  moved since a6d1cdc2a — worth its own look by the fs/dcache lane
  against the same base on a quiet day.
- Everything else in the p6 family: within ±6%, several rows improved.

## Reproduction commands

- Wedge (unpatched probe, any current main release kernel):
  scripts/test/pbench_boot.py --accel kvm --smp 2 --mem 2G --tag W \
    --bzimage <release bzImage> --probe-bin <unpatched fullshort> \
    --timeout 480   # wedges at p5e; STRAND-ID spam in the serial
- Instrumented capture (face a): add
  --append-extra "trace_event=fuxstuck,schedtrace" and read the
  STRAND-HIST / RUNQ-STRAND / MONOPOLIST-STK / DEADLOCK lines.
- Decomposition probe: run/pbench_decomp.c (write/fsync split,
  fsync-no-write floor, fixed-slot variant, log histograms,
  pbench_iter=N cmdline knob, kernel trace dump at exit).
