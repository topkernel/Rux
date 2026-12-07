# The debug subsystem — design

Status: DESIGN OF RECORD (2026-11-25, user directives of that day).
Ported to main 2026-11-27 (dbg-arch lane). The text below is the
design as written; §8 carries the main-state assessment measured on
the day of the port. Where §3's numbers or §4's layout do not match
main, §8 supersedes them.

Scope: what the kernel provides for locating a failure, how those
facilities are organized, where each lives, and how the existing
single-failure instruments are folded into them or deleted.

Related documents. The kernel's overall structure is
docs/architecture/structure.md. How to use the facilities is
docs/guides/debugging.md. The per-instrument retirement verdicts of
§5.3 are recorded in docs/development/dfx-align-plan.md.

## 1. Directives (user, 2026-11-25)

- A failure is located by reading the log, or by running again under
  a debug build and reading the log — not by adding code for that one
  failure and digging again.
- The debug subsystem is reviewed against the reference kernel and
  brought in line with what it provides.
- Unneeded code is removed wherever it is: obsolete features and dead
  code, in the core and in the subsystem crates, not only printers.
  An instrument is not moved to a crate to keep it alive; it is
  replaced by an existing facility, folded into one, or deleted.
- Debug features are off in release builds (rule of 2026-11-19).

## 2. Why the method has been the other kind

The debug subsystem grew one instrument per hunt. Its files are named
for the failures they were written against — `driftwatch`, `lostpark`,
`schb`, `scmtap`, `spinwatch`, `mmprof`, `forkprof`, `hilogcensus`,
`allocwatch`, `wildwatch`, `leakorigin`, `scribble`. Each watches one
symptom, each is reached by the debug event that arms it, and none
answers a question it was not written for.

The general facilities exist and are less used than the specific
ones. Measured on the source tree of 2026-11-25:

| | |
|---|---|
| trace points declared | 216, in 18 groups |
| of which in the hunt-named `rux` group | 58 |
| instrument files in the debug subsystem | 35 |
| scattered instrument lines in the other subsystems | about 17,000 |

The NOVMA-EXEC investigation of 2026-11-23 spent seven commits on
capture code. `raw_syscalls:sys_enter` was declared and wired the
whole time. Whether it would have answered the question is not
recorded; that it was not the first step is the fact this document
responds to.

## 3. State, measured

Each row was checked against the source tree of 2026-11-25. "Here"
is what exists, not what is planned. The port assessment of
2026-11-27 re-measured every row against main; see §8.

| facility | for | reference kernel | here |
|---|---|---|---|
| log buffer with levels | what happened, in order | `printk`, `dmesg` | yes; a persistent log (`/var/log/kmsg`); some writers bypass it (§3.2) |
| trace points per subsystem | the sequence around a failure | `sched_switch`, `sched_wakeup`, `block_rq_issue`, `irq_handler_entry`, … | trace-event framework with per-subsystem groups (`sched`, `irq`, `block`, `raw_syscalls`, `ext4`, `binder`, `net`, `kmem`, …); see §8 for the count measured on main |
| tracefs | control the points from user space | `/sys/kernel/tracing` | mounted at `/sys/kernel/tracing`; `tracing_on` exists; the rest of the control file set: §8 |
| dynamic debug | turn up detail in one place, no rebuild | `/sys/kernel/debug/dynamic_debug/control` | no |
| kprobes | a probe on any function, at run time | `/sys/kernel/tracing/kprobe_events` | no |
| function tracer | call sequence, per-function time | `function`, `function_graph` | no (`syscost` samples syscalls) |
| sysrq | a stuck system, from the keyboard | about 12 commands | command table incl. `b c d e f i k l m n o p` |
| task dump | who is stuck where | `sysrq-t`, `/proc/<pid>/stack` | `taskdump` |
| hung-task, soft-lockup detectors | a task or CPU making no progress | `khungtaskd` | `hung_task`, `softlockup` |
| hard-lockup watchdog | a CPU with interrupts off | NMI watchdog | no |
| RCU stall detection | a grace period that does not end | RCU stall warnings | no dedicated detector |
| `WARN` / `BUG` with a stack, rate limited | a broken invariant, reported once | macros | `WARN`/`BUG` macros exist; adoption and rate limiting: §8 |
| slab and object debugging | a corrupted or leaked object | `/proc/slabinfo`, SLUB debug, `DEBUG_OBJECTS` | `/proc/slabinfo`; no SLUB debug flags, no object debugging |
| lockdep | a deadlock before it happens | `PROVE_LOCKING` | no |
| KASAN, KFENCE | out-of-bounds, use-after-free at run time | yes | no |
| crash dump | the state at a panic | `kdump`, vmcore | `pstore` keeps the log; no memory image |
| boot-time switches | arm an instrument from the command line | `debug=`, `trace_event=` | `trace_event=` for the points; a small permanent `dfx=` switch table for the fault injectors and gdb-park actions (§8) |

