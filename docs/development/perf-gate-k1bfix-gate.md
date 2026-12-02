# perf-gate round: k1bfix-gate (2026-12-02, x86/KVM, bzImage @ 531fefb8c+)

Tier 2 (pbench, anchor = SP-7 KVM debug-class re-bank, round-7 kernel):

- p1_clock 0.381 (0.371) PASS; p1_null 0.290 (0.300) PASS
- p6_mkdrmdir / p6_unlink PASS
- **p2_ctxsw 1.818 → rerun 1.758 (anchor 1.242, +42%) — REPRODUCED
  regression signal.** Two runs stable. Bisect candidates, in order:
  1. resume-hunt identity pairing (51cf2373f, parallel lane, same
     window): publish_cpu_identity now writes BOTH slots paired — an
     extra store on the pick/identity path on every switch.
  2. wake-path PF_EXITING screen (34539e4e2): one branch + one
     Relaxed load per wake (expected sub-ns; unlikely alone).
  3. relink sweep aging table (40a635ff0): 1 Hz cold path (unlikely).
  Bisect plan: pbench p2 on three points — pre-session main,
  K1b-fixes-only, resume-hunt-only — same accel both sides.
- p6_append 3.9-4.1 (5.189, FASTER ~22%) and p6_write_fsync 6.3-7.0ms
  (8.442, FASTER ~17-25%): improvement-direction outliers — the K2
  jbd2 sleeping-drain (db139c996) + the same-size setattr early-out
  are the expected producers; anchor refresh candidate at the next
  re-bank. Not regressions.

Tier 1: this round's boot used the non-syscost bzImage (census
instruments unarmed — SKIP class "needs syscost=1 boot"); a syscost=1
build is required for the census legs. No verdict taken this round.

Logs: /tmp/perf-gate/pa-k1bfix-gate-serial.log,
work/pbench-k1bfix-gate-pb-serial.log, work/pbench-k1bfix-gate-r2*
