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

## Unified conviction (2026-12-02, F4+F5+rerun = one wedge class)

All three silent wedges are the same deadlock, now captured live with
the deadlock watchdog on x86/KVM (pbench rerun, rows through
p4_fork_exit, hang before p5a_pipe):

```
DEADLOCK: spinlock stuck cpu=0 lock=0xffffffff81385cf8
          ra=RawSpinlock::lock+0x15  locked=0x01
lock symbol: rux::process::task::KSTACK_BLOCKS
RCU-GP-BOUND site=fdreap: no full quiescent round (cpu0 never reports)
```

cpu0 spins IRQs-off on the kernel-stack block lock; the grace period
fdreapd waits for can never quiesce (cpu0 can't report), so every
close/exit needing the fdreap grace stalls — the box dies silently.
Trigger on all three: heavy fork/exit churn (the fuzzer's per-round
fork children; pbench's p4_fork_exit right before the hang).

Prime suspects, in order: (1) the exit thread-stack-free path calling
synchronize_rcu_bounded_pollfirst("thread-stack-free") while any
KSTACK_BLOCKS-section lock is held (exit.rs:659 region); (2) the
slub_debug stack-poison round (94bbdd3cf) doing the freed-stack fill /
verify-at-reclaim inside the KSTACK_BLOCKS section; (3) the fdreap
retire path taking KSTACK_BLOCKS across its grace wait.

Next: dump the LOCK HOLDER's stack at deadlock time (watchdog currently
prints only the spinner), audit free_kernel_stack/alloc_kernel_stack
for lock-across-RCU-wait, and bisect 94bbdd3cf on the riscv64 fsfuzz
repro.

## F4 bisect result (2026-12-02, riscv64 fsfuzz)

With the stack locks irqsave (60b743dce), the GLOBAL wedge class is
gone on both arches (x86 pbench 2x: 0 stalls / 0 deadlocks / 32 rows
complete, p2 1.513/1.593; riscv fsfuzz: 0 stalls, 0 panics) — but the
swept fuzzer STILL parks after its first sweep on riscv64, and the
close_range-vs-plain-close bisect says it is NOT the close_range
syscall: a plain close() loop over 10..1024 parks identically (1 beat,
0 ODD, silent sleeping park — no spin, so no watchdog fire).

The raw pool leaks epoll fds (epoll_create1 is in the draw range) and
the raw pool hammers epoll_pwait with garbage epfds (P1PWAIT lines:
all rejected by the ops-type check). Prime suspect: the sweep closes a
leaked EPOLL fd and epoll_file_close's pin-drain wait (the 114th UAF
audit's "wait for notify pins to drain before freeing") never
completes on riscv64 — a lost pin release, same family as the
socksnap NULL-ep guard (f34698fd9) landed for the OH khungtaskd face.

Next: dump the parked task's kernel stack (add a khungtaskd-style
30 s dump for D-state/S-state tasks parked > 30 s with a syscall
return address), audit the pin take/release pairs in
epoll_notify_file vs epoll_file_close on riscv64, and re-run the
window with epoll_create1 masked out of the raw draw to confirm.

## F4 park point named (2026-12-02, deterministic-seed trace)

With a per-draw trace build (seed 7 -> identical draw sequence every
boot), the fuzzer parks mid-round-4 at **nr = 45 = ftruncate** (asm-
generic numbering), with the fd drawn from the leak pool (a real
regular file) and the length drawn from the pool that includes
0x7fffffff / 1<<20 / -1. A huge-length ftruncate on a real ext4 file
hangs the caller forever — a legitimate ftruncate must return success
or ENOSPC/EINVAL, never park. The earlier epoll/identity suspects are
exonerated for THIS park (the epoll_create1 mask and the plain-close
sweep changed nothing; the trace names ftruncate).

