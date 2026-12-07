# Debug subsystem — Linux alignment matrix (current state), gap list, and plan

> Status: authoritative inventory of what the debug subsystem IS today,
> driving the alignment execution lanes (2026-11-27 user directive: the
> debug subsystem must fully align with Linux — every feature matching
> the reference kernel's shape, all bespoke ad-hoc debug code deleted,
> all debug code release-gated with zero release-performance impact).
>
> **This revision supersedes the 2026-11-27 matrix** (base 830da5bed).
> That matrix is half-obsolete: since then main landed kprobes/kretprobes
> + ftrace function/function_graph (dbg-active), eBPF Phase 1+2, the NMI
> hard-lockup detector + softlockup show_regs parity (nmi-watch),
> validated panic chains on every splat path (panic-chain), trace ring
> runtime resize + kmalloc call_site symbolization + events/header_page
> + x86/pat_memtype_list + /proc/[pid]/syscall + kptr/dmesg/sysrq
> sysctls (dbg-gaps/dbg-fill), the tracefs alias inode fix, the debug
> config-fragment mechanism (dbg-config), and the 19-module
> homegrown-instrument deletion (dbg-delete).
>
> Base: `origin/main` @ 2b479383f (2026-12-02). All `file:line`
> references are against that tree; re-verify before editing.
>
> Method: audit of the RUNNING tree, not the old doc. Every facility
> below was (a) confirmed in source and (b) driven on one DEBUG=1
> x86_64 KVM validation boot — the files claimed to exist exist on the
> boot that was run (Appendix A cites the commands and outputs;
> `run/audit-cmds.txt` is the driver script, `run/audit-x86-debug.log`
> the serial capture).

## §0 Layer inventory (what exists today)

| Layer (reference) | Rux today | State |
|---|---|---|
| Kconfig/.config (build-time facility existence) | `Kernel.toml` debug feature domain: 29 `enable_debug_*` keys, all default `false` (`Kernel.toml:228-384`); config fragments `kernel/configs/{debug,drill-dlspin,drill-grq,drill-hardlockup,drill-softlockup}.toml` merged by `kernel/build.rs` (the `merge_config.sh` analogy; `DEBUG=1` selects debug.toml, `DRILL=<name>` appends a drill fragment); compile-out Cargo features armed by `build/Makefile DEBUG_FEAT` | ALIGNED mechanism, armed |
| `/proc/config.gz` (kernel self-knowledge) | `kernel/src/fs/procfs/configgz.rs` — full effective-config render (Kernel.toml + fragments + build/.config overlay, kconfig-style `CONFIG_*` lines) + hand-maintained LTP `tst_kconfig` block; gzip-STORED wrap | ALIGNED (delta §3-6) |
| Boot params (pre-init) | reference-shaped: `loglevel`, `panic`, `oops=` (panic seeding), `trace_event=`, `ftrace=`, `trace_buf_size=` (`trace/files.rs:664-742`); Rux-only: `dfx=` (2 behavior injectors, `debug/switches.rs`), `panicdrill=` (`debug/panicdrill.rs`) | ALIGNED + 2 documented extras (§2) |
| Sysctls (runtime tuning) | `kernel.printk` 4-value, `printk_devkmsg`, `dmesg_restrict`, `kptr_restrict`, `sysrq`, `watchdog`, `watchdog_thresh`, `nmi_watchdog` (x86_64), `hung_task_timeout_secs`, `hung_task_panic`, `tainted`, `panic_on_oops`, `core_pattern`, `perf_event_paranoid`, `perf_max_sample_rate`, `perf_cpu_time_max_percent`, `perf_event_mlock_kb`, `sched_schedstats` (`fs/procfs/sysctl.rs`) | mostly ALIGNED; gaps §1 |
| tracefs (runtime observability/injection) | `kernel/src/trace/` (5,238 lines): 113 static events (64 `rux:`, 49 standard-shaped) + dynamic kprobe events + ftrace pseudo-events; the reference file set including `kprobe_events`, `available_filter_functions`, `set_ftrace_filter/notrace`, `options/`, `events/header_page`, `per_cpu/cpuN/*`, `snapshot`, `set_event_pid`, `trace_marker` (`trace/files.rs`); tracefs+debugfs alias at both `/sys/kernel/tracing` and `/sys/kernel/debug/tracing` (`fs/mount.rs:545-600`) | ALIGNED core; engine gaps §1 |
| debugfs (runtime knobs) | `kernel/src/fs/debugfs.rs` (reference conventions incl. bool Y/N); content: `kprobes/{list,blacklist}`, `x86/pat_memtype_list`, `tracing` alias, `dfx/*` switch knobs (§2), `ruxdbg/bugdrill` (§2) | ALIGNED FS; content §2 |
| procfs per-pid | `/proc/[pid]/{stat (real wchan),status,maps,smaps,stack,wchan,syscall,schedstat,comm,cmdline,environ,oom_score,oom_score_adj,cgroup,attr/*}` (`fs/procfs/pid.rs:666-760`) | ALIGNED (stack/wchan/syscall landed) |
| panic/die path | validated fp-chain walk (`debug/backtrace.rs` walk_frames_validated) wired into panic/oops/KERNPANIC/softlockup/REMOTE-BT on all three arches; `panicdrill` three synthetic shapes x6 boots self-name chains zero gdb (panic-chain lane, 1a4f/eb8f/d07ec1882); x86_64 softlockup prints the tick's interrupted register frame (show_regs parity, `debug/softlockup.rs:279-292`) | ALIGNED (register §V) |
| kdump/kexec | `sys_kexec_load`/`sys_kexec_file_load` ENOSYS stubs; no crashkernel reserve, no `/proc/vmcore` | MISSING §1.3 |
| kgdb | absent (a past gdbstub was lane-local, never merged) | MISSING §1.3 |
| eBPF | `kernel/src/bpf/` (3,924 lines): bpf(2) (6 cmds), HASH+ARRAY maps, interpreter+verifier, BPF_PROG_TYPE_TRACEPOINT + _KPROBE, perf_event_open attach + PERF_EVENT_IOC_SET_BPF; `enable_bpf = true` (config, not debug-gated — reference CONFIG_BPF is default-y) | ALIGNED Phase 1+2; Phase 3 §1.3 |

The `kernel/src/debug/` directory (35 files, ~17k lines excluding the
generated ksyms table) holds the detectors/dumpers and the merge-gate
instruments; the frozen `dfx=` switch table (`debug/switches.rs`) is
down to 2 behavior injectors. The 2026-11-28 delete sweep (dbg-delete,
9e1fe53d6) removed 19 modules / 12,730 lines.

---

## §1 MISSING (缺)

Reference facilities absent in Rux, each with the reference shape,
evidence of absence in THIS tree, a proposal, and a priority.

