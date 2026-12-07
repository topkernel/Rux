# Per-CPU access: the two legal forms (INV-PCPU-1)

Every per-CPU datum in Rux is a static array `[T; MAX_CPUS]` indexed by
the CPU number. The CPU number is one instruction (`mov %gs:0`,
`arch::cpu_id()`); reaching the element is a second instruction. In
preemptible task context an interrupt between the two can schedule the
task out, and the global run queue resumes it on a different CPU
(measured: 67.7% of switch-ins — 37592 of 55520 in one traced boot).
The second instruction then uses the OLD CPU's index on the new CPU and
reads or writes the old CPU's row.

Consequences observed before the fix (Ubuntu 24.04 x86_64): a task
acting as another task (`current` — fixed by INV-ARCH-SMP-27), another
CPU's live preempt count zeroed (INV-ARCH-SMP-28), a task scheduling as
another task (the `__schedule` slot read), softirq pending bits raised
on a CPU whose irq-exit never sees them, tasklets queued on a vec
nobody drains, a parent's SIGCHLD lost, TLB shootdowns skipping a CPU
that still holds stale entries.

## The rule (INV-PCPU-1)

**A CPU number read in preemptible context may not index a per-CPU
array.** Reaching this CPU's element is either:

- **Form 1 — the scoped CPU pin** (`percpu::pin()` /
  `percpu::pin_irqsave()` + `CpuPin::elem(&ARR)`), or
- **Form 2 — a single-instruction word** (`percpu::CpuWord` token;
  on x86_64 the storage is a `PerCpu` field reached with one
  `%gs:`-relative instruction).

Both are in `kernel/src/percpu/` (`#![forbid(unsafe_code)]`; the raw
edges live in `kernel/src/percpu/unsafe.rs`, declared outside the tree
as `crate::percpu_edges`).

### Form 1: the scoped CPU pin (the reference's local_lock / get_cpu)

```rust
let p = crate::percpu::pin();          // preempt_disable(), then read the CPU number
let row = p.elem(&SOFTIRQ_RAISED);     // THIS cpu's element, tied to the guard's lifetime
row.fetch_add(1, Ordering::Relaxed);
drop(p);                               // preempt_enable()
```

- `pin()` disables preemption BEFORE reading the CPU number, so the
  number cannot go stale for the guard's whole lifetime (INV-PCPU-2).
  `pin_irqsave()` additionally saves and disables interrupts (the
  reference's `local_lock_irqsave()`) — for data this CPU's interrupt
  handlers also touch.
- The guards are `!Send` (a pinned identity cannot cross threads) and
  `#[must_use]`.
- Nesting is harmless: contexts that are already non-preemptible
  (hardirq, softirq, an IRQs-off raw-lock section, an outer pin) just
  bump and drop the count.
- A pin must NOT be held across anything that can sleep (INV-PCPU-3):
  allocation slow paths, sleeping locks, I/O waits. Fast path under the
  pin, slow path outside — the reference's local_lock discipline in the
  page allocator. A preempt-count bracket taken on one CPU and released
  on another is the stranded-bit family: never let a pin span a context
  switch (`__schedule` drops its pin the moment the GRQ's irqsave lock
  holds IRQs off, never across the switch).
- Ownership scopes the disabled window: an early return cannot leak
  the count the way a manual disable/enable pair can. That is the
  Rust-native shape of local_lock — see
  `docs/architecture/rust-native-register.md`.

### Form 2: single-instruction words (the reference's this_cpu_*)

```rust
static NEED_RESCHED: CpuWord<{WORD_NEED_RESCHED}> = CpuWord::new();
NEED_RESCHED.store(1);        // x86_64: one `mov dword ptr gs:[0x60], imm/reg`
let was = NEED_RESCHED.load();// x86_64: one `mov eax, dword ptr gs:[0x60]`
NEED_RESCHED.or(bit);         // x86_64: one `lock or`
```

On x86_64 the word's storage is a field of the per-CPU area the GS base
points at (`PerCpu` in `arch/x86_64/smp.rs`), so the token methods are
one `%gs:`-addressed instruction each: load/store are plain `mov`,
`or`/`and` are `lock` RMWs, `xchg` is the exchange, `fetch_add` is
`lock xadd`. Remote CPUs use `load_of(cpu)` / `store_of(cpu, v)` (the
reference's `per_cpu(pcp, cpu)`). On riscv64/aarch64 the token owns a
plain array and takes the pin around each access — same call sites,
two or three instructions.

Correctness never DEPENDS on form 2 — form 1 already fixes every site.
Form 2 is for the words the whole machine touches. Words that took it
(the offset is `offset_of!`-asserted, INV-PCPU-4):

| word | PerCpu offset | token |
|---|---|---|
| NEED_RESCHED | +0x60 | `sched::NEED_RESCHED` |
| SOFTIRQ_PENDING | +0x64 | `softirq::SOFTIRQ_PENDING` |
| RCU_DYNTICKS | +0x68 | `rcu::RCU_DYNTICKS` |

Already there before this round: `preempt_count` (+0x18,
INV-ARCH-SMP-28) and the scheduler slot (+0x48, INV-ARCH-SMP-27). The
0x80 per-CPU stride is unchanged.

## The gate

`scripts/percpu_gate.py` fails when `cpu_id()` is used to index a
per-CPU array outside `scripts/percpu_gate.py`'s `ALLOWLIST` of files
with a context-verdict reason per static (hardirq / softirq / irqsave
lock held / boot-only / panic / STAT misattribution-only). Run it
directly or with `--baseline <rev>` to prove the allowlist only
shrank. To fix a flagged site: convert it (form 1 or form 2), or — if
the site is provably non-preemptible or only misattributes a statistic
— add an allowlist row with the verdict in the reason.

## Audit method (the round that introduced this module)

For every per-CPU static and every `cpu_id()` call site: decide the
execution context (hardirq / softirq / under an IRQs-off spinlock /
explicit preempt_disable / preemptible task context), then decide what
a wrong-CPU element would corrupt: (a) scheduling/RCU/softirq/IPI/
allocator state — FIX; (b) an unprotected race with the real owner
CPU's tasks — FIX; (c) only a statistic — STAT (convert when cold,
leave with an allowlist verdict when hot). The verdicts and numbers
live in the per-CPU round of
`docs/architecture/safety-and-performance.md`.

## Pitfalls (read before converting a site)

- A pin must not be held across anything that can sleep (INV-PCPU-3).
- Taking a pin inside a spinlock-held region is fine; taking a
  sleeping lock while pinned is a bug.
- Contexts that are already non-preemptible nest harmlessly.
- A pin that spans a context switch splits the preempt count (the add
  lands on the blocking CPU's word, the drop on the resuming CPU's).
  `__schedule` is the worked example: pin at entry, drop at the GRQ
  acquire.
- Do not fix a wrong count by healing: an invariant violated at a use
  site panics there (repo policy — no heal paths).
