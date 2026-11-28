# eBPF Subsystem (Rux)

Status: **Phase 1 landed** (2026-11-29, `ebpf` branch); **Phase 2
Part A landed** (2026-11-29, `ebpf2` branch — perf_event array maps +
bpf_perf_event_output; Part B kprobe program type follows). The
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

## 7. Phase 2+ design (status per item)

1. **perf_event array maps** — LANDED (Part A, §2b).
2. **kprobe program type** — Part B (in flight on this branch):
   BPF_PROG_TYPE_KPROBE (id 2) with a pt_regs-shaped ctx per arch
   (see bpf/kprobe.rs — the ctx-size table and the argument-register
   offsets), a dispatch interface the fire sites call
   (`kprobe::fire_static` / a future full-register variant for the
   instruction-level kprobe machinery), attach through the perf
   kprobe flavor (dynamic-pmu slot; config1 = site name pointer).
   The interpreter/verifier need no engine changes — a new ctx extent
   + a new fire site.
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
