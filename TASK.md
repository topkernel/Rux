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