### 1.1 Quick fills (each ≤ 1 day)

| # | Facility | Reference shape | Evidence of absence | Proposal | Priority |
|---|---|---|---|---|---|
| Q1 | Per-event filter expressions | `events/<g>/<e>/filter` runs a predicate engine over declared fields (`echo 'field==x && field2!=y' > filter`); matches gate record emission | WAS: files served `"none"`, every write EINVAL | **LANED (dbg-fill2, trace/filter.rs)**: the events.rst §5 grammar subset — numeric `== != < <= > >= &`, string `== != ~` (glob), `&&`/`||`/parens/`!`, reference err_text error renders (`parse_error:` + caret in the read-back, write EINVAL, old filter keeps running), `0` clears, group filters install per member. Fields resolve on the PACKER slot model; common_pid from the record pid, common_type = event id, common_flags/preempt_count not filterable (documented subset). Fire path: one relaxed armed-count load when no filter exists; the predicate walk only for filtered events' records. Dynamic kprobe events carry the same file (numeric subset). Boot evidence: Appendix E.3 | DONE |
| Q2 | `hung_task_warnings` sysctl | number of hung-task reports before the detector goes silent (`kernel.hung_task_warnings`, default 10) | WAS: no `warnings` in `debug/hung_task.rs` | **LANDED (dbg-fill2)**: AtomicI64 budget (default 10, -1 unlimited, floor -1), consumed per report, sysctl write resets; the panic policy and since-reset run regardless of budget (reference suppression semantics). Boot evidence: Appendix E.3 | DONE |
| Q3 | `softlockup_panic` sysctl | `kernel.softlockup_panic` (0/1) — report then panic instead of continuing | WAS: report path ended at taint | **LANDED (dbg-fill2)**: 0/1 knob beside hung_task_panic; the escalation fires AFTER report + taint, the reference's report-then-policy ordering (its panic message class `softlockup: hung tasks`). Boot evidence: Appendix E.3 | DONE |
| Q4 | `unprivileged_bpf_disabled` sysctl file | `/proc/sys/kernel/unprivileged_bpf_disabled` (write-once; 2 = disabled-and-locked in modern configs) | WAS: policy fixed-on in code, no sysctl file | **LANDED (dbg-fill2)**: serves the constant 2 (the honest self-description of the fixed CAP_BPF/CAP_SYS_ADMIN policy — disabled AND locked), writes EPERM. Plus the sibling the mission named: `/proc/sys/kernel/bpf_stats_enabled` — live 0/1 toggle feeding per-program `BpfProgStats {run_cnt, run_time_ns}` accounting at the interp entry (one relaxed knob load when off); the userspace readout (BPF_OBJ_GET_INFO_BY_FD run stats) is the documented Phase-3 delta. Both register only under enable_bpf. Boot evidence: Appendix E.3 | DONE |
| Q5 | orphaned `rux:` event declarations | n/a (this is the delete-side of alignment — the catalog must be honest) | WAS: 13 `rux:` events declared with ZERO live emitters (Appendix B list) | **LANDED (dbg-fill2)**: the 13 declarations deleted after re-verifying each orphaned in-tree against the declaration triple; 113 → 100 events (boot: available_events renders 100 rows, the 13 names grep-empty — Appendix E.3) | DONE |
| Q6 | `zoneinfo` | `/proc/zoneinfo`: per-zone free/min/low/high/watermark boost + per-stat rows | WAS: ENOENT | **LANDED (dbg-fill2)**: procfs/vmstat.rs generate_zoneinfo — the zoneinfo_show_print shape (pages free/boost/min/low/high/spanned/present/managed from the zone watermarks, per-zone stat rows, node_unreclaimable/start_pfn trailer; promo/cma/protection/pagesets omitted-not-faked, module doc states it). Boot evidence: Appendix E.3 | DONE |
| Q7 | `/proc/pressure` (PSI) | `/proc/pressure/{cpu,memory,io}` with avg10/avg60/avg300 + total; `kernel.psi=` boot toggle; stall tracking in the wait paths (`Documentation/accounting/psi.rst`) | grep over the whole tree: no PSI anywhere (word-boundary; not even a stub) | stall accounting hooks in the scheduler wait/memstall/io-wait paths behind a boot-time-off default; the file family renders the exponential averages. MUST follow the merge-gate rules: armed-off by default, one relaxed update per stall event, measured before merge | P2 (feature) — Phase B |
| Q8 | slabinfo real rows | `/proc/slabinfo` v2.1 with one row per cache (name, active/num objs, objsize, objperslab, pagesperslab, tunables, slabdata) | stub with the header only (`fs/procfs/mod.rs:2969-2977`, boot confirms zero cache rows) | small_alloc/slab class stats exist internally (allocwatch reads them) — render them as cache-shaped rows. The allocator is not SLAB; row semantics map class→cache 1:1. Keep the file when empty | P2 — Phase B (needs allocator stat plumbing sign-off from the mm guardians) |
| Q9 | `trace_options` (compat alias) | deprecated single-file form of `options/` (read = `<name>`/`no<name>` per option; write sets/clears one) | WAS: ENOENT | **LANDED (dbg-fill2)**: files.rs renderer/writer over the SAME trace::OPTIONS table options/ serves (the surfaces cannot drift); unknown names EINVAL. The common reference options outside our table (print-timestamps, latency-format, stacktrace, ...) are NOT added as accepted-but-inert entries — omitted-not-faked stands. Boot evidence: Appendix E.3 | DONE |
| Q10 | `saved_cmdlines`/`saved_tgids` | pid→comm map so ring records resolve comms at render time (`echo sleep 100 > ...` traces show `sleep-123`) | absent (boot: ENOENT); records that carry comm inline (sched_switch) render it; syscall/kmem records print raw pids | 32-slot comm map updated on fork/exec/exit events (the sched events already carry comm); render consults it | P3 |
| Q11 | `tracing/error_log` | last N tracefs parse errors with timestamps (`echo garbage > events/.../filter` logs there) | absent (boot: ENOENT) | ring of strings fed by set_event/kprobe_events/filter write parsers | P3 (pairs with Q1) |
| Q12 | `trace_marker_raw` | binary variant of trace_marker (raw record, no text render) | absent (boot: ENOENT) | trivial once a binary record path exists — see S4 (ring layout); hold until then | P3 |
| Q13 | `set_ftrace_pid`, `tracing_cpumask`, `free_buffer`, per-cpu `snapshot`/`snapshot_raw`, `instances/<name>/` | the remaining reference tracefs file set (per-tracer pid filter; cpu mask; ring teardown; per-cpu snapshot views; multi-instance buffers) | absent by design (files.rs comments name them as omitted-not-faked; boot confirms ENOENT) | per-cpu snapshot views + tracing_cpumask are small; instances is a real feature (buffer set × N — needs the instance registry); set_ftrace_pid rides the kprobe/ftrace hit handler | P3 each; instances Phase C |
| Q14 | printk caller / timestamps shape | `CONFIG_PRINTK_CALLER` adds `cpu,caller-id` to each record; records carry monotonic timestamps | records carry a timestamp (`printk.rs:76`) but no caller-id field, and the console prefix does not render one | add the caller field behind a config key (compile-out class) | P3 |
| Q15 | `kptr_restrict` on `%pK` | `%pK` printf specifier masked by the sysctl (kallsyms masking landed; the specifier did not) | `/proc/kallsyms` masks (`fs/procfs/kallsyms.rs:38-45`, boot verified both states) but the `%pK` format path in printk does not consult `ksyms::addresses_visible` | one branch in the format renderer | P3 (small; kallsyms masking carries the real-world load) |

