# RCU: the reference's tree RCU in Rux

`kernel/src/sync/rcu.rs` is a port of the reference's tree RCU for a
non-preemptible kernel. The function names are the reference's so the two
can be read side by side. This note records the mapping and every place
the port differs, which is the set of reference features Rux has no
counterpart for (not replacements — they are left out).

Incident that motivated the port: until 2026-12-03 `synchronize_rcu()`
took a snapshot of a counter that only moved when a callback batch ran,
so every CPU's last report already satisfied it — the wait returned at
once. The exit paths freed kernel stacks, `MmStruct`s and task storage
on the strength of that return; OH boots corrupted memory within seconds
of reaching the lock screen (two kernels on `slub_debug=1` died at the
same pid-hash walk reading a freed task, 15–35 s after boot).

## 1. What a grace period is

- `rcu_read_lock()` is `preempt_disable()`, `rcu_read_unlock()` is
  `preempt_enable()`: a read-side section cannot be preempted, so a
  context switch is never inside one.
- `rcu_gp_kthread` runs the periods. `rcu_gp_init()` starts one: it sets
  `rcu_node.qsmask` to the online CPUs and publishes the new
  `gp_seq` on the node. Each CPU notices the new number in
  `rcu_core()` (`__note_gp_changes()`), which arms its
  `cpu_no_qs.b.norm`. The next quiescent point on that CPU clears the
  flag (`rcu_qs()`), and the `rcu_core()` after that reports it
  (`rcu_report_qs_rdp()` → `rcu_report_qs_rnp()`), clearing the CPU's
  bit. The last bit makes `rcu_report_qs_rsp()` wake the kthread, whose
  `rcu_gp_cleanup()` publishes the finished number. Callbacks queued
  before the period started are now due on their CPUs
  (`rcu_advance_cbs()` moves them to DONE, `rcu_do_batch()` invokes
  them).
