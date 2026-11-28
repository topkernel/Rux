# scribble-hunt: the p5e wedge closed — tick accounting restored, park diagnostic defanged (2026-11-29)

Lane: scribble-hunt (/home/william/rux-agents/scribble-hunt, branch
scribble-hunt off origin/main 7133b0a53). Mission: the fsperf hand-off —
a "wild store into a freed heap lock" (DEADLOCK locked=0xf8) plus a
silent CFS strand, both on the pbench stock board at p5e, first-bad in
the per-CPU preempt_count migration series.

## Verdict: two producers, neither is a freed-object UAF

Both faces reproduce on tip with the stock probe (the b_p2 affinity
amplifier pins pid 1 to cpu0; p5e/p5f inherit the mask). Neither
involves freed heap memory:

### Face a — the DEADLOCK/locked=0xf8 face is instrumentation

`DEADLOCK: spinlock stuck cpu=0 lock=0xffff88807d61c908
ra=unix_wait_round+0x121 locked=0xf8` — captured on our own build (w2,
trace_event=fuxstuck,schedtrace) at the same page offset (0x908) and
same word value as fsperf's capture. Disassembly of our release ELF:
unix_wait_round+0x121 is the return address of the
`RawSpinlock::lock` call inside the schedtrace WQ-PARK diagnostic
block, which derived the owning socket as
`queue - offset_of!(UnixSocket, wait_queue)` (0x1d0) and then took
`q.recv_queue.lock()` through the derived pointer. The p5e parent
parks on the TARGET's peer_wait (offset 0x208), so the derivation
pointed 0x38 bytes past the object start and the "lock" it acquired
was `obj + 0xf8` = `&RecvQueue.charge` — the queued-bytes counter.
locked=0xf8 = 248 bytes pending (three queued records), never a lock
word; the diagnostic spun forever on a non-lock integer while holding
its own PREEMPT_OFFSET (the pc=0x1 non-preemptible monopolist), and
the cpu0-pinned peer stranded behind it. On an empty queue the same
code ACQUIRES the fake lock and writes held_word/0 into the charge —
a genuine wild store into a live kernel object. The "no live allocator
span" provenance read in the fsperf report was consistent with this:
the page holds the live socket object, not a lock object.

Fix: the print names the queue address and the lock-free waiter hint
(`WaitQueueHead::waiter_count_hint`); no derived deref, no data-path
lock from a diagnostic.

### Face b — the silent strand is the deleted tick accounting

The uninstrumented wedge (w1, and fsperf's repro-main r1-r3): after
p5d_rt_recv, pid 1 links RUNNING and is never picked; the p5e child
 monopolizes cpu0 with need_resched stuck at 0 (fuxstuck census, w3:
`MONOPOLIST ... pc=0x1..0x101 nrs=0`, rip advancing through
read_file_core/trap_handler, `RUNQ-STRAND tid=1 ... skips=176M..700M`
all why=3 from cpu1's affinity refusals). The deciding census fields:
the incumbent's `act=0ms` forever (sum_exec_runtime -
prev_sum_exec_runtime never moves), the victim's vr/ts frozen at
pick-time values, ticks arriving (fresh Kjif stamps) but never arming
preemption.

Root cause: 385eddfab ("remove the per-task preempt_count field and
its remediation machinery", -2.2k lines) deleted a contiguous tail
region of scheduler_tick that is NOT keyed on the per-task count —
the tick-side accounting engine: CFS update_curr + the
check_preempt_tick slice test (delta_exec > slice ->
set_need_resched), RR slice rotation, Deadline CBS throttle, RT
bandwidth tick (rt_bandwidth_tick had ZERO callers left), the cgroup
v2 cpu tick, RLIMIT_CPU/ITIMER_VIRTUAL/ITIMER_PROF/POSIX
CLOCK_PROCESS_CPUTIME_ID delivery, and the freed-slot TICK-GHOST
lane. Content pins first-bad: 8aa99950e (the migration itself) still
carries the block; 385eddfab deletes it; the two commits between it
and the series tail do not build (fsperf's bisect could only verdict
the tail, 9a7a0de59, BAD). The sweep's own final rig and the unit
suite are wake-driven and never exercised a busy incumbent vs a
runnable-but-never-woken peer — the exact p5f/p5e shape.

Fix: the region restored verbatim from 385eddfab^ (compiles against
the current edges unchanged; the solo-task nr_running guard and every
history comment ride along).

### Census honesty (rode along)

After the fix every board completed but printed 1-2 STRAND-ID rows for
the p5f child. Dissection (s6): the "victim" logged WQ-PARK #2400 at a
13 ms park cadence inside the window it was named frozen in, no cpu0
refusals (all PICK-SKIP-ALL rows are cpu1 why=3 affinity), and p5f
wall time has no correlation with the print count (39.6 s at 2 prints
vs 51.2 s at 0). The 1 Hz scan's not-traced arm used ago = u64::MAX >
200, which passes unconditionally for any task the 32-slot pick-trace
side table never recorded — every late-boot task. The arm now requires
the exec clock to be frozen across sweeps (the RUNQ-STRAND freeze
test).

## Acceptance (same rig as the fsperf wedged runs)

Stock probe (amplifier present = the wedge-inducing shape), q35 KVM
smp2/2G, scripts/test/pbench_boot.py, timeout 420-600 s:

- Pre-fix tip: w1 wedged 1/1 uninstrumented (rc=3, STRAND-ID spam);
  w2 carried the charge-lock DEADLOCK face under schedtrace.
- Post-fix: f1..f6 6/6 DONE rc=0 (transient census artifact present),
  then after the census gate: g1-g5 (uninstrumented) 5/5 and
  gi1-gi3 (fuxstuck+schedtrace) 3/3 — DONE rc=0, zero STRAND-ID,
  zero DEADLOCK, p5e + p5f rows land on every board.

Board medians vs the fsperf main family (same rig, ±20% band):
p1_null 0.050 (=), p2_ctxsw 0.130-0.135 (=), p4_fork_exit 30.8-31.2
(=), p5d_rt_recv 0.421 (=), p6_stat 0.271-0.291 (=),
p6_write_fsync med-of-N 6096 (6233-6764 family, -3.5%), p6_unlink
8.7-13.8 (12.3-14.0 family, improved), p6_mkdrmdir 82.6-121.4 (94.5-141
family, =). p5e_stream_send 0.210 — the row the wedge never let land.

## Gates (final tree 2c9761181 + ledger)

- PLATFORM=x86_64 make build (release) rc=0
- rm build/.config && make build (riscv64) rc=0
- PLATFORM=aarch64 make build rc=0
- make test riscv64: suite green, zero failures (private rootfs
  run/rootfs-own.img)
- scripts/gate_unsafe_mainline.py rc=0
- 8/8 acceptance boards above

Commits on scribble-hunt: d80ea2cf9 (restoration + diagnostic fix),
2c9761181 (census gate), plus the ledger/report entries.