### 1.2 Real features (days, not hours)

| # | Facility | Reference shape | Evidence of absence | Proposal | Priority |
|---|---|---|---|---|---|
| F1 | kprobe engine on aarch64 | the reference probes every arch | `trace/kprobe.rs` header: aarch64 is a compile-only shell (install returns EOPNOTSUPP; BRK trap routing + saved-PT_REGS-LR interception not wired; patches carry plen 0 → inert) — verified in source, and the dbg-active merge commit (1e0c4f9cf) names the port as pending | port the BSR engine: BRK exception routing in `arch/aarch64/trap.rs`, prologue decode classes for the aarch64 instruction set, return-address interception. The ftrace function tracers ride the same engine — they come back with it | **P2** |
| F2 | eBPF Phase 3: JIT + map/helper breadth | JIT to host code (x86_64/riscv64 emitters), BPF_MAP_TYPE_{PERCPU_HASH,PERCPU_ARRAY,RINGBUF,HASH map conflicts}, helper breadth (trace_printk, current_comm, probe_read kernel-side...), `unprivileged` socket filters | interpreter only (`bpf/interp.rs`); 5 helper ids (`bpf/uapi.rs:185-193`); 2 map types (`bpf/map.rs`); no JIT files | measurement-gated per the mission: JIT only if interp shows up in a real profile; ringbuf map type is the high-value piece (perf-side consumption) | P3 (JIT measured-gated); ringbuf P2 |
| F3 | perf_event breadth | hardware/PMU events (needs PMU), PERF_TYPE_BREAKPOINT, PERF_FORMAT_GROUP, freq-mode sampling above tick rate, inherit, sample_regs | software subset + TRACEPOINT + KPROBE types (`perf/mod.rs:90-100`, boot-armed by the bpf attach path); freq coalesces to tick rate (documented `perf/mod.rs:25-28`); no PMU on any arch (QEMU virt) | PERF_FORMAT_GROUP + BREAKPOINT type are host-doable; PMU events are Phase C (vPMU passthrough). Documented tick-rate delta stays (S-diff row) | P2 (FORMAT_GROUP + BREAKPOINT), C (PMU) |
| F4 | more ftrace tracers | irqsoff/preemptoff/ preemptirqsoff, wakeup/wakeup_rt, hwlat, tracers reading `tracing_max_latency`/`tracing_thresh` | `available_tracers` = nop function function_graph only (boot verified) | irqsoff/preemptoff first (the IF=0 span instrumentation already exists in the syscost/dfx domain — re-express as a tracer with tracing_max_latency); wakeup rides sched events; hwlat is self-contained | P3; each tracer is a feature |
| F5 | event-coverage backlog | ~1,000+ events in ~90 groups | 113 static: 53 standard-shaped (16 groups) + 60 `rux:` (25 alive, 35 orphan → Q5). Standard-group deltas unchanged from the old matrix's §1.2.1-3 and still accurate: block 2/~10, ext4 7/~90, jbd2 2/~10, irq 2/5 (no softirq entry/exit), kmem 4/12, vmscan 1/~15, timer 1 bespoke (`itimer_arm` vs upstream itimer_state/expire + hrtimer_*), net 5 bespoke names; whole groups missing: task, module, initcall, rcu, tlb, lock, cgroup, percpu, writeback, filemap, mmap, power, watchdog, sock/tcp/udp, x86_fpu, bpf, sunrpc | batch by subsystem; `task:task_newtask/rename` + `tlb:tlb_flush` + `irq:softirq_*` are the cheapest broadly-useful rows (P2); the net/timer renames to upstream event names stay RESHAPE P3 | P2/P3 backlog |
| F6 | dyndbg (dynamic debug) | `/proc/dynamic_debug/control` — per-pr_debug-site enable/format toggle | absent (grep dyndbg = 0); kernel prints are `pr_info!`/`pr_warn!` with no site table | site table generated at build (the ksyms pass precedent) keyed by call site; `pr_debug!` macro consults it; control file parses the reference grammar (`file func line flags`) | P2 — pairs with the release-gate story: pr_debug-class prints become a controlled surface instead of an ad-hoc family |
| F7 | `initcall_debug`, `debug`, `quiet` boot flags | standard log-level/init-timing boot knobs | grep: no consumer for any of the three | `debug`/`quiet` map to the console-level code path (trivial); initcall_debug needs initcall timestamps Rux does not collect (fold into F8) | P3 (debug/quiet), C (initcall timing) |
| F8 | initcall/bring-up timing infra | initcall_debug + `initcall` trace events name per-init-call durations | absent | the boot status table (`boot: cmd: ... [ok]` lines) is Rux's analog — timestamp each row and expose `initcall` events | P3 |
| F9 | `ftrace_dump_on_oops` | boot param + sysctl: dump the trace ring into dmesg/pstore on oops/panic | absent (grep = 0); pstore captures the panic text only | on panic/oops, when armed: render the ring through the panic printer (the ConsoleWriter per-line flush from the panic-chain lane is the sink) | P2 (the panic-chain lane built exactly the machinery this needs) |
| F10 | watchdog sysrq completeness | sysrq keyboard path, `g` (kgdb), `j` (thaw FIFREEZE) | trigger file covers the reference command set minus g/j (explicit not-supported lines, boot verified); no keyboard path (evdev wires nothing); `t`/`m`/`w`/`l` route to the debug detectors (correct) | keyboard SysRq needs console/keyboard combo handling (Phase C); `g` rides kgdb; `j` rides freeze/thaw | P3 |
| F11 | module symbols in kallsyms | `/proc/kallsyms` includes loaded-module symbols | kernel text only (`debug/ksyms.rs` — build-time table; module loader landed but does not register symbols) | module loader registers its symbol ranges into the ksyms index at load; kprobe symbol resolution inherits it | P3 |

