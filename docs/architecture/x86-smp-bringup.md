# x86_64 SMP bring-up (trampoline handshake)

Files: `kernel/src/arch/x86_64/smp.rs` (BSP driver, per-CPU areas),
`kernel/src/arch/x86_64/smp_trampoline.S` (real-mode blob at phys
0x8000), `kernel/src/arch/arch_floor/` equivalents via
`arch::unsafe` (INV-ARCH-SMP-*).

## Flow (as implemented)

1. BSP parses the ACPI MADT, numbers CPUs (BSP=0), and pre-creates one
   idle task per CPU with a heap kernel stack
   (`sched::init` — Linux-model pre-creation).
2. For each AP `cpu` (1..MAX_CPUS), the BSP:
   - resets the per-CPU slot (`cpu_number`, `lapic_id`, `started=0`,
     `cpu_online=0`, GS magic),
   - clears `TRAMP_ACK` to the 0 sentinel,
   - pokes the shared trampoline data block: `TRAMP_CPU` (u32 identity),
     `TRAMP_STACK` (this AP's boot-stack top out of the static
     `AP_BOOT_STACKS[cpu]`), `TRAMP_GSBASE` (`&PER_CPU[cpu]`),
     `TRAMP_ENTRY` (`ap_entry64`).
3. INIT → 10 ms → SIPI (MP spec sequence; a second SIPI covers a lost
   vector).
4. The AP walks real mode → 32-bit → long64 on the trampoline tables
   and loads the handoff words **in a fixed order**: stack, GS base,
   (GS shadow zero), then — only after all four words are consumed —
   stores `TRAMP_ACK = TRAMP_CPU` (the consume receipt), then jumps.
5. The BSP, after each SIPI, polls `TRAMP_ACK == cpu` (bounded spin,
   then one SIPI retry, then the bounded spin again) **before advancing
   to the next iteration**. Only after that does it poll the legacy
   `started` flag (set from `ap_entry64` after LAPIC/per-CPU init) for
   the online accounting.
6. `ap_entry64` switches CR3, brings up GDT/TSS/IDT/LAPIC, publishes
   `started`/`cpu_online`, parks (HLT, IRQs on) until boot completion,
   then joins the scheduler **on the idle task's own kernel stack**:
   `sched::init_secondary` registers the idle task as current, the
   entry switches `rsp` to that task's stack top (`rbp = 0`, a `call`
   into `cpu_idle_loop`) and never touches the boot stack again. The
   static `AP_BOOT_STACKS[cpu]` is bring-up scratch only — the idle
   task runs with the stack budget, the cache canary and the rsp0
   bookkeeping of every other task.

## Reference correspondence (aligned shape)

| This kernel | Reference kernel (x86_64) | Verdict |
|---|---|---|
| Shared trampoline data block poked per AP (`TRAMP_CPU`/`TRAMP_STACK`/`TRAMP_GSBASE`/`TRAMP_ENTRY`) | Real-mode trampoline data block poked per AP (`initial_stack`, `initial_gs`, `early_gdt_descr`, `initial_code`) | Same shape |
| INIT→10 ms→SIPI, optional second SIPI | Same MP-spec sequence in `do_boot_cpu` | Same |
| `TRAMP_ACK` consume receipt polled by the BSP before the next iteration's poke | `cpu_callin_mask` checkin polled by `do_boot_cpu` (timeout → CPU marked failed, BSP proceeds) before the next AP's poke | Same discipline (callin-before-next-poke); ours checks in at the trampoline itself, the earliest possible point |
| Late/duplicate AP detection (`AP-REENTRY` print on `started==1` at entry) | Ghost-start detection at `cpu_init` (online-bit already set → BUG) | Same class; ours is a print, see divergence (3) |
| Identity delivered through the poked per-CPU area (`PER_CPU[cpu].cpu_number`, read via `gs:[0]`) | Identity delivered through the poked per-CPU area (`gs:pcpu_hot.cpu_number`) | Same |
| The idle task continues on its own kernel stack (switched at the end of `ap_entry64`); the boot stack only carries bring-up | `initial_stack = idle->thread.sp` — the AP starts on the idle thread's regular task stack (`fork_idle()` is an ordinary `copy_process`) | Same |

## Divergences from the reference (recorded per policy)

1. **Check-in point.** The reference's callin bit is set from C code
   after some per-CPU init; our `TRAMP_ACK` is stored by the
   trampoline itself, immediately after the handoff words are loaded.
   This is a deliberate tightening (not a feature divergence): it
   bounds the shared scratch's lifetime to the exact consumption
   window, so the "BSP advances on timeout while a stalled AP is still
   mid-trampoline" state — reachable in the reference too on its
   callin-timeout path — cannot produce a torn handoff here. Cost: one
   u32 in the data block.
2. **Representation.** Our receipt is a u32 cpu value in the data
   block; the reference uses a cpumask bit. Representation detail only;
   no interface is exposed.
3. **Ghost-start handling is a print, not a BUG.** A duplicate start
   of an already-started CPU prints `AP-REENTRY` and continues where
   the reference BUGs. Kept as recorded divergence: the print keeps the
   forensics readable; no duplicate-start has ever been observed
   (the check has never fired), so the softer behavior is unproven
   against the failure it guards.

## The measured failure that motivated the ack (2026-11-30/12-01)

Pre-ack, the BSP advanced on `started` (set late, after LAPIC init) or
on timeout. Under host load (8 other QEMU guests), a vCPU stalled
between the trampoline's stack load and its GS load read a **torn
combination**: stack from iteration N, identity from iteration M. The
CPU then ran — permanently — on a boot stack slot that does not match
its reported cpu number, sharing it with the slot's owner:

- Panic scene (oh5): `CPU: 5 PID: 0` oopsing at `rip=0x0`
  (return address zeroed by foreign writes) with rsp/rbp inside
  `AP_BOOT_STACKS` slot 3 (64 KB slots); the stack window carried torn
  pointers (high half `0x01ffffff` over `0xffffffff`) and raw
  instruction bytes inside the audit-printer frames.
- Sampling: CPUs 2/3/5 resident in slots 0/1/3 (a systematic shift,
  three CPUs agreeing with the panic scene).
- The forensic print `smp: ap_entry cpu=N rsp=… bootslot=N`
  (one line per AP at entry, direct-console funnel) showed 7/7 correct
  at entry on an unloaded re-run — the tear is load-dependent, which is
  what pins it to the shared-scratch consumption race rather than a
  static mapping error.

With the ack, the tear is closed by construction: while an AP is inside
the trampoline the BSP is blocked in `wait_tramp_ack` and nobody
overwrites the scratch, so every AP reads a consistent
(identity, stack) pair however late or pre-empted it is.

## Invariants

- INV-ARCH-SMP-TRAMP-ACK: the BSP writes the data block only while
  `TRAMP_ACK == 0` (cleared at iteration start) and advances only after
  `TRAMP_ACK == cpu`; the AP stores `TRAMP_ACK` only after its last
  load of the block. The scratch therefore has exactly one producer at
  a time and consumers that finish before the next producer starts.
- The `started`/`cpu_online` flags keep their existing roles (online
  accounting, boot-completion gating) and are not part of the scratch
  lifetime contract.

## Forensics

- `smp: ap_entry cpu=N rsp=… bootslot=N` — one line per AP at entry
  (putc_brief funnel; AP-context `println!` never reaches serial).
  A `bootslot=-` (outside the array) or a mismatch with `cpu` is the
  tear signature.
- `AP-REENTRY!!! cpu=N` — duplicate start of a started CPU (ghost
  bring-up class; never observed).