Kernel next step: the ext4 ftruncate extension path under fs/ext4 —
the 2 GB length draw vs the snapshot-limited image (1G file, 512M
image) — block-allocation loop without an ENOSPC exit, or a
transaction/handle wait with no deadline (the K2 family shape:
jbd2 handle starvation under allocation pressure).
Repro: probes.tar.gz fsfuzz.c (per-draw trace variant), 512M image,
parks deterministically ~round 4 (nr=45).

## RETRACTION (2026-12-02): the ftruncate park conviction is withdrawn

The nr=45/ftruncate conviction was built on a misread: the 600 per-
draw prints are exactly three complete rounds, so the park is at the
NEXT round's start — and after the rootfs/devfs fallible-growth fixes
the park MOVED EARLIER, which a draw-determined hang cannot do. A
state-dependent park moves when fd/fs state changes; a
draw-determined one cannot. The rootfs/devfs fallible-growth fixes
stay (they close a real unbounded-allocation-under-node-lock hazard
the audit found regardless of the park).

Park facts that stand: sleeping park (no spin, no watchdog fire),
points move with state, deterministic per boot. Next probe: a
sleeping-task kernel-stack dump for the parked fuzzer (khungtaskd
covers UNINTERRUPTIBLE only), then the pin-drain wait in
epoll_file_close and the sweep's close() of leaked special fds.

## F4 sharpened (2026-12-02): the park correlates with the fdreap retire cycle

Park-window facts (riscv64 fsfuzz, sweep-era): the last kernel lines
before silence are `REAP-DIAG run=0` then `run=1` — fdreapd ran two
reaper rounds and stopped printing; the fuzzer's close loop parks
waiting for a retire that never completes. The TICKET semaphore
(audited this round) is disciplined — post-R77 CAS counting never
loses a token (up = fetch_add + wake_one; down = CAS-take with the
register/recheck lost-wake discipline). The interaction to instrument
next is the RETRY LOOP, not the semaphore: when
synchronize_rcu_forced_sleepy("fdreap") fails its budget, fdreapd
requeues + up()s its own ticket + re-downs — a paced kernel-mode
retry that never prints a run line; the RCU-GP-BOUND prints
("no full quiescent round") show the grace it waits for can never
close while the only other CPU is the parked fuzzer. The audit
question: does the fuzzer's close-side retire wait report QS (via its
schedule point) — if that report is missing on the riscv64 close
path, the grace starves exactly as captured.

Separate finding: `sbi: send_ipi to hart 4/5/6/7 failed (-3
INVALID_PARAM)` in the same window — an IPI caller iterating harts
past the 2-CPU online count. Benign-looking but a real bounds bug;
own line for the IPI sweep.

## send_ipi bounds (2026-12-02): the hart 4-7 caller