### 1.3 Deep water / roadmap rows (no near-term plan; kept visible)

| # | Facility | Reference shape | Status |
|---|---|---|---|
| D1 | lockdep | CONFIG_LOCKDEP: runtime lock-order graph, `/proc/lockdep{,_stats,_chains}`, `lock:` events | absent (grep = 0). P0 of the lock-typing work (typed lock keys D-11) landed compile-time ordering, not the runtime graph. Roadmap row |
| D2 | lock_stat | CONFIG_LOCK_STAT: `/proc/lock_stat` | absent. Roadmap row |
| D3 | KASAN/UBSAN/KCSAN | sanitizer instrumentation | absent; Rux's audited-unsafe regime + the out-of-band guards (BUDDY_IN_USE etc.) cover the memory-corruption classes today (safety-and-performance.md §2). Roadmap row |
| D4 | kdump/kexec | `crashkernel=` reserve, kexec_load, `/proc/vmcore`, purgatory | syscalls are ENOSYS stubs (`syscall/process.rs:4139`); prerequisite subsystem of its own. Roadmap row |
| D5 | kgdb | KGDB over serial (gdb remote protocol), sysrq-g | absent. Roadmap row |
| D6 | ORC unwinder | ORC tables unwind without frame pointers | absent; the validated fp-walk (panic-chain) covers every splat path and frame pointers are on by default. ORC matters only if -fomit-frame-pointer builds arrive. Roadmap row |
| D7 | PMU/perf hardware events | vPMU passthrough | absent (QEMU virt has no usable vPMU today). Roadmap row |
| D8 | hardlockup on riscv64/aarch64 | NMI-based detector on every arch | absent BY ARCHITECTURE — no architectural NMI delivery on riscv64/aarch64 QEMU virt; documented as D-ARCHNMI-1 in design-divergences.md; the x86_64 detector is the full facility (cross-NMI watchdog, watchdog_thresh coupling, drill). The sysctl honestly reads 0 on those arches (no silent fake). HONEST DIVERGENCE, not a gap to force |
| D9 | slab slub_debug poison/red-zones | `slub_debug=` boot param semantics | absent; the out-of-band guard family (BUDDY_IN_USE, metawatch) serves the audit role. Roadmap row |

---

## §2 EXTRA (多)

Rux facilities with NO reference counterpart. Each carries a verdict:
**KEEP** (justified divergence — the D-number discipline applies,
`docs/architecture/design-divergences.md`) or **DELETE** (homegrown
residue). The dbg-delete round removed 19 modules (12,730 lines,
9e1fe53d6); what remains ungated or under-gated is called out.

### 2.1 KEEP rows

