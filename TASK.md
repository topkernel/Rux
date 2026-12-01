# dbg-active lane: ACTIVE instrumentation (kprobes/kretprobes + ftrace function/function_graph)

## Charter

The missing piece of the debug-alignment campaign: the DEBUG build must let an
engineer attach observation to ARBITRARY kernel functions AT RUNTIME via the
reference interfaces, with zero new kernel code. Acceptance (user bar):
"调试用 debug 版本，什么都不用改写或者新增，就能很快定位问题".

Reference shapes to match exactly (alignment lane; divergences documented in
docs/architecture/design-divergences.md):

1. ftrace function tracer / function_graph: tracefs `available_filter_functions`,
   `set_ftrace_filter`/`set_ftrace_notrace` globs, `current_tracer` =
   function / function_graph, graph output with children durations.
2. kprobes/kretprobes: `/sys/kernel/debug/tracing/kprobe_events` creation syntax
   (`p:event symbol[+off][:type arg]`, `r:` ret probes, `-:NAME` delete), events
   join available_events + the standard per-event enable/trace pipes,
   `kprobes/list` + `kprobes/blacklist` under debugfs.
3. Integration: kprobe events ride the EXISTING 109-event tracefs framework
   (same ring, same format rendering); function tracer output in the standard
   trace file.

Phases (each independently useful):
- A: kprobes on the kallsyms-backed symbol table with typed argument capture;
  kretprobes with entry-data relay + $retval.
- B: ftrace function tracer + function_graph.
- C: hardening — recursion guard, per-probe enable/disable, blacklist.

## Mechanism design (Rux-native; documented divergence vs mcount/int3-trap machinery)

Linux: ftrace instruments every function at compile time (`-pg` mcount sites);
kprobes patch int3 at runtime and single-step the displaced instruction OUT-OF-LINE
(the displaced-instruction copy requires an x86 length decoder and relocation
classification).

Rux (Rust, no mcount): **breakpoint-step-rearm (BSR)**:

- Install: probe entry (addr, saved original bytes, spec) published in a
  lock-free address table FIRST, then the text byte patched via a fixmap
  text-poke (int3 0xCC on x86_64, 4-byte ebreak on riscv64).
- Hit: trap handler (kernel mode) → table lookup → pre-hook records the event
  (arguments straight out of PtRegs per the ABI) → restore the original bytes →
  rewind the pc → set the single-step flag → per-CPU step state = {addr, rearm}
  → return from trap.
- Step: the original instruction executes AT ITS TRUE ADDRESS (no relocation,
  no length decoder, no trampoline page) → the step trap fires → handler sees
  the step state → re-patch the breakpoint (re-arm) → clear the step flag →
  resume after the instruction.
- kretprobes: the entry hook rewrites the caller return address at [regs.sp]
  with an asm trampoline and pushes an instance (orig return address, captured
  entry args) on a per-task stack; the trampoline pops the instance, records the
  exit event (entry args + $retval), and jumps to the original return address.
- Disarmed cost at call sites: ZERO (text pristine; no probe = no patched byte).
  The only permanent code is one dispatch call at the top of the kernel-mode
  int3/#DB (and ebreak) handlers, which previously had no fast path (x86
  kernel int3 panicked; kernel #DB only cleared TF).
- Stepping in place instead of out-of-line: known edge — a fault INSIDE the
  stepped prologue instruction would run the fault handler with TF inherited
  (premature re-arm; documented limitation; prologue instructions fault only on
  kernel-stack exhaustion, which is fatal anyway). Linux's out-of-line slot
  avoids this at the cost of the length decoder + relocation machinery; Rux
  trades that for the simpler, relocation-free step.