send_ipi_type guards `target >= MAX_CPUS` (8) but the boot is 2 CPUs
online: targets 2..7 pass the guard and hit SBI INVALID_PARAM. The
caller passing an offline hart is likely the pid-keyed timer-wake
family (rcu.rs sleepy waits arm add_timer_wakeup(pid); the expiry
side maps pid -> hart and IPIs it). Fix shape: consult the ONLINE cpu
count at send_ipi_type (offline target -> no IPI; the task is on the
global queue and any live cpu's tick picks it), then find the caller
that maps pid -> hart by modulo and route the wake to an online cpu.

## F4 park recharacterized (2026-12-02): a race, not a deterministic draw

With the low-rate trace (progress markers before each raw call), the
fuzzer parks at ROUND 0's FIRST RAW CALL — before any marker. Pre-fix
traces ran 600 calls on the same seed. The park point MOVES with every
kernel code change (sweep shape, rootfs/devfs fixes, pin protocol):
this is a RACE whose window shifts with codegen, not a deterministic
syscall hang. The nr=45 conviction is withdrawn (recorded above); the
fuzzer-side sweep/mask/trace changes were tools, not causes.

Unified theory fitting all captures: init's first openat is a REAL
ext4 create (the /tmp dir now exists) — the first journal handle of
the boot. The jbd2d lazy-start handover (464a62da9) + the K2 sleeping
drain (db139c996) + the fdreap RCU interplay (F4/F5's KSTACK era)
all touch the same first-create path; pre-fix trees won the arm race
differently and parked later. Next step: re-run the window with the
open-path stage tracer (d9625c79c's openpath stages) armed, to name
the exact stage the first create parks in.

## F4 CLOSED (2026-12-03): the s10 clamp targeted dup(2), not epoll_pwait

The leak-ledger build rewrote the draw order and accidentally added
the missing nr==21 clamp — the park vanished (three full rounds, sweep
clean, zero anomalies). Root cause: the anti-self-park clamp from the
s10 round targeted nr 22 (dup), while the blocking draw is
epoll_pwait(21) with timeout -1 against a leaked epoll fd. Kernel
exonerated for this signature; clamp corrected in the probe, archive
repacked, fleet image rebuilt. The kernel findings made along the way
(stack-lock irqsave, fallible fs growth, pin-under-shard-lock,
resched offline guard) are committed on their own evidence.

## F4 UN-RETRACTED + pinned to the call (2026-12-04, flood trace)

The per-call flood trace on the current tree stops EXACTLY at
round 2's last raw call: `N199 nr=45` (ftruncate) with no further
print — the park IS inside that ftruncate syscall. The earlier
retraction over-interpreted the print count.

The fallible rootfs/devfs growth fixes did NOT remove the park =>
the hanging ftruncate targets an EXT4 file (raw openat creates are
on the ext4 root): the ext4 ATTR_SIZE arm (shrink or 2 GB-extension
shape) under fs/ext4/mod.rs hangs the caller. The arm's shrink side
(R108 gather/classify/rebuild over a huge extent set) and the
post-fix interactions are the hunt surface; the repro is
deterministic (seed 7 parks at round 2's call 199 every boot).

## F4 filetrace round (2026-12-04): kernel prints die at j=22; the park
## is state-dependent at round 2 call 0

Console-write theory EXCLUDED (trace to a file still parks). New hard
facts from the persistent-image run: the kernel's own diagnostic print
loop (RAWSWEEP-ALIVE, every 100 jiffies in sibling boots) NEVER RUNS
on this boot — kernel serial output stops at j=22 (FD-INSTALL /
REAP-DIAG run=0) — while the USERSPACE fuzzer keeps issuing raw
syscalls (400+ N-markers, park at round 2 call 0) and /tmp/fuzzout.txt
never reaches disk (page cache never written back — writeback never
runs).

Shape: kernel-side periodic work (printk drain, the RAWSWEEP print
loop, writeback) is dead from early boot on this configuration while
syscall execution continues — consistent with a softirq/kworker
delivery wedge that the RCU-tree era already associates with the SMP8
console-reset face. The fuzzer park is a SECOND symptom, not the
disease.

Next: boot the SAME image with a shell and check /proc/timer_list +
the softirq counters at j=200 (standard tools); walk the RAWSWEEP
print loop's arming condition for this boot's cmdline; bisect
softirq-delivery commits (the stack-align lane's f8c4b5e66
softirq-in-place config is a candidate).

## Correction (2026-12-04): RAWSWEEP-ALIVE is host-side tooling

RAWSWEEP-ALIVE is not a kernel print — it is the rcu-tree lane's
host-side monitor (reading guest jiffies via HMP). Its absence in my
fsfuzz windows is because the monitor was not running, NOT "kernel
periodic work dying at j=22". That conclusion is withdrawn.

Standing park facts: pid 1 spins in KERNEL context (sysrq dump:
state=RUNNING, on_cpu=1, migrated cpus between dumps, 60+ s), the box
is otherwise healthy (sysrq works, softirqs fine, no stalls), and
every fuzzer-side mask is ineffective. The sysrq-l NMI-backtrace
capture (the standard spin-catcher, f5be6193f) at park time is the
decisive next probe — the first pipe-injection attempt was flaky
(commands never reached the shell); retry with a longer pre-delay and
verify the shell echo-loop before waiting for the park.
