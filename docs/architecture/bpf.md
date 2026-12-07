# eBPF Subsystem (Rux)

Status: **Phase 1 landed** (2026-11-29, `ebpf` branch); **Phase 2
Part A landed** (2026-11-29, `ebpf2` branch — perf_event array maps +
bpf_perf_event_output); **Phase 2 Part B landed** (2026-11-29, same
branch — BPF_PROG_TYPE_KPROBE on the kprobe dispatch interface). The
reference kernel's eBPF design is the template; everything below is
measured against `include/uapi/linux/bpf.h`, `kernel/bpf/{verifier,
core,arraymap,hashtab,syscall}.c` shapes.

---

## 1. Why

User directive 2026-11-29: eBPF is currently unsupported and MUST be
supported — it is in scope for the debug/observability alignment. The
debug/observability stack (tracefs events, perf) exists; eBPF is the
programmable layer on top of it: load-to-attach-to-collect without
recompiling the kernel.

## 2. Phase-1 floor — what works

| Piece | Reference shape | Rux file | Status |
|---|---|---|---|
| bpf(2) syscall, cmds 0-5 | bpf syscall dispatch, cmd table | `kernel/src/bpf/mod.rs` (`sys_bpf`) | done — nr 280 (asm-generic) wired; x86_64 321 already aliased in the compat table |
| `union bpf_attr` decode | member offsets verbatim + tail-zero rule | `kernel/src/bpf/uapi.rs` + staging copy in mod.rs | done — larger user sizes accepted with zero tail, `E2BIG` otherwise; short sizes read as zeros |
| BPF_MAP_TYPE_HASH | hashtab (open addressing + tombstones) | `kernel/src/bpf/map.rs` | done — create/lookup/update/delete/get_next_key with reference errno contracts (EEXIST/ENOENT/E2BIG) |
| BPF_MAP_TYPE_ARRAY | arraymap | `kernel/src/bpf/map.rs` | done — key_size must be 4; OOB lookup ENOENT / update E2BIG; delete EINVAL; next-key wraps to 0 |
| Interpreter | `___bpf_prog_run` | `kernel/src/bpf/interp.rs` | done — see §4 for ISA coverage |
| Verifier | `kernel/bpf/verifier.c` | `kernel/src/bpf/verify.rs` | done — see §5 checklist |
| BPF_PROG_TYPE_TRACEPOINT attach | perf_event_open(PERF_TYPE_TRACEPOINT) + `PERF_EVENT_IOC_SET_BPF` + ENABLE | `kernel/src/bpf/tp.rs` + perf tracepoint flavor | done — ctx = the event's format-file blob (8-byte common header + declared field offsets, parsed once at attach) |
| BPF_PROG_TYPE_KPROBE attach | perf kprobe flavor + SET_BPF + ENABLE | `kernel/src/bpf/kprobe.rs` + perf kprobe flavor | done (Phase 2 Part B) — ctx = the arch's struct pt_regs blob; see §2c |
| Fire hook | tracepoint prog run | `trace::record()` tail | done — one relaxed load of `TP_ANY` per record; per-CPU recursion guard |
| Helper table | `bpf_func_id` subset | verify.rs + interp.rs | done — `map_lookup_elem`(1), `map_update_elem`(2), `map_delete_elem`(3), `ktime_get_ns`(5), `get_smp_processor_id`(8), `get_current_pid_tgid`(14), and (Phase 2) `perf_event_output`(23) |
| BPF_MAP_TYPE_PERF_EVENT_ARRAY | arraymap.c perf_event_array shape | `kernel/src/bpf/map.rs` + perf pin | done (Phase 2) — per-CPU table of pinned perf fds; see §2b |
| Privilege model | `kernel.unprivileged_bpf_disabled=1` | mod.rs gate | done — CAP_BPF or CAP_SYS_ADMIN required, else EPERM; policy fixed on for v1 (no sysctl file yet) |
| Config switch | CONFIG_BPF default y | Kernel.toml `[features] enable_bpf` | done — default ON; syscall returns ENOSYS when off (a kernel built without CONFIG_BPF); normal subsystem, not debug-gated |

