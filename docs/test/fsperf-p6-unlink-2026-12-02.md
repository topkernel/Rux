# fsperf residual flag closure: p6_unlink not reproducible on current main — med-of-8 +4.4% (in band), every unlink-path component at-or-better than base (2026-12-02)

Lane: fs-unlink (/home/william/rux-agents/fs-unlink, branch fs-unlink;
the A/B main arm is origin/main 96dbf9936 as fetched at lane start,
branch fast-forwarded to 89b3eba7c before landing this record — the
range between contains no unlink-path changes: epoll repr fixes, docs,
ksyms regen; base arm f1900270e at
/home/william/rux-agents/fs-unlink-base). Closes the p6_unlink RESIDUAL FLAG
recorded by docs/test/fsperf-p6-write-fsync-2026-11-29.md ("main 12.3-14.0 us
tight vs base 10.1-11.9, +14-21%").

## Verdict

NOT a reproducible kernel-side regression on current main. Eight
interleaved quiet-ish A/B rounds (same patched-probe binary both arms,
q35 KVM -cpu max smp2 2G, serial discipline): base med-of-8 9.327 us,
main med-of-8 9.733 us, **+4.4% — inside the ±20% band**, pairwise
deltas sign-flipping (−4.4% .. +25.8% with one outlier). The flag's
+14-21% does not reappear. It also did not appear on the previous
session's pre-htree boards (888da87d7, 2026-11-29: main 9.2-10.3 us),
so the flag was already gone before the htree write side landed; the
intervening range (16c2dba6e..888da87d7) is mechanical refactoring
(unsafe repatriation, debug/bpf tooling) with no unlink-path content —
consistent with the flag day itself being the variable (the fsperf doc
records that day's boards timing out under host-load spikes and its
quiet-series sign-flipping ±11%).

## Measurement (current main 96dbf9936 vs base f1900270e, release+LTO)

p6_unlink medians per interleaved round (us; same rig, same probe):

| round | base | main | pair delta | host load |
|---|---|---|---|---|
| 1 | 10.059 | 10.590 | +5.3% | 11-12 (30 foreign QEMUs) |
| 2 | 8.917 | 8.886 | −0.3% | 3-4 |
| 3 | 9.508 | 9.407 | −1.1% | 3-5 |
| 4 | 9.297 | 9.668 | +4.0% | 4-5 |
| 5 | 9.057 | 9.728 | +7.4% | 5-6 |
| 6 | 9.227 | 11.612 | +25.8% | 4-5 |
| 7 | 9.357 | 10.059 | +7.5% | 5 |
| 8 | 10.185 | 9.738 | −4.4% | 5 |

All 12+4 boots rc=0 (PBENCH DONE). Round 6's main outlier is
row-specific, not board turbulence (that board's p6_write_fsync
5843.7 and p6_getdents 32.35 are the best of main's family).

p6 neighbors, med-of-6 across rounds 1-6 (us):

| row | base | main | delta |
|---|---|---|---|
| p6_stat | 0.281 | 0.271 | −3.6% |
| p6_openclose | 0.631 | 0.651 | +3.2% |
| p6_getdents | 33.62 | 33.64 | +0.1% |
| p6_read_cached | 1.017 | 0.932 | −8.4% |
| p6_write_fsync | 6194.5 | 6266.8 | +1.2% |
| p6_append | 0.661 | 0.676 | +2.3% |
| p6_mkdrmdir | 101.00 | 44.58 | **−55.9%** |
| p6_unlink | 9.262 | 9.698 | +4.7% |

The htree write side's deliberate create-side win is intact
(mkdrmdir −56%: mkdir+rmdir now run on dx-indexed directories);
no neighbor regressed beyond noise.

## Decomposition (probe-side rows, one quiet boot per arm, run/udecomp.c)

The stock p6 unlink window splits as follows (medians, us):

| row | base | main | delta | read |
|---|---|---|---|---|
| u_neg (unlink nonexistent name) | 299.7 | 75.7 | −75% | negative resolution: dx descent probes ONE leaf (~250 compares) vs the linear arm's full 4-block scan (~1000) |
| u_stat (pure lookup of tree files) | 1.505 | 1.161 | −23% | htree read-side lookup faster |
| u_unlink (stock p6 shape) | 52.07 | 49.62 | −4.7% | whole path slightly better on main |
| u_churn (create+close+unlink same slot) | 41.62 | 20.98 | −50% | churn dominated by the scan costs the dx tree removes |

No unlink-path component is slower on main in isolation. The board's
+4.4% med-of-N residue is therefore not a lookup/delete-path deficit;
its face is the commit-coupled TAIL (main's unlink row carries larger
p99/avg outliers — e.g. r6: avg 605 vs base 303 us, r8: p99 17.5 ms
vs base 8.5 ms — from the
inline-commit points that land inside the measured window; the 510
revoke-record cap and the kjournald handover move those points vs
base). Medians are robust to those stalls; the gate metric is the
median.

## Why current main is not slower despite the htree delete path

Static component analysis of the unlink window, base vs current main:

- The layout DID change: the pbench tree is htree-indexed on main
  (debugfs: /test/pbench-tree Flags 0x81000 INDEX_FL, 28 KiB) vs
  linear on base (Flags 0x80000, 16 KiB). ext4_delete_entry now
  locates entries through dx_locate (dx_probe_write: root+leaf reads,
  half_md4 hash, bisect) where base walked the linear directory.
- The extra clones this adds (dx_probe_write re-reads the leaf that
  dx_locate then re-reads again; three 4 KiB Vec copies per delete
  vs base's one) are paid back with interest by the scan costs the
  dx tree removes: base's delete did TWO full-potential linear scans
  (ext4_unlink_inner's EISDIR pre-check find_dir_entry + the delete's
  own find_dir_entry; negative or tail-resident names scan the whole
  directory), while main's delete scans one hash-selected leaf.
- The journal coupling changed too (jbd2 lazy start, kjournald-shaped
  commit thread, the K2 sleeping drain — the drain only engages on
  concurrent handles, which the single-process bench never has), but
  the per-handle median path (lazy stop under the batch caps) is
  shape-identical to base.

## Candidate follow-up (not a regression; recorded for the tail)

The delete path still reads the leaf twice (dx_probe_write drops the
Vec, dx_locate re-reads it) — same face in ext4_dx_add_entry. Folding
the probe's leaf read into the return value would drop one 4 KiB
clone + extent walk per indexed insert/delete. Expected effect is
sub-microsecond (the measured A/B shows parity within noise without
it); worth doing only if the unlink avg/tail class needs shrinking.

## Reproduction

- A/B series: run/ab2.sh (rounds 1-6), run/ab3.sh (udecomp + rounds
  7-8); serial logs and extracted rows under run/ab2/ and run/ab3/.
- Decomposition probe: run/udecomp.c -> run/udecomp (musl-gcc
  -static -O2), driven by scripts/test/pbench_boot.py --probe-bin.
- Driver: `python3 scripts/test/pbench_boot.py --accel kvm --smp 2
  --mem 2G --tag T --bzimage <release bzImage> --probe-bin
  run/pbench_fullshort --timeout 900`.
