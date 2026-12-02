# F5 (P0, open): nondeterministic silent wedge on main HEAD — timer
# softirq never serviced (2026-12-02)

Second pbench rep on HEAD (88f0b5b49 tree, x86/KVM, post
resume-hunt + post f6a4084b5 PF_EXITING narrowing): the box wedged
before any PBENCH row — pid 1 parked at user pc 0x10005, cpu 0's
TIMER-SOFTIRQ-STALL climbing to 1,194,940 ms (~20 min, watchdog
print every 10 s, n=376), zero panics. First rep on the same kernel
completed normally (p2 1.503). One wedge in two boots.

Watchdog rip symbolized against the HEAD ELF: 
`core::iter::range::Range<usize>::spec_next` (log-crate formatting
path) — the snapshot location, not necessarily the culprit.

Family: same shape as F4 (the swept-fuzzer silent wedge) — stall
without panic on the current tree. F4 wedged a riscv64 TCG boot in
close_range; F5 wedges an x86 KVM pbench boot at startup. Both on
post-resume-hunt trees.

Repro: scripts/test/pbench_boot.py --bzimage
target/x86_64-unknown-none/debug/bzImage --accel kvm (1-in-2 boots).
Evidence: work/pbench-p2-head-narrow-r2-serial.log (keep).

Next: the wedge-fix lane method (measure main, bisect) — prime
suspects are the recent merges on the pick/wake path (resume-hunt
identity pairing 51cf2373f; f6a4084b5 wake-narrowing) and the timer
softirq delivery chain both wedges share (F4's kernel also showed
serial silence with timers dead).

## Update (2026-12-02, dualslot retest)

- Old tree (pre-dualslot bzImage, re-run): completed but with 1,175
  TIMER-SOFTIRQ-STALL prints (p2 1.618). The wedged rep had 376 and
  died. Dualslot tree: **0 stalls** — the timer-softirq stall activity
  tracks the dual-slot identity era and is gone with single-sourcing.
  F5's stall face is closed by dualslot-elim (1bb5ff9ff).
- NEW OPEN LEAD: p2_ctxsw on the dualslot kernel reads **2.550**
  (single rep; old tree 1.503–1.618; anchor 1.242) with a heavy tail
  (max 623 µs) — contradicting the dualslot-elim "perf parity every
  pbench row" claim for this row. p1_null 0.301 in band; p6
  append/fsync keep their improvement-direction readings. Rerun-once
  pending; if it reproduces, the parity claim and the switch-path
  cost of the identity re-pointing go back to the dualslot lane.