| # | Facility | What it is | Gate status | Verdict |
|---|---|---|---|---|
| E1 | `dfx=` switch table + `/sys/kernel/debug/dfx/*` knobs | 2 behavior injectors only (`claiminject`, `oncpuinject` — scheduling-wedge reproducers that CHANGE kernel behavior; no tracepoint form possible, `debug/switches.rs:1-40`) | armed only by explicit `dfx=` cmdline; debugfs knobs Y/N always present (tiny) | **KEEP** — fault injection class (the reference's own probe/fail-injection analog lives outside mainline too). The frozen table must not grow (observability policy). Document as a D-number entry (injectors class) — pending |
| E2 | `debug/bugdrill.rs` + `/sys/kernel/debug/ruxdbg/bugdrill` | synthetic planted-bug target proving the kprobe localization rig end-to-end | `debug-active` Cargo feature — compiled OUT of release builds | **KEEP** (CONFIG_TEST_* analog: self-test injectors exist upstream behind default-n configs) |
| E3 | `debug/panicdrill.rs` + `panicdrill=` boot param | three synthetic panic shapes grading the panic-chain bar (deep/epoll/put) | armed ONLY by the boot param; inert otherwise; zero-cost when absent | **KEEP** — drill class; P3 RESHAPE candidate: move to a `drill-panicdrill.toml` fragment so ALL drills share the DRILL= config discipline (today it is the one debug boot-flag survivor) |
| E4 | `debug/bootsample.rs` | boot-window tick sampler writing /data/perf.data | `debug-bootsample` compile-out; window value 0 = compiled but idle; release carries none | **KEEP** (gated) |
| E5 | `debug/dlspin.rs` bundle | spinlock-deadlock last-gasp: holder peek, cross-CPU stack twin, spinpanic escalation | `debug-dlspin` compile-out; panic policy keys stay OFF in every profile | **KEEP** (D-31 landed) |
| E6 | merge-gate instruments: syscost, fsw, filerd, cctx, unixrd, forkprof, mmprof, allocwatch, memwatch, ledger, mmforensics, driftwatch, metawatch, lostpark, monowatch, taskdump | the Tier-1/2 perf-gate vehicles and guarded-domain guardians (§1.7 of the previous matrix — that classification stands) | all config-keyed (`enable_debug_*`, default OFF, `Kernel.toml:332-366`); the measured-zero exemption class carries its merge-gate bands | **KEEP** — each is the named guardian of a merge-gate domain; reshape-to-tracepoint direction per module over time (the dfx-migrate ledger tracks it) |
| E7 | `sched/wakewatch.rs` + `sched/sched_ev.rs` (GRQ one-word ring) | wake→pick latency forensics + the GRQ no-print-rule evidence ring | event-gated + GRQ-critical-section rule | **KEEP** (gate: the WAKE-REFUSED census and the GRQ span band are Tier-1 rows) |
| E8 | `debug/hardconsole.rs` | irqsafe raw console writers the NMI splat needs | always compiled (support file, no surface) | **KEEP** |
| E9 | `kernel/src/cov.rs` (+COV=1 build mode) | whole-kernel coverage profiling build variant | separate build profile, never shipped | **KEEP** (build-time instrument) |
| E10 | kprobe BSR engine, ftrace enable-time patching, REMOTE-BT IPI | mechanism-internal divergences (user-visible contracts match the reference) | D-33 / D-34 landed; REMOTE-BT documented at INV-ARCH-IPI-25 | **KEEP** (D-numbered; listed here because a reader auditing "extras" must find them — they are mechanism, not surface) |

### 2.2 DELETE rows

| # | Facility | Evidence | Verdict |
|---|---|---|---|
| X1 | 13 orphaned `rux:` event declarations | zero emitters under BOTH patterns (Appendix B list); post-dbg-delete residue | **DELETED (dbg-fill2, Q5)** |
| X2 | `/proc/filerd` procfs node | WAS: registered UNCONDITIONALLY — the one procfs node with no reference counterpart that a release build exposes | **RESHAPED (dbg-fill2)**: new `enable_debug_filerd` key (default OFF, debug domain) → `DEBUG_FILERD`; the node registers only under it; debug.toml arms it for DEBUG=1 boots. Release boot: ENOENT; debug boot: renders (Appendix E.3) |
| X3 | dead `dfx=` tokens | four tokens (`thpark`, `syncguard`, `syncwatch`, `pctlmon`) name instruments whose probe bodies no longer exist (switches.rs RETIRED note) | **DELETE P3** — they are already refused at parse ("unknown switch"); only the comment survives. Cosmetic honesty |
| X4 | stale comments/links in `debug/mod.rs` | `debug/mod.rs:185-187` still says "hung_task detector is deferred... Enable after testing. `// hung_task::init();`" — it IS started (lib.rs:1058, config-gated); `softlockup::init()` is called TWICE in `init()` (once unconditional at `:176`, once config-gated at `:182-184` — the unconditional call arms the detector on EVERY boot, contradicting the `enable_debug_softlockup` release gate this same file documents) | **FIX (done in this lane)**: the unconditional call removed (release-gating violation — see Appendix C); the stale comment updated. This is the one under-gating finding of the audit |

---

## §3 SHAPED DIFFERENTLY (形异实同 / 实异)

Facilities present in both, with different shapes. Verdict per row:
**DOCUMENT** (keep the divergence, record it — the D-number discipline)
or **ALIGN** (the reference contract is user-visible; minimal fix).

| # | Surface | Reference shape | Rux shape | Verdict |
|---|---|---|---|---|
| S1 | kprobes engine | int3 patch + out-of-line single-step buffer (needs an x86 length decoder + relocation classifier) | breakpoint-step-rearm: original instruction executes AT ITS TRUE ADDRESS; riscv64 simulates prologue classes, unsupported instructions refused at install (the reference's blacklist class) | **DOCUMENT** (D-33 landed). User-visible contract (kprobe_events grammar, records, blacklisting class) matches |
| S2 | ftrace function patching | all mcount sites NOP-patched at boot, filtered at runtime | batch breakpoint patching over the filtered symbol set at tracer-ENABLE (no -pg build step) | **DOCUMENT (D-34 landed) + KNOWN ISSUE (this audit).** Deltas with user-visible shape: graph leaves render as `func() {` + `} dur` pairs (no leaf collapse); per-hit cost 2 traps + 2 pokes. **The 2026-12-02 audit found the x86_64 tracer ARM unstable on SMP and it stays KNOWN-ISSUE after this lane's fixes** — evidence trail in Appendix C: (1) phantom low-LMA boot-block rows in the ksyms table (`_start` @ 0x10000c) — FIXED (gen-ksyms floor); (2) unclaimed fresh int3s under peer-CPU load (`marked=false byte@addr=0xcc`) — claim/retire windows narrowed (mark-before-poke, claim-keeps-mark, disable restore-first, capacity 65536 ≥ 34,158 symbols, mark-failure skips the poke) but the tracer still destabilizes within seconds of arming under shell load (third signature: `#GP in kernel mode` on a user rip during the step storm); (3) root cause per the reference's own design: batch cross-core text modification needs a stop_machine/text-poke-sync protocol and the per-hit step storm on hot functions needs it too — **Phase B proposal, not a same-lane fix**. The reference's recommended workflow (set_ftrace_filter to a narrow set on a quiet system, single-CPU or filtered drills — how the dbg-active lane validated it) is what the drill rigs should use until Phase B lands. The FILE surface (current_tracer/available_filter_functions/set_ftrace_filter grammar) audits clean |
| S3 | `set_event_pid` matching | pid list matches task pid (tid) exactly | matches tid OR tgid — one service tgid captures its whole process tree | **DOCUMENT** (D-28 landed) — deliberate, strictly more useful for service-tree capture; the file/grammar shape matches |
| S4 | ring-buffer layout | variable-length sub-buffers, binary record format (trace-cmd parses it via events/header_page) | fixed-slot rings; header_page generated from the actual (fixed-slot) layout — the binary-consumer contract is the fixed-slot shape, not the reference's | **DOCUMENT** (header_page content states it); P3 decision: if trace-cmd binary compat becomes a goal, this is the one structural change required |
| S5 | snapshot | per-CPU buffer swap; `per_cpu/cpuN/snapshot` + `snapshot_raw` | one global saved buffer (copy-out + live restart) | **ALIGN P3** (per-cpu views, Q13) — the global swap semantics are a subset and honest about it |
| S6 | `/proc/kallsyms` names | verbatim symbol strings | demangled Rust v0 names (the demangled name IS the name; the file header argues this, `fs/procfs/kallsyms.rs:33-35`) | **DOCUMENT** — Rust kernels have no unmangled form a C reader would prefer; masking behavior matches kallsyms_show_value |
| S7 | `/proc/config.gz` content | the verbatim .config the kernel was built with | the EFFECTIVE resolved config (Kernel.toml + fragments + overlay) rendered as kconfig lines + the LTP kconfig block | **DOCUMENT** (file header states both blocks). Stricter than the reference: the served text is what the running build actually resolved |
| S8 | klogd ownership | kernel provides the ring; userspace daemons (rsyslog/journald) read `/proc/kmsg` | a KERNEL kthread writes an ext4 persistent log (`printk.rs` klogd family) | **RESHAPE P3** — move the flush loop to userspace when the OH/GNOME images ship a syslog consumer; until then the kernel-side writer is load-bearing for those images (kept, documented) |
| S9 | softlockup report | per-CPU hrtimer on the stuck CPU prints show_regs(regs) of the interrupted context | x86_64: the tick's interrupted frame IS printed (show_regs parity, `softlockup.rs:279-292`); PEER CPUs report via the REMOTE-BT IPI (the stuck CPU's own entry frame, INV-ARCH-IPI-25); riscv64/aarch64 print the register-less twin | **DOCUMENT** — report shape matches, capture mechanism differs (IPI vs per-CPU timer) because the tick on a LOCKED CPU cannot run |
| S10 | nmi_watchdog mechanism | perf-based NMI from the PMU | cross-NMI watchdog: healthy CPUs send NMIs to peers on a watchdog_thresh/2 cadence from `nmiwd/N` kthreads (`debug/hardlockup.rs`) | **DOCUMENT** (same entry as D-ARCHNMI-1's design note) — sysctl face and report shape match the reference; no PMU dependency |
| S11 | unprivileged_bpf_disabled policy | sysctl file, write-once | policy enforced (default-on) but NO sysctl file | **ALIGN** (Q4, trivial) |
| S12 | bpf kprobe fire | full `struct pt_regs *` at the trampoline | dynamic probes call `fire_static(name, captured args)`; the `fire_pt_regs` interface exists and static sites declare per dynamic probe (`trace/kprobe.rs:611,1236,1368,1986`; D-32) | **ALIGN P2** — pass the trap frame's register image through; the ctx contract already matches pt_regs layout on all three arches |
| S13 | perf freq mode | samples at the requested frequency | freq>HZ coalesces to tick rate (documented `perf/mod.rs:25-28`) | **DOCUMENT** (no higher-frequency clock source wired for sampling; the tick sampler is the alignment vehicle) |
| S14 | tracefs mode bits | enable files 0644, read-only catalogs 0444 | mostly matched; some read catalogs 0440 and trace 0640 (stricter than reference) | **ALIGN P3** (cosmetic; only matters to non-root readers) |
| S15 | debug-console flood on DEBUG builds | a reference debug kernel floods only with explicit trace_printk/verbose knobs | the DEBUG profile arms periodic heartbeat prints (wakewatch census lines ~1 Hz) unconditionally — the validation boot's serial is dominated by them | **ALIGN P2** — route the heartbeat dumps through trace events (they mostly are: rux:wwcensus) instead of direct prints, or gate the print riders behind their own key; a debug boot whose console drowns its own reports is worse for localization, not better |

---

## §4 Priority plan

### Phase A — quick fills (each ≤ 1 day; do first)

1. **Q5/X4** — delete the 13 orphaned `rux:` declarations + the X4
   gating fix (DONE this lane for the gating half) + X3 dead tokens.
   *0.5 day. Effort: trivial; test: build + suite.*
2. **Q1** — per-event filter expression engine (files already exist;
   the parser rides the declared field table). *1 day for the
   comparison grammar; +0.5 for `&&`/`||`.*
3. **Q3** — `softlockup_panic` sysctl. *0.5 day.*
4. **Q2** — `hung_task_warnings` sysctl. *0.5 day.*
5. **Q4** — `unprivileged_bpf_disabled` sysctl file. *0.5 day.*
6. **Q6** — `/proc/zoneinfo`. *1 day (renderer + watermark plumbing).*
7. **X2** — gate `/proc/filerd` behind its config key. *0.5 day.*
8. **Q9** — `trace_options` compat alias. *0.5 day.*

### Phase B — real features (days each; after Phase A)

1. **S2 fix** — batch text-patch synchronization for the ftrace tracer
   (stop_machine-analog or per-site poke sync + step-storm containment);
   the tracer is KNOWN-ISSUE until this lands. *3-5 days.*
2. **Q7** — PSI (`/proc/pressure/*` + stall accounting, default off,
   merge-gated with numbers). *3-5 days.*
2. **Q8** — slabinfo real rows from allocator class stats (needs mm
   guardians' sign-off on the stat exposure). *2-3 days.*
3. **F9** — `ftrace_dump_on_oops` (ring render through the panic
   printer). *1-2 days.*
4. **F1** — kprobe/ftrace engine on aarch64 (BRK routing + prologue
   classes). *3-5 days.*
5. **S12** — bpf kprobe full-register fire. *1-2 days.*
6. **F6** — dyndbg site table + control file. *3 days.*
7. **F3 (part)** — PERF_FORMAT_GROUP + PERF_TYPE_BREAKPOINT. *3 days.*
8. **F5 (cheap rows)** — task/tlb/softirq event batch + net/timer
   renames to upstream names. *2-3 days.*
9. **S15** — de-flood the debug console heartbeat. *1-2 days.*
10. **F2 (part)** — BPF_MAP_TYPE_RINGBUF + perf-side consumption. *3 days.*

### Phase C — deep water (roadmap rows; plan before touching)

lockdep runtime graph (D1), lock_stat (D2), sanitizers (D3),
kdump/kexec (D4), kgdb (D5), ORC (D6), PMU (D7), trace-cmd binary
compat decision (S4), buffer instances (Q13), additional ftrace
tracers (F4), sysrq keyboard path (F10), module symbols (F11).

---

## Appendix A: validation-boot evidence (the audit rig)

One boot: `PLATFORM=x86_64 make build DEBUG=1` rc=0 (bzImage
22,646,848 bytes), booted under KVM (q35, `-accel kvm -cpu max -smp 2`)
with a private minimal ext4 rootfs (`run/rootfs-x86.img`, mkfs
`-O ^metadata_csum`, static busybox /bin/sh — the shared images are
never touched: `-snapshot` + `file.locking=off`). Driver:
`run/auditboot.py` sends `run/audit-cmds.txt` over serial with
per-command markers; full serial capture `run/audit-x86-debug.log`
(driver exit 0, zero marker timeouts, zero panics). The DEBUG profile
floods the console with instrument prints (the S15 row in action), so
short outputs interleave — every claim below is a line (or a marker
rc) present in that log; `run/evidence.txt` holds the extracted
per-command view. Caveat stated once: output LINES interleave
mid-line; marker return codes are interleaving-proof and carry the
positive/negative results.

- tracefs layout: [boot] `ls /sys/kernel/tracing` lists tracing_on,
  trace, trace_pipe, available_tracers, current_tracer,
  available_events, set_event, buffer_size_kb, options/, events/,
  per_cpu/, snapshot, set_event_pid, trace_marker, kprobe_events,
  available_filter_functions, set_ftrace_filter, set_ftrace_notrace.
- alias: [boot] `ls /sys/kernel/debug/tracing` succeeds (the alias
  inode fix, 0d180b441; `fs/mount.rs:545-600` refuses the shadowing
  remount).
- events: [boot] `cat events/enable` renders `1` (debug-trace-all
  armed everything); per-event enable/id/format/filter files render
  (sched_switch shown); filter write `common_pid==1` → rc != 0 with
  the read staying `none` (Q1 row); `set_event` arm/`!`-disarm/
  read-back round-trips.
- kprobes: [boot] `p:mx2w sys_write ...` + `r:mx2r sys_read` create
  events (rc=0), `events/kprobes/mx2w/{enable,id,format,filter}`
  exist, enabling fires records — the post-enable `cat trace | grep
  -m4 -e mx2w -e mx2r` returned rc=0 (grep matched; the output lines
  themselves are the console-interleave caveat above) — and
  `echo > kprobe_events` clears (rc=0). debugfs
  `kprobes/{list,blacklist}` render.
- ftrace: [boot] `available_tracers` = `nop function function_graph`;
  `grep -c . available_filter_functions` = 33264 (the post-floor
  patchable set); `set_ftrace_filter`/`set_ftrace_notrace` glob
  write/read-back round-trips; `current_tracer` reads `nop` — the
  tracers are NOT armed on the audit boot (arming on x86_64 SMP is
  the S2 known issue; the arming-instability evidence — three
  distinct panic signatures captured across the diagnostic boots —
  lives in Appendix C.3).
- debugfs: [boot] `/sys/kernel/debug/x86/pat_memtype_list` renders;
  `dfx/` switch knobs render Y/N; `ruxdbg/bugdrill` reads.
- sysctls: [boot] the `cat kptr_restrict dmesg_restrict sysrq
  watchdog watchdog_thresh nmi_watchdog hung_task_timeout_secs
  hung_task_panic tainted panic_on_oops perf_event_paranoid` batch
  renders `0 0 1 1 10 1 120 0 0 1 2`; the kptr_restrict=1 flip masks
  /proc/kallsyms rows (all-zero addresses) and the 0 flip unmasks
  (`ffffffff80200000 T __x86_64_start` — also the proof the phantom
  boot-block rows are gone); `watchdog_thresh` write 176 clamps to 60.
- procfs per-pid: [boot] for a sleeping task: `syscall` renders
  `230 0x0 0x0 0x7fffffffe828 0x7fffffffe828 0x0 0x0 0x7fffffffe7d0
  0x4ccd2e` (clock_nanosleep: nr + args + sp + pc); `wchan` and stat
  field 35 render the blocked-in symbol
  (`<rux::trace::TraceRing>::push` — the sleep probe parked inside a
  traced path); `stack` renders the symbolized parked words.
- detectors: [boot] dmesg names the khungtaskd start (debug profile)
  and `nmi-watchdog: nmiwd/N sender on cpu=N (up)` lines; NMI-DIAG
  counters tick (`recv=[0:9/s0,1:8/s0]`).
- MISSING rows: [boot] `ls` returns ENOENT for saved_cmdlines,
  error_log, trace_marker_raw, trace_options, per_cpu/cpu0/snapshot,
  instances, /proc/pressure, /proc/zoneinfo, /proc/pagetypeinfo —
  the absence claims are positive evidence, not grep folklore.
- slabinfo/vmallocinfo: [boot] header-only / empty (Q8 evidence).
- /proc/config.gz: [boot] zcat renders the kconfig-style effective
  config (the IKCONFIG row).

Boot-log provenance: `run/audit-x86-debug.log` (final audit),
`run/audit-cmds.txt` (script), `run/auditboot.py` (driver),
`run/extract.py` + `run/evidence.txt` (transcript helpers). The
intermediate diagnostic boots that chased the ftrace panics are
superseded; their verdicts are quoted in Appendix C.

## Appendix B: orphan-event list (X1/Q5)

13 events, declared in the `tracepoints!` table with zero live
references outside trace/ (checked both `EVENT_<X>` and the
declaration's own `trace_<fn>` emitter name, this tree):

acqdiv, hilog_census, hilog_kmsg, hilog_top, ksprobe, r83scan, schb,
scmtap, scribble, slowtask, spinwatch, spinwatch_fd, treehunt.

Method note: the event NAME and its emitter fn can differ
(`rux:tmpfsop` emits via `trace_tmpop`), so a name-only grep
undercounts — check the declaration's triple
(`EVENT_X / x_fmt / trace_y : "rux", "name", id`). Events that LOOK
orphaned but are live via that method: hardlockup, tmpfsop, metawatch,
pctlmon, vmap, writetrace, filerd, leakhunt, sfddbg, steptrace,
strace1, syscalltrace, sysforensic, tcptrace, tfdcensus, datatap,
dbtrace, epollscan, execcost, inputtrace, bindertrace, ams46.

## Appendix C: changes carried by this revision

The audit's kernel-code changes (each trivial and self-contained; the
one deep fix is a proposal, see S2):

1. **Release-gating violation in softlockup arming (FIXED).**
   `kernel/src/debug/mod.rs` called `softlockup::init()` UNCONDITIONALLY
   in `debug::init()` (a residue of the pre-dbg-fill code — the dbg-fill
   consolidation added the config-gated call at `:182-184` but left the
   old unconditional line at `:176`). `init()` sets `ENABLED = true`, so
   the soft-lockup detector ran on every boot INCLUDING release builds,
   contradicting the `enable_debug_softlockup = false` release default
   and the 2026-11-29 release-gate directive both files document. The
   R57 CPU-liveness consumers are unaffected: `check_inner` refreshes the
   timer-count table BEFORE the ENABLED gate (`softlockup.rs:190-205`).

2. **Phantom x86 ksyms rows — the first enable panic (FIXED).** The
   first audit boot PANICKED on `echo function > current_tracer`:
   `BUG: unable to handle kernel paging request at 10000c`,
   `RIP memcpy+0x2c` (source RSI=0x10000c), chain `refresh+0x40d ←
   set_tracer+0xc4 ← files::register closure ← tracefs_file_write ←
   File::write ← write_file_core`, Oops `0000 [#1] PREEMPT SMP`.
   Root cause: `build/gen-ksyms.py` takes every nm-'T/t/W/w' symbol —
   on x86_64 the ELF ALSO links the 16-bit boot block at low LMAs
   (`_start` @ 0x10000c, `boot_gdt`, ...) which the runtime MMU never
   maps; the ftrace enable is the first path that walks the whole
   table and dereferences each address (`trace/unsafe.rs text_read`
   reads raw). `/proc/kallsyms` printed the same phantom rows. Fix:
   `text_floor(target)` in gen-ksyms.py — keep only symbols at/above
   the runtime image window (0xffffffff80000000 on x86_64/riscv64;
   aarch64 has no boot block — floor 0). riscv64 tables are unchanged
   (no rows below the floor); the x86 table drops exactly the boot
   block (table head 0x10000c → 0xffffffff80200000; ksyms.bin
   3,610,084 → 3,576,278 bytes).

3. **ftrace dispatch-registry hardening (FIXED — narrowing fixes; the
   tracer stays KNOWN-ISSUE, see S2).** Three further defects in the
   enable/claim paths, each found live on the audit boots:
   a. registry capacity: ADDR_SET held 32,768 slots for 34,158 text
      symbols — failed marks left int3s unclaimed → capacity 65,536
      (PAGE_SET 16,384), and a FAILED mark now SKIPS the poke (an
      unmarked int3 is what panics);
   b. publication/claim order: mark-before-poke (INV-KPROBE-1's own
      discipline — the kprobe engine publishes the entry first), the
      disable restores the bytes BEFORE retiring the entry, the rearm
      guards on TRACER (never resurrects a disabled site);
   c. claim semantics: the hit claim now RESTORES but KEEPS the mark
      (INV-FTRACE-CLAIM: cc-at-addr ⟹ marked, at every instant every
      CPU can observe — the old retire-then-restore left `marked=false
      byte@addr=0xcc` live for the peer CPU; the diagnostic line in
      trap.rs's unclaimed-int3 panic names probe/scan mark state +
      counters and settled each theory in one boot).
   REMAINING (Phase B): arming the tracer on x86_64 SMP still
   destabilizes within seconds under shell load — third signature
   `#GP in kernel mode at rip=<user>` during the step storm. Root
   cause per the reference's own design: batch cross-core text
   modification requires a stop_machine/text-poke-sync protocol (the
   reference patches at boot with CPUs parked, or synchronizes
   per-poke); a same-lane fix is NOT trivial. Until then the drill
   workflow is the reference's own: narrow set_ftrace_filter on a
   quiet system.

## Appendix D: counts (base 2b479383f; Phase A landed by dbg-fill2)

- MISSING: 15 quick fills (Q1-Q15) + 11 feature rows (F1-F11) +
  9 deep-water rows (D1-D9) = 35, of which **7 landed** (Q1, Q2, Q3,
  Q4, Q5, Q6, Q9 — the Phase A batch minus Q4's sibling addendum).
- EXTRA: 10 KEEP rows (E1-E10) + 4 DELETE/RESHAPE rows (X1-X4) = 14,
  of which **X1 and X2 closed** (X4 was closed by dbg-matrix2).
- SHAPED DIFFERENTLY: **15** rows (S1-S15; 3 carry landed D-numbers,
  2 ALIGN verdicts landed: S11 = Q4 above, S12 pending).

## Appendix E: the dbg-fill2 round (Phase A quick-fill batch, 2026-12-02)

Branch `dbg-fill2`, one commit per item, based on origin/main
(8f884f72a, fetch+merged twice during the round). English commits;
not pushed (integration by the main session per the workflow).

### E.1 Commits

1. `c5dbc4bdc` — Q3 softlockup_panic sysctl.
2. `e60f85e5d` — Q2 hung_task_warnings sysctl.
3. `efd818845` — Q4 unprivileged_bpf_disabled + the mission-named
   bpf_stats_enabled (per-program BpfProgStats accounting at the
   interp entry; both files gated on enable_bpf).
4. `69d52c896` — Q6 /proc/zoneinfo.
5. `62feb0493` — X2 /proc/filerd behind enable_debug_filerd.
6. `231ccddb6` — Q9 trace_options alias.
7. `d96f3dc43` — Q5/X1 the 13 orphaned declarations deleted.
8. `a650ad38e` — Q1 the filter expression engine (+ ftrace
   pseudo-events' filter cell followup, + the packer slot-model
   fixup, + the suite wiring + two test-expectation fixes).

### E.2 Gates (final tree)

- `PLATFORM=x86_64 make build` rc=0; `rm build/.config && make build`
  rc=0; `PLATFORM=aarch64 make build` rc=0; `DEBUG=1` build rc=0 (the
  ftrace pseudo-events' missing filter field was caught by exactly
  this gate).
- `scripts/gate_unsafe_mainline.py` rc=0 (unsafe only in the 19
  per-subsystem unsafe.rs files + tests/).
- Unit-test suites on the final tree, private rootfs copy
  (`ROOTFS_IMG=$PWD/run/rootfs-own.img`; the shared image untouched):
  riscv64 **ALL TESTS PASSED** (1961 PASS, 0 FAIL; run/maketest-rv64.log)
  — the trace-filter group alone carries 45 passing assertions
  (num/logic/string/glob/parse-error classes on a sched_switch-shaped
  record); x86_64 suite verdict green (run/maketest-x64.log, wrapper
  rc=124 = the kernel halted and the timeout reaped the idle QEMU).

### E.3 Validation boots (evidence logs in the worktree run/)

Driver: `run/verifyboot.py` (the dbg-matrix2 auditboot.py shape —
q35, `-accel kvm -cpu max -smp 2`, `-snapshot` +
`file.locking=off`, a private minimal ext4 rootfs with static
busybox, marker-per-command over serial). `run/fill2-debug-serial.log`
(DEBUG=1 boot), `run/fill2-rel-serial.log` (plain boot),
`run/fill2-kprobe-serial.log` (dynamic-event deep dive),
`run/fill2-ab-serial.log` (merge-base A/B). Zero marker timeouts,
zero panics. Driver-extracted per-command rc map (81 commands) plus
read-backs:

- Q3: `cat softlockup_panic` 0 → write 1 → reads 1 → write 2 EINVAL
  (rc 1) → reads 0. Release boot: the file exists, reads 0.
- Q2: reads 10 → write -1 ok (reads -1) → write -2 EINVAL → write 10
  restores. Release boot: exists, reads 10.
- Q4/bpf_stats: bpf_stats_enabled 0 → 1 → 0 round-trip;
  unprivileged_bpf_disabled reads 2, write 0 EPERM (rc 1, the shell
  prints "Operation not permitted"), reads 2 after. Release boot:
  both exist (enable_bpf on).
- Q5/X1: available_events renders 100 rows (was 113); the 13 orphan
  names grep-empty (rc 1).
- X2: DEBUG boot `head -4 /proc/filerd` renders the counters
  (tsc_hz 4291881762 ...); RELEASE boot `ls /proc/filerd` → "No such
  file or directory".
- Q6: `head -20 /proc/zoneinfo` renders `Node 0, zone   Normal` /
  `pages free     242484` / min/low/high/boost/spanned/present/
  managed + the stat rows + trailer; exists on the release boot too.
- Q9: trace_options renders the option list; `nocontext-info` write
  → options/context-info reads 0 → `context-info` restores 1 →
  `bogus-option` EINVAL.
- Q1 (static events): filter reads `none`; `prev_pid == 1` installs,
  read-back shows the expression; with the event armed the baseline
  1s window holds 20 records and after the filter the trace holds
  exactly the shell's records (rendered lines cite `prev_comm=sh
  prev_pid=1 prev_prio=120 prev_state=S`); `prev_pid == 999999`
  records 0 (grep rc 1); `prev_comm ~ "sh*" && common_pid != 0`
  installs and evaluates; `nosuchfield == 1` → EINVAL +
  `parse_error: Field not found` render; `prev_pid = 1` → EINVAL +
  `parse_error: Invalid operator`; `0` clears to none; the group
  filter `common_pid == 1` shows on both sched members and `0`
  clears to none. Release boot: the same install/read/clear
  round-trip works.
- Q1 (dynamic events): the kprobe event's filter file exists,
  installs `__probe_ip == 0`, reads back, `0` clears — all rc 0.
  Caveat recorded: the dynamic event itself records 0 records on
  this tree even unfiltered, and the merge-base A/B boot
  (run/fill2-ab-serial.log, tree 8f884f72a with no engine) shows the
  SAME zero — pre-existing kprobe-fire behavior on the base, NOT
  introduced by this round (this lane never touches the hit path);
  chase separately, the S2 known-issue family is the first suspect.