Deliberate divergences (each gets a design-divergences.md entry):
- BSR vs out-of-line single-step (above).
- No mcount: function tracer = batch int3 over the filtered symbol set at
  tracer-enable time; per-hit cost ~2 traps (vs the reference's ~static-call).
- function_graph leaf functions render as `func() {` + `} dur` pairs (no leaf
  collapse — the ring cannot rewrite the already-emitted entry line).
- kretprobe/graph instances: per-task fixed stack (6 deep); deeper nesting
  degrades to entry-only capture, return address untouched.
- `argN` fetcharg convenience (register N per the syscall ABI) on top of the
  reference's `%REG` spellings — additive.
- string fetchargs capped at 24 bytes at capture time.

## Gates

- PLATFORM=x86_64 make build rc=0; rm build/.config && make build rc=0
  (riscv64 default); PLATFORM=aarch64 make build rc=0.
- make test rc=0 zero failures — private rootfs ROOTFS_IMG=$PWD/run/rootfs-own.img.
- scripts/gate_unsafe_mainline.py rc=0 (new unsafe in trace/unsafe.rs with INV notes).
- Release build: active layer compiles OUT (feature `debug-active`, in DEBUG_FEAT only).
- DEBUG=1 drill: planted-bug localization with zero kernel code changes.

## Session log

### Session 2026-11-29 (round 1) — the layer landed, drill proved, gates green

**Mechanism** (breakpoint-step-rearm, D-33): int3/ebreak patch via a fixmap
text-poke alias under an irqsave POKE_LOCK; the hit handler records the
event (args out of PtRegs), restores the bytes, rewinds the pc, TF-steps
(x86) or simulates the prologue-class instruction (riscv); the step trap
re-arms. kretprobes: x86 return-slot rewrite; riscv saved-ra slot
interception found by stepping the simulator to the prologue's `sd ra`.
ftrace (D-34): batch patch of the filtered symbol set at tracer-enable,
`func <- caller` records, graph entry/exit pairs on the kretprobe instance
stack. kprobe events join the EXISTING framework (same ring, same
per-event files, available_events, set_event tokens). The ebpf2 lane's
integration edge wired: declare_site per probe + fire_static/fire_ret
(KP_ANY-gated).

**Live-found bugs** (each fixed + pinned by the suite):
- x86 kernel-text phys translation must use the image window (LMA = VMA -
  KERNEL_LINK_BASE); the linear-map virt_to_phys returned garbage for text
  (phys=0x777f805e5020) and the poke landed on a random physical page.
- riscv: the 4-byte ebreak patch over a 2-byte compressed prologue clobbers
  the neighbor's first half → illegal-instruction oops; length-matched
  c.ebreak now, on every patch/rearm/repair/ftrace path.
- riscv retprobe: the ra-register rewrite dies in the epilogue's ld-ra
  restore → the saved-ra slot interception loop (live-simulated forward to
  the store).
- ftrace rearm re-read memory without the restore (mark corrupted to
  breakpoint bytes on the second hit) → restore-before-rearm.
- The dynamic event render hook lost in a rebase conflict resolution —
  the guest drill caught it live (trace lines ended at the event name).

**Drill** (the acceptance): DEBUG=1, quiet profile, zero kernel changes —
DRILL PASS attempt 1, wall 18.5s (boot + attach + trigger + evidence):
kretprobe on dbg_bug_driver captured arg0=0x40; kprobe on dbg_bug_copy
captured arg2=0x4000 — the planted corruption (<<8) localized to the
driver, named function pair + both values in one trace read. Evidence:
run/drill-b-serial.log (final pass), run/drill-b.sh + run/drill-cmds.txt.

**Overhead numbers** (x86_64+KVM, DEBUG profile, same-boot A/B):
- disarmed: 0 at call sites by construction (no probe = no patched byte);
  the unprobed loop floor measured ~1.4 ns/call.
- install: ~10-20us per probe (kallsyms resolve + one poke).
- armed: 14,224 ns/call (5000-call bench vs the same loop unprobed) —
  KVM intercepts int3/#DB as VM exits, the dominant term; bare-metal
  projection ~2-4us. Recorded in D-33.

**Gates**: x86_64 DEBUG build rc=0; rm build/.config make build (riscv64)
rc=0; aarch64 build rc=0; make test 1891/1891 (private rootfs
run/rootfs-own.img); gate_unsafe_mainline rc=0; release build rc=0 +
boots + the layer compiles OUT (release nm: zero kprobe/bugdrill
symbols). Known guest-side issue (NOT this lane's): main-tip
tracefs/debugfs file reads through the alias mount return empty
intermittently (missstat ENOENT on live children; pre-reproducible on
bare origin/main with the same image) — writes succeed, the tree
assertion passes in-kernel; tracked for the VFS lanes with the drill
logs as evidence.

### Session 2026-12-02 (round 2) — aarch64 DEBUG=1 build unbroken (per-arch cfg)

The dbg-config lane found: aarch64 DEBUG=1 broke with E0425 x5 — my layer
consumed helpers that only had x86_64/riscv64 arms (patch_for_orig,
patch_for_len, breakpoint_patch, kretprobe_trampoline_addr, stack_qword,
virt_to_phys_of, caller_addr, graph_orig_ret/rewrite_ret, aarch64
abi_arg on the regs[] array). Fix = per-arch cfg completion (option 2 of
the tasking; the engine port is NOT this round): aarch64 patch helpers
return plen 0 (every consumer skips on plen == 0), install still refuses
via arch_probe_supported(), no trap side wired; aarch64 compile-surface
reads use the PT_REGS regs[]/lr fields; aarch64 virt_to_phys_of via the
aarch64 memory_layout translation. Both module headers record the port
status verbatim: "the probe ENGINE runs on x86_64 and riscv64; aarch64
is a compile-only shell in this lane — port pending (BRK exception
routing + saved-LR interception)". Also fixed a latent aarch64 tuple
type error in breakpoint_patch (missing patch-len element, never
compiled before).

Rebased onto origin/main cde15ce27 en route (117 commits — the base's
own E0428 duplicate-constant aarch64 breaks are fixed there).

**Gates**: DEBUG=1 aarch64/x86_64/riscv64 builds rc=0; default builds
(PLATFORM=aarch64/riscv64 make build) rc=0; x86 active suite ALL PASSED
(parser/lifecycle/hit+args/kretprobe relay/ftrace x2); riscv64 active
suite ALL PASSED; make test 1909/1909; x86 drill DRILL PASS attempt 1
(18.6s, arg0=0x40 / arg2=0x4000 evidence).