### 3.1 Open defects in the trace points

- Events declared with no call site: the defect class this design's
  gate (§6) forbids. Which events are in that state on main is
  listed in §8.2.
- A large share of the declared points sit in the `rux` group, named
  for the session that needed them (`ams46`, `acqdiv`, `leakhunt`,
  `ohhunt`, `epollscan`).
- The `timer` group holds `itimer_arm` alone: no timer-expiry point.
- The reference's group-by-group list has not been compared with
  this one; which general points are undeclared is not yet known
  beyond the two above. §8.3 records the comparison made on
  2026-11-27.

### 3.2 Debug code is not off in release

The rule of 2026-11-19 is that release builds carry no debug feature.
On the tree of 2026-11-25 it held for the raw console writers
(`console::putchar_no_lock` is a no-op without `debug_assertions`)
and for little else; individual feature gates existed only for
isolated pieces (e.g. `dfx-taskdump-bt`, `dfx-futex-trace`). No
whole-subsystem gate existed. What an unarmed instrument costs at run
time has not been measured: an unarmed instrument's cost is meant to
be one branch; that is a claim in the code, not a number.

### 3.3 One printer per hunt

Hand-written number-to-text printers and the print statements that
call them are spread over the subsystems, outside `tests/` and
outside the debug module. `fn ph`-style local hex printers recur in
dozens of files. They write bytes to the console directly, so they
bypass the log buffer's levels and the release gate.

## 4. Target

A debug build carries the facilities of §5 and is the build the
method runs on. A release build carries none of them beyond what
§5.1 keeps.

```
kernel/src/
  printk.rs  console.rs              the log buffer and its writers (always present)
  trace/                             the trace-event framework (always present; a point
                                     costs one branch when unarmed)
  panic path                         always present
  dfx/                               the debug subsystem:
                                     subsystem-independent instruments, each a
                                     facility of §5, none named for a failure
```

Rules:

- An instrument lives in the debug subsystem unless it must read core
  state through an unsafe edge; then its unsafe part is a function in
  the subsystem's one audited `unsafe.rs` and the instrument is still
  in the subsystem. (Main's layout: `kernel/src/dfx/unsafe.rs`, the
  `forensics_edges` module — the consolidation landed 2026-11-27,
  before this port; see §8.1.)
- No facility is named for the failure it was written against.
- A print in the core or a crate goes through `printk` or a trace
  point. No writer bypasses the log buffer.
- Every file in the debug subsystem and every instrument outside it
  is absent from a release build. A gate script asserts it (§6).
- Facilities are controlled from user space through the reference's
  interfaces — `tracefs`, `/proc/sys/kernel`, `sysrq` — so that
  tooling written for the reference works without change.

Port deviation note (2026-11-27): the source tree of this design
separated the debug subsystem into its own crate. Main keeps it as
the in-tree module `kernel/src/dfx/`. The crate split is not a
prerequisite for any rule above; the rules bind whatever directory
holds the instruments. Main's directory is adopted as the target
layout, and the crate split is NOT planned.

## 5. Facilities

### 5.1 Always present

The log buffer and its writers, the trace-event framework, the panic
path with its stack, `sysrq`, `/proc/kallsyms`. An armed trace point
costs a record; an unarmed one, one branch. The log buffer's levels
are the release build's only verbosity control.

### 5.2 Debug builds only

Per-subsystem trace points, dynamic debug, kprobes, the function
tracer, the hung-task and soft-lockup detectors, the hard-lockup
watchdog, slab and object debugging, lockdep, the crash dump, and
whatever of KASAN/KFENCE is feasible in Rust.