End-to-end flow demonstrated by both test vehicles:

```
bpf(BPF_MAP_CREATE, array 4/8/1)          -> map fd
bpf(BPF_PROG_LOAD, TRACEPOINT, insns)     -> prog fd   (verifier runs here)
perf_event_open(PERF_TYPE_TRACEPOINT, id) -> perf fd
ioctl(perf fd, PERF_EVENT_IOC_SET_BPF, prog fd)
ioctl(perf fd, PERF_EVENT_IOC_ENABLE)     -> arms the event + hooks the prog
... tracepoint fires ...                  -> prog increments map cell
bpf(BPF_MAP_LOOKUP_ELEM)                  -> counter moved
```

## 2b. Phase 2 Part A — perf_event array maps (landed)

`BPF_MAP_TYPE_PERF_EVENT_ARRAY` (reference map type 4) — the per-CPU
sample fan-out the reference's perf/arraymap.c implements:

- **Create** (`perf_event_array_map_alloc_check` shape): key_size AND
  value_size must be 4 (cpu index / perf fd); `max_entries` above the
  machine's cpu count is E2BIG. Storage is a table of event pointers.
- **Update** (`perf_event_array_map_update_elem` shape): the value is
  a perf_event fd; the kernel resolves it and takes a PIN
  (`perf::pin_event_from_fd`, the port's `bpf_event_entry` refcount).
  Overwriting a slot releases the replaced event's pin. A non-perf fd
  is EINVAL; an OOB index is E2BIG.
- **Pin semantics (INV-PERF-EVENTREF-2)**: while pins > 0, fd close
  DEFERS the event teardown — the event stays registered with its ring
  alive, and the last unpin performs the close. The reference holds an
  event refcount + RCU grace; this port uses the owning map's lock as
  the grace period (`BpfMap::with_perf_event` runs the output under
  it), which serializes outputs against the unpin. Worst-case race
  (close_pending observed late) leaks the pinned event until reboot —
  the safe direction, bounded by the map registry cap (the D-BPF-2
  lifetime model).
- **Output** (`bpf_perf_event_output`, helper id 23): r1 = perf-array
  map, r2 = flags (low 32 = cpu index, `BPF_F_CURRENT_CPU` = this
  cpu's ring, high 32 must be 0), r3/r4 = payload window + const size
  (stack frame OR the unoffset ctx pointer — the verifier checks the
  window, the interpreter re-checks the shadow). The record written is
  the reference's RAW sample shape verbatim:
  `perf_event_header{type=PERF_RECORD_SAMPLE, misc=0, size}` then
  `u32 raw_size` then the payload zero-padded to 8. Empty slot →
  ENOENT; unknown cpu → E2BIG; no-ring/full ring → the event's LOST
  accounting (below).
- **Verifier scoping** (reference check_map_func_compatibility +
  per-type func_proto tables): helper 23 is allowed for TRACEPOINT and
  KPROBE programs only, and ONLY against a perf-array map (other map
  types → EINVAL); the element ops are rejected ON perf-array maps.
  Phase 2 also converts the helper surface to per-program-type
  allowlist tables (`verify::helper_allowed`) — anything not listed
  fails closed, including reference ids this port has not implemented.
- **Drop accounting**: records that do not fit (or land on an event
  without a ring) bump the event's LOST counter; the counter is
  published as a `PERF_RECORD_LOST` record ahead of the next
  successful write — the reference's perf_output overflow behavior.
  In-kernel suite asserts the counter EXACTLY (137 drops for a 1-page
  ring over-filled by 200 64-byte records).
- **End-to-end evidence**: `BPFPERF-PASS` on x86_64+KVM
  (test/bpfloader2.c — pinned per-CPU rings, 438 samples with
  kmalloc-payload checks gfp=0xcc0/node=-1/bytes_alloc>=bytes_req,
  LOST published after a drain) plus the in-kernel matrix
  (create/update/lookup/delete/next-key contracts, verifier
  accept/scoping matrix, helper→ring→parsed-record round trip).

## 2c. Phase 2 Part B — kprobe program type (landed)

`BPF_PROG_TYPE_KPROBE` (reference prog type 2) — programs attached to
the kprobe machinery through a DISPATCH INTERFACE
(`kernel/src/bpf/kprobe.rs`):

- **ctx contract**: the blob is the ARCH's struct pt_regs image
  verbatim — x86_64 168 bytes (rdi/rsi/rdx/rcx/r8/r9 = args 0..5 at
  their pt_regs offsets, rip@0x80, rax@0x50), riscv64 288 bytes
  (a0..a7 @ 0x50.., epc@0), aarch64 320 bytes (x0.. @ 0). A program
  written against the reference's PT_REGS_PARM1..6 macro offsets reads
  the right words on every arch this port builds. Ret-probe ctx = the
  same blob with $retval in the arch's return register (rax/a0/x0) —
  `kprobe::fire_ret` / the ret trampoline's contract.
- **Dispatch interface**: the instruction-level kprobe machinery
  (int3/breakpoint patching) is the dbg-active lane's deliverable and
  is NOT on origin/main yet. This module IS the interface it feeds:
  `declare_site(name, pc)` / `site_by_name(name)` (the site table),
  `fire_static(name, args)` — today's static-site fire: the
  instrumented function hands the C-ABI integer args it received, the
  blob gets the argument registers + the site pc filled, everything
  else zero (fail-visible, documented) — and the full-register
  `fire_pt_regs(site, &arch::PtRegs)` shape the kprobe lane's
  trampoline will call. INTEGRATION POINT: when kprobes land, their
  registration path calls declare_site per dynamic probe and the
  trampoline fires through this module; attach needs no changes.
- **Static site shipped**: `rux:uname` at the uname(2) handler
  (`sys_uname`, one relaxed `KP_ANY` load when nothing is attached —
  the tracepoint hook's cost model). The guest loader drives it: 50
  uname(2) calls, every arg0 captured.
- **Attach shim** (perf flavor): `perf_event_open` with
  `attr.type = PERF_TYPE_KPROBE` (6 — the reference allocates dynamic
  pmu type ids upward from PERF_TYPE_MAX; the kprobe pmu lands first)
  and `attr.config1` = user pointer to the NUL-terminated site name
  (the reference attr's kprobe_func field at its union offset 56,
  strncpy_from_user'd). Unknown site → ENOENT (the reference's
  kprobe-registration contract). System-wide (pid=-1, cpu=-1),
  counting-only (the fire drives it). SET_BPF (kprobe-typed progs
  only) stores the prog; ENABLE attaches + arms the slot; DISABLE
  disarms + detaches — the same perf-arm coupling as the tracepoint
  flavor (D-BPF-3).
- **Verifier**: ctx-size table entry = the arch pt_regs extent
  (bpf/kprobe.rs `layout::CTX_SIZE`); loads beyond it → EACCES.
  CtxPtr entry state for KPROBE (r1 readable, stores rejected).
  Helper allowlist: the per-type tables from Part A — kprobe carries
  the base set + perf_event_output exactly like the reference's
  kprobe_prog_func_proto.
- **Evidence**: in-kernel — layout pins per arch (168/288/320,
  arg0/pc/ret offsets), verifier ctx-extent scoping, dispatch
  end-to-end (arg0 → lastval hash + parity counter cells, exact
  counts), ret-probe blob contract, detach lifecycle. Guest —
  `test/kprobeload.c` (tarball rule): KPROBELOAD-PASS on x86_64+KVM —
  perf kprobe flavor open (config1 name resolution), SET_BPF + ENABLE,
  50 uname calls → counter delta exactly 50, last captured arg0 is a
  loader-passed buffer, ctx-OOB load rejected EACCES.

## 3. Soundness architecture (the hard constraint)

The interpreter only ever runs verified programs:

- **INV-BPF-VERIFIED-1** — `BpfProg::verified` is set ONLY by a
  successful `verify::verify` walk; `interp::run` bails on an unset
  flag. There is no path from user bytes to the engine that skips the
  walk.
- **Two-layer memory checks** — the verifier proves every access
  statically (pointer-kind + constant offset + window); the interpreter
  ALSO carries a shadow (base, size) per register and re-checks each
  access at runtime. The reference interpreter trusts the verifier
  alone; the second layer is the "keep the check" mandate and costs one
  compare per access on a cold path.
- **INV-BPF-NOALLOC-1** — the whole fire path is allocation-free
  (frame-local ctx/stack/key staging, `update_from` streams value bytes
  in bounded chunks). Attaching to allocator-internal tracepoints
  (kmem:kmalloc) cannot re-enter the allocator through a bpf program.
- **INV-BPF-NORECURSE-1** — per-CPU fire guard: nested fires are
  skipped, never re-entered.
- **INV-BPF-MEMACCESS-1** — every raw-memory edge the interpreter takes
  is centralized in the audited `kernel/src/bpf/unsafe.rs`; every other
  bpf file is `#![forbid(unsafe_code)]`.
- **INV-BPF-STORAGE-1** — map key/value storage is allocated once at
  CREATE and never moved or freed (v1 registry entries live for the
  kernel lifetime). Lookup pointers therefore stay valid for the whole
  program run without holding the map lock; concurrent updates tear
  across value_size exactly like the reference's RCU lookups.

## 4. ISA subset covered (Phase 1)

Reference `struct bpf_insn` encoding verbatim; anything not listed is
rejected by the verifier (fail closed).

| Class | Ops implemented | Notes |
|---|---|---|
| BPF_ALU64 (64-bit) | ADD SUB MUL DIV OR AND LSH RSH ARSH NEG MOD XOR MOV | imm sources sign-extended; register shifts mask to width (reference fixup semantics); div0=0, mod0=dividend |
| BPF_ALU (32-bit) | same op set | low-32 ops, zero-extended result; pointers poison |
| BPF_JMP | JA JEQ JNE JGT JGE JLT JLE JSET CALL EXIT | unsigned comparisons; signed compares (JSGT/JSGE/JSLT/JSLE) NOT implemented — verifier rejects |
| BPF_LDX / BPF_ST / BPF_STX | B H W DW, BPF_MEM mode | atomic family (XADD/…): rejected |
| BPF_LD | LDDW imm64, src_reg 0 and BPF_PSEUDO_MAP_FD | pseudo-map-value(2)/map_idx(4) rejected; legacy cBPF LD modes rejected |
| BPF_JMP32 | — | rejected (reserved for a later phase) |

Rough coverage: 11/14 ALU ops per width (byte-swap END family missing),
8/16 JMP ops (signed family missing), memory classes complete except
atomics. Call it ~60% of the reference ISA row-space, 100% of what the
Phase-1 program shapes need.

## 5. Verifier check list (all implemented, each with a test)

1. Register state: NeverInit / Unknown / Const / Ranged / StackPtr /
   CtxPtr / MapPtr / MapValPtr(maybe_null) / Null.
2. `!read_ok`: reading an unwritten register rejected (EACCES).
   Writing one is fine (first-write is the normal case).
3. Pointer discipline: only MapValPtr/StackPtr may deref; only
   const-scalar ADD/SUB moves them, inside their region; pointer +
   unknown poisons; ALU32 on a pointer poisons; MOV preserves kinds
   (ctx save/restore verifies).
4. Bounds: every load/store window-checked against stack frame
   [-512,0), ctx extent, or map value_size; maybe-null rejected until
   a JEQ/JNE-0 arm proves non-null (canonical null-check verifies).
5. div/mod: imm 0 → EINVAL (reference check_alu_op); register divisor
   must be Const>=1 or Ranged{umin>=1} — range narrowing from
   JGT/JGE/JLT/JLE-const arms feeds the proof (`if n == 0 exit; div`
   verifies; bare div rejected EACCES).
6. Loops: ANY back-edge → EACCES (pre-5.3 reference rule); walk bounded
   by the reference complexity budget (1M insns → E2BIG) + per-pc
   revisit cap (E2BIG).
7. CFG: no jump into an LDDW continuation; no jump outside the
   program; no fall-through past the end; unreachable insns rejected;
   r0 must be initialized at every EXIT.
8. Decode: register fields > 10 → EINVAL; access sizes 1/2/4/8 only;
   LDX/ST/STX must carry BPF_MEM (atomics rejected); ctx is read-only.

Strictness vs the modern reference (both fail closed, documented):
no loops at all (reference allows bounded since 5.3), and no
runtime divisor fixup (reference rewrites possibly-zero divisors to
yield 0; Rux rejects at load).

## 6. Documented divergences (v1)

| # | Divergence | Why | Cost |
|---|---|---|---|
| D-BPF-1 | One Spinlock per map (reference: RCU + per-bucket locks) | registry caps (64 maps / 64 progs) make contention a non-issue; code is a fraction of hashtab.c | serialized map ops per map |
| D-BPF-2 | Registry entries live for the kernel lifetime; fd close frees only the fd (reference: object freed on last fd close) | no RCU/grace machinery needed for v1 (INV-BPF-STORAGE-1 rests on it); fixed table bounds the leak | ≤64 maps + ≤64 progs of create-time storage per boot |
| D-BPF-3 | Tracepoint-bpf fire rides `trace::record()` → a prog fires only while its event is armed; perf ENABLE/DISABLE own the arm switch (reference: fires independent of tracefs) | one hook, zero cost when bpf unused, allocation-free by construction | a tracefs DISABLE also stops the bpf prog |
| D-BPF-4 | Resource limits are fixed tables (reference: RLIMIT_MEMLOCK + per-type checks) | no rlimits wired for these objects yet | ENOSPC at 64/64 objects instead of EPERM/ENOMEM |
| D-BPF-5 | No loops, no signed jumps, no atomics, no JMP32, no BTF, no pin/obj-get surface | Phase-1 floor; each is fail-closed | programs using them get EACCES/EINVAL |
| D-BPF-6 | perf-array pins keep the event object + ring alive without RCU (reference: bpf_event_entry refcount + RCU grace at overwrite/free) | the owning map's lock is the grace period (`with_perf_event` runs the output under it); a close_pending-vs-unpin race leaks the event to reboot instead of freeing early | ≤ registry-cap pinned events of ring storage per boot; outputs serialized per map |
| D-BPF-7 | bpf_perf_event_output records are ALWAYS header + raw section (reference emits the event's sample_type fields before raw) | the tick sampler cannot produce RAW; the perf-array consumer shape (libbpf perf_buffer) opens the pinned events with sample_type=PERF_SAMPLE_RAW only, so the raw section IS the record for every real consumer | consumers must set sample_type=RAW; tick-sampler records and output records are distinguishable by size |
| D-BPF-8 | The bpf output helper does not honor `BPF_F_INDEX` beyond the low 32 bits (high word must be 0; reference `BPF_F_INDEX_MASK` contract) | the reference has no other flag bits for this helper either (ring-buffer's BPF_RB_* belong to BPF_MAP_TYPE_RING_BUFF, not implemented) | flags with high bits → EINVAL, fail closed |
| D-BPF-9 | kprobe programs attach to STATIC probe sites (declared at instrumented kernel functions, args+pc in the pt_regs blob, other registers 0) until the instruction-level kprobe machinery lands | the dbg-active lane's kprobes/ftrace is not on origin/main; the dispatch interface (bpf/kprobe.rs) is the exact surface its trampoline feeds — declare_site per probe + fire_pt_regs, attach unchanged | callee-saved/misc registers read 0 on static sites (fail-visible); sites are compile-time, not dynamic symbols |
| D-BPF-10 | kprobe attach rides a fixed perf flavor id (PERF_TYPE_KPROBE = 6, the first dynamic-pmu slot) instead of a boot-allocated dynamic pmu id | the reference allocates dynamic pmu ids at boot (PERF_TYPE_MAX + idr); this port's perf surface is a fixed subset, so the flavor id is a compile-time constant | a userspace attr.type of 6 means kprobe on this kernel; the reference's numeric id for the kprobe pmu is also 6 in practice (first slot) |

## 7. Phase 2+ design (status per item)

1. **perf_event array maps** — LANDED (Part A, §2b).
2. **kprobe program type** — LANDED (Part B, §2c) on the dispatch
   interface; the instruction-level trampoline integration point is
   documented there.
3. **BTF skeleton** — type id table at prog load (BTF blob in
   bpf_attr), consumed by map name/type introspection; prerequisite for
   CO-RE. Large; land after (2).
4. **x86_64 JIT** — only if the interpreter shows up in perf numbers.
   Measurement plan: pbench-style microbench (guest loader loops the
   counter prog 1M times over an armed event, reads wall time), compare
   against the reference's published interpreter/JIT deltas. Gate: JIT
   lands only with a measured interpreter bottleneck AND the unsafe
   story (w^x page allocation, the one big unsafe surface) accepted by
   the safety ledger. The interpreter is allocation-free and
   branch-predictable; on KVM the expected win is 2-5x per fire, which
   matters only at high event rates.
5. **Loops + signed jumps + atomics** — reference parity items in
   verifier difficulty order: signed comparisons (trivial, both sides
   of the range refine), bounded loops (state merging + visited-state
   set — the real work), atomics (arch support).

## 8. Test evidence

- In-kernel suite (`make test`): `kernel/src/tests/bpf.rs` — map errno
  contracts (hash+array), verifier accept matrix (counter, guarded div),
  reject matrix (OOB ctx, ctx store, div0 EINVAL, unproven divisor,
  back-edge, jump OOR, OOB stack, uninitialized stack, maybe-null deref,
  scalar deref, unknown helper, dead code, missing exit, ALU32 poison,
  bad reg field), interpreter semantics (6*7=42, stack round-trip,
  ALU32 zero-extension, counter end-to-end, helper write path),
  tracepoint layout pins + live kmem:kmalloc fire moving a map counter.
- Guest loader (`test/bpfloader.c`, archived in
  `userspace/probes/probes.tar.gz` per the tarball rule): drives the
  real syscall ABI from userspace — errno contracts, hash/array
  round-trips, prog load, perf attach, counter movement, verifier
  rejects. Acceptance: `BPFLOAD-PASS` on x86_64+KVM.
- Phase 2 Part A additions: in-kernel — perf-array create/elem
  contracts, verifier accept + scoping matrix (helper 23 on the right
  map type; elem ops rejected on perf arrays), helper→ring→parsed
  record round trip, EXACT drop accounting (137 for the 1-page ring
  over-filled by 200 outputs), pin lifecycle both directions. Guest —
  `test/bpfloader2.c` (tarball rule): BPFPERF-PASS on x86_64+KVM —
  per-CPU ring pinning, 438 samples with kmalloc-payload verification
  (gfp/node/bytes checks on every record), drop accounting via LOST
  after a data_tail drain.
- Phase 2 Part B additions: in-kernel — pt_regs layout pins per arch,
  verifier ctx-extent scoping (OOB → EACCES), dispatch end-to-end
  (arg0 → lastval + parity cells exact), ret-probe blob contract,
  detach lifecycle. Guest — `test/kprobeload.c` (tarball rule):
  KPROBELOAD-PASS on x86_64+KVM — kprobe perf flavor open, SET_BPF +
  ENABLE, 50 uname(2) calls → counter delta exactly 50, last captured
  arg0 ∈ loader buffers.
