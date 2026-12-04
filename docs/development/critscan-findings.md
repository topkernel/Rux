# critscan findings ledger (2026-12-04)

Full-system scan for unprotected critical sections of the GS-shadow-race
family: a multi-instruction sequence whose correctness assumes "nothing
can interrupt here", broken by an IF-immune entry (NMI / #DB / #MC) or a
delivery-time fault. Reference kernel: linux-6.6 (read-only,
arch/x86/entry/entry_64.S, arch/x86/kernel/process_64.c, arch/x86/mm/extable.c).

One row per candidate. Dispositions:
- `fixed` — fixed on this branch (commit hash given)
- `stack-lane` — confirmed, fixed by the stack-align lane (commit given, verified here)
- `aligned-no-fix` — same pattern as the reference, or delivery-atomic; no fix needed
- `handed` — confirmed, fix belongs in a region the stack-align lane owns

Base: origin/stack-align f578d5b21 rebased to db9590134 (their lane
continued moving; critscan branch tracks it).

| # | Location | Window | Breaking entry | Reference same? | Disposition |
|---|----------|--------|----------------|-----------------|-------------|
| 1 | `kernel/src/arch/unsafe.rs` context_switch, FSGSBASE branch: `swapgs; wrgsbase; swapgs` (~10598 pre-fix) | 3-instruction bracket; ACTIVE/SHADOW GS bases exchanged mid-sequence | NMI/#DB landing inside the bracket desyncs the pair; every later %gs-relative access then runs on a user TLS pointer | No — the reference HAS the same dance (`__wrgsbase_inactive`, process_64.c:186) but runs it under `local_irq_save` AND survives IF-immune entries only because its paranoid entries read/restore the real base; Rux's unprotected bracket was root-caused 12-04 | stack-lane: 53b644c92 (single wrmsr shadow write, delivery-atomic — the reference's non-FSGSBASE form, process_64.c:457). Verified on origin; perf note: wrmsr is KVM-intercepted, the FSGSBASE fast path was cheaper — a measured follow-up can revisit with a state-preserving bracket |
| 2 | `kernel/src/debug/unsafe.rs` diag_read_qword -> hardlockup `print_frame_chain` (658) / nmi_cpu_backtrace (124) / dlspin put_kstack (171, 216) / memwatch fp walks | raw volatile at a caller-supplied rbp/sp-derived address; walk values can point anywhere | NMI-context #PF on an unmapped address = nested-fault reset | No — reference diagnostic walks use `copy_from_kernel_nofault` (extable probe) | stack-lane: f578d5b21 (`nmi_probe_read_qword`, INV-ARCH-TRAP-80). Verified; critscan fc9f7e870 additionally makes the routing tri-arch (their first version called the x86-only floor item and broke riscv64/aarch64 builds with E0433; their db9590134 patched around it with a non-extable volatile fallback on non-x86 — critscan supersedes that with the real per-arch probe on every arch) |
| 3 | `kernel/src/safety/frame.rs` KernelStackWindow::read_u64 — callers: taskdump.rs:551/795/975/1082/1251, hung_task.rs:398, allocwatch.rs:448, binder.rs:5435 (`parked_kstack_syms`) | bounds-check THEN raw volatile; window pages can be unmapped mid-walk by the vmap-stack reaper (`mm/vmap_stack.rs` reap_fn; the zombie watermark defers but does not prevent the unmap) | #PF in task/softirq/report context, no fixup entry -> kernel panic from a diagnostic read | No — reference defers stack vfree by RCU and its walkers use probe reads | **fixed (this branch)**: fc9f7e870 — per-arch extable probe `probe_read_kernel_qword` (x86_64/riscv64/aarch64 cores), read_u64 routed through it (INV-WINDOW-4); unit test `test_probe_read_kernel` exercises both arms through the real trap path |
| 4 | x86 NMI entry books NO preempt_count (`stub_nmi` -> `x86_nmi_entry` -> hardlockup::nmi_entry; `irqentry_nmi_enter` exists but is only wired on the riscv64 NMI flow) | whole handler | `in_interrupt()`/`in_atomic()` are false during NMI, so a #PF from an NMI that interrupted user/preemptible context routes through the demand-fill path (vma locks + handle_mm_fault IN NMI) if the fault address is user-range; kernel-range faults still reach the tail `fixup_exception` without locks | No — reference `exc_nmi` runs `irqentry_nmi_enter/exit` (books nmi-preempt; pagefault then sees `faulthandler_disabled`) | handed: the booking belongs in the NMI entry region the stack-align lane owns. Recipe: wrap the `nmi_entry` body (hardlockup.rs) with `crate::interrupt::preempt::nmi_enter()/nmi_exit()` (NMI_OFFSET already exists; per-CPU word, own-CPU-only writes — safe). Today's exposure is latent only: every NMI-reachable read is kernel-canonical (print_frame_chain rejects `fp < 0x8000_0000`; dlspin checks `(sp >> 48) == 0xffff`), so no NMI path can fault on a user-range address |
| 5 | `kernel/src/arch/x86_64/process.rs` flush_thread :87-88 (exec: wrmsr FS_BASE=0 + shadow=0); ARCH_SET_FS :138; ARCH_SET_GS :169 | two single-instruction MSR writes back-to-back | delivery-atomic: an NMI between them sees FS=0/shadow=0 (a consistent state); ACTIVE GS never touched | Yes — reference `wrmsrl(MSR_FS_BASE/MSR_KERNEL_GS_BASE)` same shape (process_64.c:332) | aligned-no-fix |
| 6 | `kernel/src/arch/unsafe.rs` set_tss_rsp0 (~16094): TSS.rsp0 store + PER_CPU.tss_rsp0 (Release) store | 2 adjacent 8-byte stores; consumers split: hardware uses TSS.rsp0 (regular user traps), stubs use the mirror (syscall_entry 947, paranoid user arm 833, NMI user arm 392) | NMI/syscall entry in the 1-instruction window uses the OLD mirror = outgoing task's stack — still live and mapped (outgoing task cannot be reaped mid-switch); benign-by-construction | Partially — reference has ONE copy (`cpu_tss.rsp0`, `pcpu_hot.top_of_stack`); the two-copy pair is a Rux layout consequence | aligned-no-fix (each store single-word; an entry view is always one consistent value; worst case is one syscall frame on the outgoing task's still-live stack) |
| 7 | CR4 RMW arms: cpu.rs:306 (FSGSBASE), :331 (SMEP), mpk.rs:73/:150 (PKE), asid.rs:88 | `read_cr4(); write_cr4(cr4 \| bit)` | an NMI cannot modify CR4 (handler touches no control regs); all sites run at boot bring-up before the NMI watchdog arms | Yes — reference setup arms CR4 bits identically (cpu_init) | aligned-no-fix |
| 8 | PKRU zone windows: mpk.rs zone_open/zone_close (`wrpkru` pairs) | between wrpkru pairs the key-1 zone is open | an NMI inherits the current PKRU; the NMI handler touches no pkey-tagged memory, so neither state can fault it | Yes — reference pkeys have the same NMI-window class | aligned-no-fix |
| 9 | context_switch CR3 reload (`write_cr3`, unsafe.rs ~10558) under IRQs-off | single instruction; an NMI mid-switch runs with either root | kernel-half mappings are global (direct map, G-bit), so NMI reads of kernel stacks/rodata resolve under either root | Yes | aligned-no-fix |
| 10 | kstack-reap vs in-flight walks (`mm/vmap_stack.rs` free_stack unmap + `flush_tlb_others` before VA recycle) | unmap window vs walkers holding no pin on the task/stack | reap unmaps under a diagnostic walk (rows 2 and 3) | Reference: RCU-delayed vfree (the same deferral shape as Rux's ARENA_EVICT_WATER watermark) + probe reads on the reader side | fixed via rows 2 (stack-lane) and 3 (critscan): every walker is now fault-safe, so a mid-walk unmap costs a stopped walk, not a panic |
| 11 | trap.S swapgs pairing discipline: TRAP_STUB user arm (189), bad-iret repair (8: block, 205-217), trap_exit `cli; pops; swapgs; iretq`, paranoid_entry/exit (724-800) — both forms state-preserving | entry/exit tails | covered by the paranoid design; NMI/#DB landings in these windows see a consistent base | Yes — faithful port of entry_64.S error_entry/paranoid_entry incl. FENCE_SWAPGS fences | aligned-no-fix (trap.S is stack-lane territory; nothing found to hand over) |
| 12 | `parked_kstack_syms` lifetime: reads `t.thread().sp` + window words of a possibly-exiting task (binder.rs:5435 dump path, sc207 releases the pid-hash bucket before printing) | task exit -> reap (watermark-delayed) vs walk | row 3's probe converts the unmap race into a stopped walk; the bounds window itself stays correct (bottom/top from the Task header, stable fields) | Partially — reference pins the stack (get_task_stack) | fixed via row 3 (probe); a Task pin would be the belt-and-braces follow-up, not required for correctness now |

| 13 | `kernel/src/tests/p2_own_stack_switch.rs:76` (stack-align db9590134) reads `smp::hardirq_stack_inuse_flag` — a function that never existed; the x86_64 unit-test build failed E0425 (their debug/release builds skip tests/) | compile-time | n/a | n/a | **fixed (this branch)**: fbe23dd59 — the 11-line cross-CPU-safe getter next to PER_CPU |

| 14 | `kernel/src/tests/mm_pcp.rs` "pcp freed frames return from the cache (no leak)" — reproducible FAIL on x86_64 unit-test boots (critscan runs 1 and 3) | n/a | n/a | n/a | **not critscan's**: reproducible on `db9590134` + accessor-only (none of this branch's code in the tree; run/x86-base-plus-accessor.log — 2062/2063 with the same single failure; the base alone does not even build the unit-test kernel, E0425 on their p2 test). Arrived in the stack-align delta f578d5b21..db9590134 or is x86-boot load-coupled; riscv64 passes it (2218/2218). Handed to the stack-align lane with this evidence |

## Scan coverage notes

- GS/FS base writers outside the entry stubs: exhausted via wrmsr/MSR
  constant grep — context_switch (row 1), flush_thread (row 5),
  arch_prctl (row 5), smp.rs load_per_cpu_base + boot.S +
  smp_trampoline.S (bring-up, pre-NMI, single instructions — aligned).
- NMI-reachable reads: x86_nmi_entry -> nmi_cpu_backtrace (regs-only
  prints + read_cr2 + taskdump_raw_line writes), nmi_entry ->
  timer_count (atomic array), cpu_state().current (atomic slot),
  t_pid/adopt_task/comm (stable Task-header fields, heap pages are
  never unmapped), now_ns (CSR read), put_sym (ksyms rodata
  binary search), print_frame_chain (row 2). No other raw memory reads
  reachable from NMI.
- IF=0-assumption windows: CR4/EFER/CR3/PKRU rows above; per-CPU
  pointer games (cpu_id() -> PER_CPU[cpu]) are NMI-stable (NMI never
  migrates a task).
- CURRENT_PT_REGS / GRQ_SITE stamps / RSP0_TASK / hardirq_stack_inuse:
  all single atomic stores — an NMI view is always one consistent value
  (confirms the stack lane's audit (b) of f578d5b21).