### 5.3 Mapping of the existing instruments

Each existing file and each scattered instrument gets one verdict,
recorded in docs/development/dfx-align-plan.md:

| verdict | when | example |
|---|---|---|
| replaced | a facility of §5 does the same job | the local hex printers, by dynamic debug |
| folded in | no facility covers it, but the observation is worth keeping | a watch on "task parked and not relinked" becomes a `sched` trace point and a check in user space |
| deleted | its hunt is closed | the instruments already retired in the dfx-migrate rounds 4/4b/5 |
| kept as a facility | it is a detector in its own right | `softlockup`, `hung_task` |

## 6. Gates

- `scripts/debug_gate.py`: no instrument marked as one appears in a
  release build (checked on the release ELF's symbol table); no
  writer outside `printk.rs`, `console.rs` and the panic path writes
  to the console directly; no trace point in the `rux` group without
  a verdict from §5.3; no trace point without a call site.
- The trace-point list is compared with a checked-in copy of the
  reference's list per group; a general point the reference has and
  this kernel lacks is reported.

## 7. Order of work

By how many investigations each item would have shortened.

1. **Wire the page-fault points** and compare the trace-point groups
   with the reference's; declare what is missing.
2. **Dynamic debug**: every diagnostic print becomes a site switched
   by a control file; the printers of §3.3 are replaced; the raw
   writers go through the log buffer.
3. **Release gate**: §6's first two checks land; the instruments
   that are debug-only are compiled out of release. What that costs
   or saves is measured and reported.
4. **Adjudicate the `rux` group and the scattered instruments**
   (§5.3), subsystem by subsystem.
5. **tracefs control files** to the reference's set, so the points
   can be armed, filtered by pid, and read from user space the way
   the reference's tools expect.
6. **kprobes** on the core's functions.
7. **Function tracer, lockdep, hard-lockup watchdog**, then the rest
   of §5.2 as their own items.

Each item is a lane with its own gate, and each lands with the
number it changed: the line count it removed, or the investigation
step it made unnecessary.

## 8. State on main, measured (2026-11-27, port assessment)

All numbers and paths in this section were measured on main
(commit 3363d5160) on 2026-11-27 by the dbg-arch lane. They
supersede §3's rows where the two differ.

### 8.1 Layout deviations

- There is no separate debug crate on main. The debug subsystem is
  the in-tree module `kernel/src/dfx/` (39 files, 19,754 lines) plus
  the trace-event framework `kernel/src/trace/` (`mod.rs` 4,007
  lines, `files.rs` 630 lines). §4's target layout adopts this.
- The unsafe consolidation is DONE on main, ahead of the design's
  assumption: `kernel/src/dfx/unsafe.rs` (1,202 lines) is the one
  audited unsafe file of the subsystem (module name kept as
  `forensics_edges` for call-site stability; `dfx/mod.rs:54-65`),
  and every hunt/diagnostic file carries its own
  `#![forbid(unsafe_code)]` (`dfx/mod.rs:43-49`). The hunt modules'
  absorbed raw accesses joined the same INV families here.
- The bespoke `dfx=` switch table is FROZEN at six permanent
  switches (kernel/src/dfx/switches.rs:70-81: `claiminject`,
  `oncpuinject`, `scribblepark`, `scribblepid1`, `scribblesweep`,
  `wildwatch`) — fault injectors, gdb-park actions and the one active
  detector whose arming is state mutation. New observability goes
  through tracepoints (observability policy of 2026-11-02); the old
  hunt tokens were retired into the unified trace framework in the
  dfx-migrate rounds 4/4b/5 with no compatibility aliases.

### 8.2 Gap table (main vs the design)

| facility | main state (2026-11-27) | where |
|---|---|---|
| log buffer with levels | present; persistent `/var/log/kmsg` via the klogd kernel thread | `kernel/src/printk.rs`; wired at `kernel/src/lib.rs:988` |
| trace-event framework | present: 109 events in 17 groups; 60 of them in the hunt-named `rux` group | table at `kernel/src/trace/mod.rs:361+` |
| events with no call site | NONE: all 109 declared events have live call sites (checked 2026-11-27 over both call forms, the `EVENT_X.armed()`+`record()` form and the generated `trace_<name>()` form; the §3.1 defect of the 2026-11-25 tree was fully closed before the port) | `kernel/src/trace/mod.rs` |
| page-fault points | WIRED on main (the §3.1 defect of the 2026-11-25 tree does not apply): user/kernel classification emitted from all three arch page-fault paths | `kernel/src/arch/unsafe.rs:2396` (riscv64), `:13630` (x86_64), `kernel/src/arch/aarch64/trap.rs:373` |
| tracefs control surface | present, near-complete reference set: `tracing_on`, `trace`, `trace_pipe`, `available_tracers`, `current_tracer`, `available_events`, `set_event`, `buffer_size_kb`, `snapshot`, `options/`, `events/<group>/<event>/{enable,filter,id,format}`; `trace_event=` boot parameter | `kernel/src/trace/files.rs` (630 lines); boot arming at `kernel/src/lib.rs:968` |
| debugfs instrument knobs | `/sys/kernel/debug/dfx/<switch>` Y/N files + the `provoke-oops` LKDTM-style fault injector | `kernel/src/dfx/mod.rs:222-314` |
| dynamic debug | FACILITY CORE LANDED (dbg-arch lane, 2026-11-27): every `pr_debug!` call site is a run-time-switchable site — 175 sites generated from the source tree, `/sys/kernel/debug/dynamic_debug/control` lists and arms them with the reference's query language (`file`/`line`/`format` selectors, `+p`/`-p`/`=p`; `func` queries rejected — sites carry no fn name). Sites default off; fire cost when off is two atomic loads and a branch; the module compiles out of release (0 symbols in the release x86 ELF vs 187 in debug). The printers replacement (§3.3) remains a per-subsystem campaign | `kernel/src/dfx/dyndbg.rs`, `kernel/build.rs emit_dyndbg_sites`, `kernel/src/printk.rs pr_debug!` |
| kprobes | MISSING (design item 6) | — |
| function tracer | MISSING; `syscost` (kernel/src/dfx/syscost.rs, 2,309 lines) samples syscalls instead (design item 7) | — |
| sysrq | richer than the 2026-11-25 tree: full command table through a-z plus 0-9 loglevel (`b` reboot, `c` crash, `d` locks, `e`/`i` signals, `f` OOM, `l` per-CPU stacks, `m` meminfo, `o` poweroff, `p` regs, `s` fs sync, `t` taskdump, `w` blocked tasks; `k n q r u v x y z` named stubs), via `/proc/sysrq-trigger` | `kernel/src/fs/procfs/sysrq.rs` (289 lines) |
| task dump | present | `kernel/src/dfx/taskdump.rs` (1,742 lines); sysrq-t + debugfs |
| hung-task detector | present AND live on main: khungtaskd kthread started in the late-boot slot (after secondaries online) | `kernel/src/dfx/hung_task.rs` (323 lines); started at `kernel/src/lib.rs:1045` |
| soft-lockup detector | present, initialized from `dfx::init()` | `kernel/src/dfx/softlockup.rs` (257 lines); `kernel/src/lib.rs:948` |
| hard-lockup watchdog | MISSING (design item 7) | — |
| RCU stall detection | no dedicated detector | — |
| WARN/BUG with a stack | macros exist (`warn_on!`, `warn_on_once!`, `bug_on!`, `bug!`) with the Linux-shaped report (cut-here, file:line, condition, CPU/PID, stack, taint) — but ZERO call sites outside the dfx module itself; 15 bare `dump_stack()` calls remain in the tree; rate limiting = once-per-callsite only (`warn_on_once!`), no rate-limited `warn` | macros: `kernel/src/dfx/mod.rs:331-381`; report: `kernel/src/dfx/bug.rs`; bare calls: 15 sites under `kernel/src/` |
| slab debugging | `/proc/slabinfo` present; no SLUB debug flags, no object debugging | `kernel/src/fs/procfs/mod.rs` |
| lockdep | MISSING (design item 7) | — |
| KASAN/KFENCE | MISSING | — |
| crash dump | `pstore` keeps the last panic's log in reserved RAM (`/sys/fs/pstore/console-ramoops-0`); non-fatal Oops path with report + task-death policy; no memory image | `kernel/src/dfx/pstore.rs` (333 lines), `kernel/src/dfx/oops.rs` (273 lines) |
| kallsyms | `/proc/kallsyms` | `kernel/src/dfx/ksyms.rs` (137 lines) |
| backtrace facility | `dump_stack()`, `dump_regs()`, `dump_csrs()` | `kernel/src/dfx/backtrace.rs` (319 lines) |
| taint | kernel taint bitmask | `kernel/src/dfx/taint.rs` |
| release gate | GATE SCRIPT LANDED (dbg-arch lane, 2026-11-27): `scripts/debug_gate.py` implements the §6 checks (report mode default; `--strict` enforces). Baseline measurement on the release x86_64 ELF of this tree: **151 dfx instrument symbols survive in release** (the compile-out is per-instrument future work); **26 files** write the console outside the log-buffer allowlist; **60** hunt-named `rux:` points carry no §5.3 verdict; **111/111** declared events have call sites (always enforced, green). Isolated feature gates (`dfx-taskdump-bt`, `dfx-futex-trace` in `kernel/src/dfx/taskdump.rs`) predate the gate | `scripts/debug_gate.py` |
| boot-time switches | `trace_event=` (canonical arming) + the frozen 6-switch `dfx=` table (§8.1) + the retired-token compat arms (`hilogcensus=1`, `spinwatch=1`) + per-instrument cmdlines (`syscost=1`, `fsw=1`, `mmprof=1`, …) | `kernel/src/trace/files.rs`, `kernel/src/dfx/switches.rs`, `kernel/src/lib.rs:950-967` |

### 8.3 Trace-point group comparison with the reference (item 1, second half)

Main's 17 groups against the reference kernel's general set. Groups
present with wired general points: `sched` (9), `irq` (2:
irq_handler_entry/exit), `block` (2), `raw_syscalls` (2), `ext4` (7)
+ `jbd2` (2), `binder` (5), `net` (5: udp_deliver, udp_wake,
lo_xmit, sock_wait, pkt_drop), `kmem` (4: kmalloc, kfree,
mm_page_alloc, mm_page_free), `oom` (mark_victim), `signal`
(signal_generate), `printk` (console), `exceptions` (2:
page_fault_user/kernel), `input` (4), `vmscan` (1:
mm_vmscan_lru_shrink_inactive), `timer` (1: itimer_arm).

General reference points with no counterpart declared on main:
`timer` expiry (timer_expire_entry/exit — the §3.1 note stands:
itimer_arm is the group's only member), `irq` softirq
(softirq_entry/exit/raise), `rcu`, `workqueue`, `compaction`,
`migrate`, `thermal`, `power`, `filemap`, `percpu`. Per §6's gate
rule a point is declared only together with its call site, so these
become declare+wire pairs in the order the investigations need them,
not a bulk import.

### 8.4 Adapted order of work, with status

| item (§7) | status on main, 2026-11-27 |
|---|---|
| 1. page-fault points + group comparison | page-fault wiring: DONE (pre-port, all three arches). Call-site coverage: 109/109 events wired (pre-port). Group comparison: DONE (§8.3); first declare+wire pair (timer expiry) landed by the dbg-arch lane |
| 2. dynamic debug | FACILITY CORE LANDED by the dbg-arch lane (site table + control file + macro rewiring, release compile-out verified); the printers replacement (§3.3) is a per-subsystem campaign |
| 3. release gate | GATE SCRIPT + MEASUREMENT LANDED by the dbg-arch lane (§8.2's baseline: 151 release instrument symbols, 26 raw-writer files, 60 unadjudicated rux points); the compile-out and the printer-to-log-buffer conversion are per-subsystem work behind the script's verdicts |
| 4. adjudicate the `rux` group | OPEN, campaign-scale: 60 `rux:` events, subsystem by subsystem, one verdict each into docs/development/dfx-align-plan.md |
| 5. tracefs control files | LARGELY DONE (pre-port): the reference control set of §8.2 exists; remaining gap is pid filtering (the `filter` files carry the standard "none" note, no filter engine) |
| 6. kprobes | OPEN |
| 7. function tracer, lockdep, hard-lockup watchdog | OPEN, in that order |