- `gp_seq` is `counter << 2 | state` (`kernel/rcu/rcu.h`); the state
  bits are 1 while a period is in progress and 0 between periods, so
  `rcu_seq_snap()` ("the earliest value that proves a full period has
  elapsed since now") is the number after the current one.

## 2. Quiescent points (where `rcu_qs()` is called)

| Site | Reference | Rux |
|---|---|---|
| context switch | `rcu_note_context_switch()` in `__schedule()` | same, in `schedule()` (and the idle loop's existing call) |
| scheduler tick from user mode, idle, or kernel code holding no preempt count | `rcu_flavor_sched_clock_irq()` (PREEMPT_COUNT=n flavor) | same, from `rcu_sched_clock_irq()` in the three archs' timer tick |
| between softirq handlers | `rcu_softirq_qs()` in `__do_softirq()` | same, after every vector in `interrupt/softirq.rs` |
| interrupt that hit an idle CPU | `rcu_note_voluntary_context_switch()` | same |
| a CPU in idle | credited by the kthread through the dyntick counter (`rcu_implicit_dynticks_qs()`) | same |

`rcu_is_cpu_rrupt_from_idle()` is the reference's: the outermost
interrupt in flight took the context-tracking nesting count to 1, i.e.
it hit a CPU in an extended quiescent state. An interrupt that hits the
idle task while RCU is watching it (between `tick_nohz_idle_exit()` and
the idle task's `schedule()`) is not a quiescent point by itself — that
code may hold a section.

## 3. Context tracking (the dyntick counter)

`RCU_DYNTICKS[cpu]` is `ct->state`. The `RCU_DYNTICKS_IDX` bit means
"RCU is watching this CPU"; clear means an extended quiescent state.
Every transition adds `RCU_DYNTICKS_IDX`, so the carry counter moves and
no two states ever compare equal — `rcu_dynticks_in_eqs_since()` is a
single `snap != current`.

| Transition | Reference | Rux |
|---|---|---|
| hardware interrupt entry | `ct_irq_enter()` = `ct_nmi_enter()` | `irq_enter()` in `interrupt/preempt.rs` |
| hardware interrupt exit, after the softirqs | `irq_exit()`: `__irq_exit_rcu()` then `ct_irq_exit()` | `irq_exit()` runs the softirqs, then `ct_irq_exit()` |
| idle entry / exit | `ct_idle_enter()` / `ct_idle_exit()` in `tick_nohz_idle_enter()` / `_exit()` | same, in `timer/nohz.rs` |
| forced momentary idle | `rcu_momentary_dyntick_idle()` | same |

The nesting count (`ct->dynticks_nmi_nesting`) is `RCU_DYNTICKS_NMI_NESTING`:
odd = the outermost interrupt hit an extended-quiescent CPU, even =
interrupts that hit a CPU RCU was already watching.

A CPU that runs kernel code without being watched is a use-after-free
waiting to happen (the kthread credits it with a quiescent state it
never had), so every state a CPU can sit in is accounted for:

- **The idle loop.** `ct_idle_exit()` at the top of each pass,
  `ct_idle_enter()` when the pass finds nothing to run.
- **The boot-complete park of a secondary** (`arch/unsafe.rs`,
  `secondary_cpu_entry`): until the boot CPU finishes its single-CPU
  initialization the secondaries spin or `wfi` and run nothing of their
  own, which is an extended quiescent state; they are marked so on both
  sides of the park. The grace periods the kernel test suite runs
  during that window would otherwise wait on them forever (observed:
  the first `synchronize_rcu()` of the suite never returned).

## 4. Files and functions

| Reference | Rux | Note |
|---|---|---|
| `kernel/rcu/rcu.h` `rcu_seq_*` | `rcu.rs` same names | `ULONG_CMP_*` is `ulong_cmp_*` |
| `include/linux/rcu_segcblist.h`, `kernel/rcu/rcu_segcblist.c` | `RcuSegCbList` / `RcuSegRaw`; the `edges::rcu_seg*` family in `sync/unsafe.rs` | the pointer words live behind an `UnsafeCell` (INV-SY-7); `len` is an atomic |
| `struct rcu_head` | `RcuHead { inner: UnsafeCell<RcuHeadRaw> }` | `call_rcu()` takes `*const RcuHead` and writes the two words through the cell, so a head may sit in an immutable static or behind a shared reference |
| `struct rcu_data` | `RcuData` (`RCU_DATA[MAX_CPUS]`) | every cross-CPU word is an atomic |
| `struct rcu_node` | `RcuNode` (`RCU_NODE`, one node) | see §5 |
| `struct rcu_state` | `RcuState` (`RCU_STATE`) | |
| `rcu_qs`, `rcu_note_context_switch`, `rcu_note_voluntary_context_switch` | same | |
| `__note_gp_changes`, `note_gp_changes`, `rcu_check_quiescent_state`, `rcu_report_qs_rdp`, `rcu_report_qs_rnp`, `rcu_report_qs_rsp` | same | |
| `rcu_pending`, `rcu_sched_clock_irq`, `rcu_flavor_sched_clock_irq`, `invoke_rcu_core` | same | |
| `__call_rcu_common`, `call_rcu`, `__call_rcu_core` | `call_rcu`, `__call_rcu_core` | one `call_rcu` (no lazy/hurry split: `CONFIG_RCU_LAZY` is off in the reference's default) |
| `rcu_start_this_gp`, `rcu_future_gp_cleanup`, `rcu_gp_kthread_wake` | same | |
| `rcu_accelerate_cbs`, `rcu_accelerate_cbs_unlocked`, `rcu_advance_cbs` | same | |
| `rcu_do_batch`, `rcu_core`, `rcu_core_si` | `rcu_do_batch`, `rcu_core`, `rcu_softirq_handler` | |
| `rcu_gp_init`, `rcu_gp_fqs_check_wake`, `rcu_gp_fqs`, `rcu_gp_fqs_loop`, `rcu_gp_cleanup`, `rcu_gp_kthread` | same | |
| `force_qs_rnp`, `dyntick_save_progress_counter`, `rcu_implicit_dynticks_qs`, `rcu_force_quiescent_state` | same | `force_qs_rnp`'s function pointer is the `QsProbe` enum |
| `record_gp_stall_check_time`, `check_cpu_stall`, `print_cpu_stall`, `print_other_cpu_stall`, `rcu_check_gp_start_stall` | same | see §5 |
| `rcu_poll_gp_seq_start`, `rcu_poll_gp_seq_end` | same | |
| `wakeme_after_rcu`, `__wait_rcu_gp`, `synchronize_rcu` | `wakeme_after_rcu`, `wait_rcu_gp`, `synchronize_rcu` | |
| `get_state_synchronize_rcu`, `start_poll_synchronize_rcu(_common)`, `poll_state_synchronize_rcu`, `cond_synchronize_rcu` | same | |
| `ct_nmi_enter`, `ct_nmi_exit`, `ct_idle_enter`, `ct_idle_exit`, `rcu_dynticks_snap`, `rcu_dynticks_in_eqs(_since)`, `rcu_momentary_dyntick_idle` | `ct_irq_enter`, `ct_irq_exit`, `ct_idle_enter`, `ct_idle_exit`, same | |
| `rcu_init`, `rcu_cpu_starting`, `rcu_spawn_gp_kthread` | same | see §5 |
| `put_task_struct_rcu_user`, `delayed_put_task_struct` (kernel/exit.c) | `process/exit.rs`, same names | the head is `Task.rcu`; see §6 |

## 5. Differences from the reference

Each of these is a reference feature Rux has no counterpart for, or a
place where Rux's shape forced a different spelling. Nothing here changes
what a grace period guarantees.

1. **One `rcu_node`.** `MAX_CPUS` fits in one `qsmask` word, so
   `rcu_report_qs_rnp()` never walks up and `rcu_start_this_gp()` has a
   one-level funnel: neither releases the caller's lock.
2. **No CPU hotplug.** `qsmaskinitnext`, `ofl_lock`, `rcu_cleanup_dead_rnp`
   and the blocked-task bookkeeping (`rcu_preempt_*`) have no
   counterpart. `rcu_cpu_starting()` is idempotent (a per-CPU
   `beenonline` swap): `rcu_spawn_gp_kthread()` enrolls the CPUs online
   at that moment and a secondary that comes up later enrolls itself on
   its way out of the boot-complete park. A CPU is never offline again.
3. **The dyntick state word has no context bits.** The reference's
   `ct->state` also carries `CONTEXT_IDLE` / `CONTEXT_USER`; Rux has no
   nohz_full, so the word is the watching bit plus its carry counter.
   Consequence: a nohz_full CPU (the `nohz_full=` parameter is parsed)
   sitting in user mode with its tick stopped is not an extended
   quiescent state here; it reports on its next tick. No standard boot
   passes `nohz_full=`.
4. **`ct_idle_enter()` / `ct_idle_exit()` are idempotent.** The
   reference pairs them strictly inside `do_idle()`; Rux's idle loop
   re-enters its idle section on several paths, so the current watching
   bit decides.
5. **The grace-period kthread's timed wait** is a jiffy wake timer aimed
   at the kthread (`timer::add_timer_wakeup`); Rux has no
   `schedule_timeout()`. The queue protocol is the reference's
   (`prepare_to_wait` exclusive, condition re-checked after the waiter
   is queued, `finish_wait`).
6. **Left out entirely:** NOCB offload (`rcu_nocb*`), callback overload
   (`RCU_GP_FLAG_OVLD`, `qovld_calc`, `cbovldmask`), expedited grace
   periods (`synchronize_rcu_expedited`, `tree_exp.h`), priority
   boosting, `rcu_barrier()`, `rcu_tasks` RCU, torture and latency
   testing, the `rcu:*` tracepoints (the trace framework is the place
   for them — `trace_event=rcu:*` is the reference's interface).
7. **`rcu_do_batch()` has no time limit.** The reference stops a batch
   after `rcu_resched_ns` (100 µs–1 s) of callbacks; here the batch
   limit is `blimit` and the stop rule is the reference's
   `count >= bl && (need_resched() || !idle)`.
8. **Stall reports are the reference's three, in shorter form.**
   `print_cpu_stall()` (this CPU owes a quiescent state to a grace
   period past `rcu_jiffies_till_stall_check()`): "rcu: INFO:
   rcu_sched self-detected stall on CPU", the CPU's line and a stack
   dump. `print_other_cpu_stall()`: "rcu: INFO: rcu_sched detected
   stalls on CPUs/tasks:" followed by one line per lagging CPU (where
   it is in the grace period, its dyntick state, the preempt count and
   the running task). `rcu_check_gp_start_stall()`: a grace period that
   was requested but never started, or a missing kthread. A CPU's line
   carries the fields of the reference's per-CPU stall dump; the
   reference's remote stack dump (`trigger_single_cpu_backtrace`) has no
   counterpart yet.
9. **`call_rcu()` takes `*const RcuHead`.** `struct rcu_head` is two
   plain words the list owns from the enqueue to the end of the
   callback; in Rust that is an `UnsafeCell`, and the shared-pointer
   signature lets a head sit in a static or behind a shared reference.
   The callback recovers its object with `edges::rcu_container_of` and
   an `offset_of!` computed on its own type.
10. **The callback list's lock is the CPU's disabled interrupts.** This
    is the reference's discipline
    (`rcu_lockdep_assert_cblist_protected()`); in Rust it is INV-SY-7 in
    `safety-and-performance.md`, and every list edge lives in
    `sync/unsafe.rs` (`rcu.rs` is `#![forbid(unsafe_code)]`).
11. **The kernel test suite runs the boot CPU's tick off.** A grace
    period is driven by the tick (§2), so `tests/rcu.rs` enables the
    timer interrupt for its own duration. The suite also runs while the
    secondaries are in their boot-complete park (§3).

## 6. Call sites

**Tasks.** `release_task`, the dead-thread sweep and the deferred-leader
finisher end in `put_task_struct_rcu_user()`: `call_rcu(&task.rcu,
delayed_put_task_struct)`, queued once the task's final context switch
is known complete, and the callback frees the kernel stack and the task
storage in the RCU softirq. The reference knows the switch is complete
through the scheduler's `rcu_users` reference, dropped in
`finish_task_switch`; Rux knows it through its switch markers
(`on_cpu`, the switch-out marker, `terminal_switch_done`), which this
port left as they were. `sched/reapdrain.rs` is the tick drainer that
watches those markers for reaped tasks; a completed entry is queued
with the same call. Before 2026-12-03 each of these paths slept a
grace period (`synchronize_rcu()`), and the drainer polled
`poll_state_synchronize_rcu()` once per tick.

**Files.** Until the file release moves to `call_rcu(file_free_rcu)`,
`fs/fdreap.rs` keeps its old names; each is the reference primitive it
meant:

| Old name | Now |
|---|---|
| `synchronize_rcu_bounded{,_checked,_sleepy,_pollfirst}` | `synchronize_rcu()` |
| `synchronize_rcu_forced{,_sleepy,_polled}` | `synchronize_rcu()` |
| `shared_grace_target_pub` | `start_poll_synchronize_rcu()` |
| `all_online_cpus_reported_pub` | `poll_state_synchronize_rcu()` |
| `grace_lagging_cpus` | the CPUs in `rcu_node.qsmask` |
| `shared_grace_done_pub`, `grace_waiter_hold`, `grace_waiter_release` | no-ops |
| `report_self_quiescent` | `rcu_qs()` |

The bounded forms have no counterpart in the reference: a grace period
ends when every CPU has passed a quiescent state, and a CPU that does
not is a stall to report (§5.8), not a timeout to return from.

The address space is the one object released without a grace period,
as in the reference: `__mmdrop()` frees an `mm_struct` at its last
reference, and so does `MmStruct::drop`. That is sound because every
reader that can outlive the task it reads holds a reference — the
procfs generators, ptrace, coredump, rmap and the cross-task decoders
pin the mm with `address_space_arc()` (`get_task_mm()` there). The
other `address_space()` borrows are the running task's own. Until
2026-12-03 `MmStruct::drop` also slept one grace period for raw
borrows of a foreign task's mm; none was left, and the wait cost every
process exit a grace period inside `exit_mm`.

## 7. Tests

`kernel/src/tests/rcu.rs`:

- `synchronize_rcu()` returns and the grace period it waited for is
  recorded as done.
- `call_rcu()` invokes its callback once, after a grace period.
- Reader exclusion: a remote CPU holds a read-side section for 150 ms
  with interrupts off (the `smp_call_function` IPI context) while this
  CPU queues a callback. The callback ran 3–4 jiffies after the remote
  reader's unlock on x86_64 (never inside the section). x86_64 only —
  the other arches' `smp_call_function()` waits for completion.

Measured on the suite boots (TCG, serial output on): one grace period
is 22–35 jiffies on x86_64 and 240–260 on riscv64; the difference is
the emulator, not the protocol (both need the first force-quiescent-state
round, which waits one jiffy on a timer).
