# Heal-purge findings (no-heal directive, 2026-12-04)

User directive (verbatim intent): wherever the kernel detects a state
that does not match the design and then silently repairs, re-arms,
retries, or drops-and-continues (self-heal), the repair path is deleted
and replaced with an assertion or panic. Problems surface at their
cause. Detection that only OBSERVES (counters, tracepoints,
rate-limited forensics) is fine; anything that REWRITES kernel state to
"recover" is the target.

Decision rubric per site:

- (a) the reference kernel does the same -> aligned, keep, record here.
- (b) the reference panics / BUGs / warns-and-continues or FAILS THE
  OPERATION -> match the reference shape.
- (c) no reference counterpart and it rewrites state to continue ->
  delete the repair, replace with `crate::bug!()` / `crate::bug_on!()`
  / `panic!`, keeping the detection evidence in the panic message.

Reference kernel: linux 6.6
(`/home/william/workspace/oh-robot/kernel/linux/linux-6.6`, read-only).

## Converted (repair deleted, detection now panics)

| Site | What it did | Class | Reference verdict | Disposition | Commit |
|---|---|---|---|---|---|
| `process/wait.rs` R127 stale-entry eviction | evicted wait-queue entries whose (ptr, registered pid) no longer matched — a task died without unwinding its park; the queue self-cleaned | self-heal (drop-and-continue) | unrepresentable (task lifetime RCU-protected; entries autoremove at wake) | (c) first stale entry panics `WQ-STALE-ENTRY`; eviction pass + `WQ_STALE_EVICTED` counter + evdev stats row deleted | a8cba58b2 |
| `process/wait.rs` sc100 sticky-token re-issue | re-issued a wake for a sleeping target whose entry's one-shot token was already spent | self-heal (retry) | unrepresentable (reference has no sticky token; autoremove_wake_function) | (c) panic `WQ-SPENT-TOKEN-SLEEPING`; RUNNING/dead under a spent token stays the benign delivered-elsewhere race | a8cba58b2 |
| `process/wait.rs` W1 refused-wake token return | cleared the entry's woken flag so a later wake could retry, when the wake refused with the target still SLEEPING | self-heal (re-arm) | lost wake unrepresentable (ttwu transitions under pi_lock or state never matched) | (c) panic `WQ-WAKE-REFUSED-SLEEPING`; refusal leaving target RUNNING/dead returns the token (stale-wake drop parity) | a8cba58b2 |
| `process/task.rs` null wake target | silently dropped a null wake | self-heal (drop) | caller bug, cannot happen | (c) panic `WAKE-NULL-TARGET` | a8cba58b2 |
| `process/task.rs` WAKE-WILD-PTR | dropped a wake whose pointer is below the arch pointer floor | self-heal (drop hides caller protocol violation) | unrepresentable (callers pass live Task addresses) | (c) floor check stays as detector; panic `WAKE-WILD-PTR` | a8cba58b2 |
| `process/task.rs` WAKE-POISONED-TASK | dropped a wake aimed at a freed (poisoned) Task page | self-heal (drop hides reclamation-lifetime violation) | unrepresentable (get_task_struct/RCU lifetime) | (c) poison read stays as detector; panic `WAKE-POISONED-TASK` | a8cba58b2 |
| `process/task.rs` W2 retry-once | on a refused enqueue of a sleeping target, retried the enqueue once ("transient guard window"), then printed a census and dropped the wake | self-heal (retry + drop) | unrepresentable (ttwu never refuses a state-matched sleeper) | (c) retry + census + mid_pick pre-check deleted; panic `W2-ENQ-REFUSED-SLEEPING` (the funnel's own refusal now panics at the cause). `w2_refusal_census` removed; the not-sleeping-anymore drop stays (ttwu_state_match parity) | a8cba58b2 |
| `sched/sched.rs` wake_up_enqueue_opt refused tail | recorded `EV_W2_ENQ_HEAL_REFUSED` and returned false for a refused sleeping target | self-heal (consume token, deliver nothing) | (b) fails the wake only for the CBS-throttle window, otherwise cannot refuse | (c) tail converted: CBS-throttled DL inside its window = wake ownership transferred to the replenish timer, reported DELIVERED (state stays SLEEPING — the timer's own re-link wake needs it; reference ttwu_do_wakeup-after-throttled-early-return parity); everything else panics. Event retired | a8cba58b2 |
| `sched/sched.rs` NSLPARK park rescue | a SLEEPING prev whose wake timer already fired was flipped back to RUNNING so its wait loop re-armed (`NSLPARK_RESCUED`) | self-heal (state rewrite) | unrepresentable (hrtimer_nanosleep checks t.task before schedule) | (c) panic `NSLPARK-DEAD-TIMER`; dying-task stale-record cleanup stays (reference parity); counter deleted | a8cba58b2 |
| `sched/sched.rs` SCHEDULE-ATOMIC refuse | schedule() from interrupt context printed (rate-limited) and REFUSED the switch — the caller's sleep primitive then failed/spun in irq context | self-heal (refuse-and-continue-running) | (b) reference reports (__schedule_bug) and CONTINUES — but its preempt count is per-task and travels with the switch; Rux's is per-CPU and would strand the SOFTIRQ/HARDIRQ bracket on a worker (lat_fs strand family). Reference shape architecturally unrepresentable | (c) panic with caller identity `SCHEDULE-ATOMIC` | a8cba58b2 |
| `sched/sched.rs` free_task_slot FREED-WHILE-LINKED unlink | a task still linked on a class queue at free time was silently unlinked (RT force_unlink, CFS/DL scan) and the event logged | self-heal (queue repair hides exit-path bug) | unrepresentable (task freed only after the final schedule dequeued it; release_task post-switch) | (c) linked-at-free panics `FREED-WHILE-LINKED` with per-queue evidence; event retired | a8cba58b2 |
| `sched/sched.rs` requeue_prev_locked heal residue | doc/comments said "heal"; the ignored bool | stale heal description | — | doc rewritten; return value now asserted (`crate::bug_on!`) — poison/dead/throttle arms are unrepresentable for a RUNNING prev under the GRQ hold | a8cba58b2 |
| `fs/io_completion.rs` deadline-edge re-kick | at the 10 s deadline, kicked the device once more and reported success when that recovered it | self-heal (retry at failure edge) | (b) reference fails the request at timeout (blk-mq -> EIO), never re-kicks | (b) kick deleted; final completion walk kept (delivering real landed completions before the timeout is correctness); ETIMEDOUT + abandon protocol stays | 05b6af52d |
| `fs/io_completion.rs` 250 ms recover wake | periodic synthetic wake re-drove the rescue legs during a silent delivery failure | self-heal (keep-wait-alive-through-dead-engine) | (b) timeout surfaces the failure | (b) deleted; dead engine surfaces as ETIMEDOUT | 05b6af52d |
| `drivers/virtio/queue.rs` sleep-path recover arm | 250 ms recover wake + re-kick + walk pass | self-heal (retry + keep-alive) | (b) timeout | (b) deleted; deadline sentinel stays | 05b6af52d |
| `drivers/virtio/queue.rs` poll-path re-kick | 10 ms re-kick before the completion walk in the guard-held poll loop | self-heal (retry of lost/quiet kick) | (b) | (b) kick deleted; the walk STAYS — it is the designed completion consumer for a guard-held context (the block softirq cannot run under the guard) | 05b6af52d |
| `process/exit.rs` release-path parent screen | implausible parent pointer -> silently skipped the child detach | self-heal (skip hides tree corruption) | unrepresentable (tasklist_lock discipline) | (c) screen stays as detector; panic | 05b6af52d |
| `process/exit.rs` subreaper walk implausible hop | stale hop -> bail to init (reparent target silently changes) | self-heal (bail) | unrepresentable under tasklist_lock | (c) screen stays; panic | 05b6af52d |
| `process/exit.rs` sc304 SignalStruct range bail | garbage (user-range) signal-struct pointer read as "non-reaper", walk stopped | self-heal (bail hides corruption) | unrepresentable | (c) range check stays; panic | 05b6af52d |

## Audited, kept (aligned / guards / observing-only)

| Site | Class | Reference verdict / rationale |
|---|---|---|
| `sched/sched.rs` R42 flip (refused insert, target still linked -> set RUNNING, report success) | design | (a) ttwu_runnable(): task still queued -> ttwu_do_wakeup() sets TASK_RUNNING and returns success without enqueueing — the same transition for the same race window. Documented in the code. |
| `sched/sched.rs` ensure_linked_locked throttled-DL arm (arms replenish timer, returns false) | design | (a) the reference arms the bandwidth/replenish timer at throttle and re-links from the timer; Rux arms the same designed waker (idempotent, guarded by timer_pending). Arming the designed wake is not a repair. |
| `sched/sched.rs` wake_up_enqueue_opt RUNNING-phantom check (pid 0 / exiting-RUNNING refusals, RUNNING∧unlinked panic) | already converted on this base | the R46 panic landed on origin/main before this lane; verified present. |
| `sched/sched.rs` WW ring / wakewatch | observing-only | the R=refused verdict producer is gone; the ring decoder keeps the code point for old dumps. |
| `process/task.rs` not-sleeping-anymore wake drop | design | (a) ttwu_state_match parity — the benign redundant re-wake race. |
| `process/task.rs` ppid()/parent_task_ptr() plausibility screens | design | a non-leader thread's parent field is a documented unlinked snapshot (thread_group_join copy); returning 0/null is the designed access discipline (use the leader's), not a repair. |
| `sched/sched.rs` free_task_slot FTS slot-wait + leak-on-deadline | guard | damage prevention (leak > dangling): a CPU slot still naming the page would keep dereferencing a recycled frame. The reference guarantees the slot drops the ref at finish_task_switch; Rux's bounded wait + loud leak is the bad_page-class refusal, no state rewritten to continue. |
| `mm/zone.rs` + `mm/pcp.rs` QUARANTINE / poison_table / double-free refusal | guard, reference parity | (a) Linux bad_page(): report + taint + leak, the frame never re-enters the allocator. Quarantine-with-refusal, not silent recycling; no repair. |
| `drivers/timer/x86_64.rs` TSC monotonic ratchet + persistent-failure escape to HPET | design | (a) reference monotonic timekeeping never steps visible time back, and the clocksource watchdog switches to the backup clocksource on persistent instability — the same two behaviors. Freezing at the ratchet serves the old time (not a rewrite), the escape is the watchdog fallback. |
| `arch/unsafe.rs` switch-abort family (riscv_switch_abort / republish_current_after_abort / abort_next_release_orphans / resume_arm_clear) | design | the pick protocol's own documented race windows (slot-capture steal revocation, stale-claim LIVE publishes — D-38, INV-ARCH-CONTEXT notes): the states repaired are produced by the design's own actors. The reference cannot reach them (per-CPU rq + pi_lock has no steal). |
| `process/task.rs` ti_resume_arm / resume_arm_* | observing-only | report-only forensics (CHBRACKET dump, 1 Hz report-only watchdog with two-sighting rule); sets/clears ride the switch protocol points, no repair path. |
| `fs/io_completion.rs` `delivering` handshake + abandon-pending protocol | guard | UAF prevention for stack-allocated completions (the walker-vs-abandon race); no kernel state rewritten to continue. |
| `drivers/virtio/queue.rs` per-wake lag drains (pci_rescue_lagged_completions / pci_rescue_all_lagged) | design-gap consumption | consume REAL landed completions the walker lagged on (softirq deferral); not a retry, no state rewrite. Open note below. |
| `drivers/virtio/queue.rs` poll_fallback 1-jiffy re-arms | guard | keeps the deadline enforced when the timer table is exhausted; resource-degradation fallback, not a mismatch repair. |
| `fs/io_completion.rs` poll-before-sleep budget | design | the same trade the reference's polled/HIPRI modes make. |

## Open items (ledgered, not converted in this round)

| Item | Why open | Reference mapping |
|---|---|---|
| reapdrain marker-adjudication drain (`sched/reapdrain.rs`) | already call_rcu-shaped (no synchronous grace wait), but the switch-completion adjudication (terminal_switch_done / sustained slotless conjunction + tick drainer) stands in for a protocol guarantee Rux's switch lacks: the reference's finish_task_switch drops the last task reference at switch-in, so release_task never waits on switch state. Aligning means moving that refdrop into Rux's context_switch — a switch-protocol change owned by the stack lane's active area. | `wait_task_zombie` -> `release_task` -> `put_task_struct_rcu_user`; `delayed_put_task_struct` (RCU callback) does the free. |
| virtio_pci request-layer submit retries (read_block/write_block retry loops: drain+kick up to MAX_RETRIES on "table lag" / in-flight-guard rejections) | Rux's descriptor-window lifetime design produces transient submit rejections; removing the retries requires the window-release discipline fix first. Failure to retry surfaces as request errors today. | reference submit never retries: virtio_blk submit is fire-and-forget; errors fail the request upward. |
| poll-path completion walker as sole consumer under a preempt guard | architectural: Rux defers Block softirq consumption to ksoftirqd, which cannot run under a guard; the waiter walking is the designed consumer. The clean fix is consuming at IRQ-exit or keeping the softirq runnable — an interrupt-stack design change. | reference consumes in hardirq (vring_interrupt -> blk_mq_complete_request). |
| WQ-SPENT-TOKEN-SLEEPING producer (sticky tokens) | the panic now fires on the shape; the sticky-token mechanism itself (entries kept with woken flag) remains and could be converted to autoremove-at-wake like the reference (autoremove_wake_function) as a follow-up. | autoremove_wake_function removes the entry at wake time. |
| NSLPARK delivery hole | the panic fires on the shape; if suites/OH boots trip it, the timer-wake path (callback -> state transition under GRQ) must be fixed, not re-rescued. | hrtimer_nanosleep: `set_current_state; if (t.task) schedule()`. |

## Commits

- a8cba58b2 sched/wake: the sleep/wake chain stops healing, panics at the cause
- 05b6af52d virtio/io_completion: delivery retries deleted; exit-tree screens become BUGs

## Suite-caught follow-ups (the panics doing their job)

Two legitimate by-design shapes surfaced in the rv suite when the new
panics went in — both are the funnel's PID-0 refusal, not lost wakes:

- test [98] rcu aims wakes at PARKED IDLE tasks (pid=0, state
  sleeping). wake_up_enqueue_opt refuses wakes aimed at idle tasks BY
  DESIGN (owned by their own CPU's idle loop; park/resume runs through
  the exiting interrupt, not the wake funnel — same class as the
  reference's swapper never being a ttwu target). Exempted pid=0 in
  the caller-side invariant checks (task.rs W2 arm 898148c46, wait.rs
  W1 + sc100 arms b6decdd2f). Every non-idle refused sleeping target
  still panics.
- rv suite on the final tree: ALL TESTS PASSED, 2218 PASS asserts.
  x86 suite on the final tree: *** ALL TESTS PASSED ***, 2067 PASS
  asserts. No invariant panic fired anywhere in either suite beyond
  the two suite-caught PID-0 classifications above.

## OH boot smoke (KVM SMP4, 150-300 s boots, 2026-12-04)

The OH boot on this base is in the known broken state the oh-noboot
lane is hunting (their uisearch round 2 reaches t=321 s with a 1-2
color screen — kernel alive, no UI). Heal-purge A/B, 4 x 150 s boots,
alternating MY branch kernel vs origin/main's kernel (built from
b2788f815, i.e. main = my conversions minus the two pid-0 exemption
commits; the three branch commits are panic-relaxations only):

- boot A (heal-purge): 2 panic events, first at t=12 (NX/RSVD page
  fault in userspace, arch/unsafe.rs frame).
- boot B (origin/main): 2 panic events, full 150 s window.
- boot C (heal-purge): 2 panic events.
- boot D (origin/main): 2 panic events.

Final tally: 2/2/2/2 panic events across the four alternating boots —
exact parity. Both kernels panic at the same rate with the same
nondeterministic site spread.

Panic sites seen across boots are nondeterministic and in code this
lane did not touch (Task::free_kernel_stack vmap-stack page fault via
rcu_softirq/delayed_put_task_struct; syscall read_file_via NULL deref;
NX RSVD user fetch) — thenoboot campaign's live bug set. NONE of the
new invariant panics (WQ-*, WAKE-*, W2-*, NSLPARK-DEAD-TIMER,
FREED-WHILE-LINKED, SCHEDULE-ATOMIC) fired in any OH boot. The branch
is at parity with main on the OH boot, not worse.
