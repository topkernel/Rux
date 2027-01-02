# Safety and speed, together — the evidence ledger

Thesis (user directive 2026-11-03): a reader's first objection to a
fast new kernel is "they must have skipped the safety machinery to get
the speed." This ledger exists to answer that objection with evidence,
continuously: **Rux is safer by construction AND at or ahead on
measured performance — because the same architecture delivers both.**
Every entry cites a verifiable artifact; the ledger grows with every
merged round (AGENTS.md rule). This is the argumentative companion to
the technical register (rust-native-register.md).

## 1. The core claim, in one architecture
In a C kernel, safety and speed trade off: runtime checking, safer
idioms, and the debugging toolchain (KASAN/lockdep-class builds) cost
real cycles, and the language cannot keep memory-safety bugs out of
the fast path at all. In Rux, the safety checks that matter run at
COMPILE TIME and vanish from the fast path — so the fast design and
the safe design are the SAME design. The performance entries in §3
are each annotated with the safety property their design carries.

## 2. Safety, measured

### 2.0 Safe-by-construction surface
All non-arch kernel paths are `no_std` safe Rust. The unsafe-consolidation
campaign (per-statement narrowing + safe-function repatriation completed
2026-11-28) holds the entire unsafe surface in
**18 audited per-subsystem `unsafe.rs` files plus `tests/`** — the machine gate
(`scripts/gate_unsafe_mainline.py`) is green repo-wide (rc=0): zero
unsafe outside the audited files, with **401 files carrying file-level
`#![forbid(unsafe_code)]`** so a violation is a compile error. The
dual-series meter reads **3,936 unsafe lines = 0.99% of 397,552
`kernel/src` physical lines (tests/ excluded)** — block series 1,329
blocks / 3,661 lines (0.92%), `unsafe fn`/`unsafe impl` series 165
items / 275 lines (0.07%); the campaign arc: 22,881 lines = 5.76%
post-collection (2026-11-27) → 3,936 = 0.99% (2026-11-28). Every unsafe
region is per-statement granularity — a statement stays inside `unsafe`
only when the compiler demands it (E0133), so each region is a
compiler-verified necessity; 73 safe functions were repatriated from the
arch floor file to their home subsystem files, and `arch/unsafe.rs`
holds the arch floor at 2,181 unsafe lines of its 25,343. Every audited
region carries its INV
contract (Primitive INV index at the bottom of this file); 157 Kani
harnesses, 1,104 proptests, 4 SPIN models, Miri on the verify crate
(generated ledger: docs/development/tcb-ledger.md; security-design.md §0).

**INV-UACCESS-1 (user-copy soundness, unsafe-slim round, 2026-11-19):**
user-memory access outside `arch/` routes through `arch::uaccess_safe`
(`copy_out`/`copy_in`/`read_user`/`write_user`/`clear_user`/
`strnlen_user`/`futex_cmpxchg_u32` and the typed `UserPtr<T>`/
`UserSlice` handles). Soundness contract, held inside that one module:
the kernel-side operand is proven by the type system (`&[u8]`/
`&mut [u8]`/`T: Copy` — no drop glue, no partial writes), the user side
is access_ok-checked and faults through the exception table, so ANY
user address value is sound to pass and a bad one reports uncopied
bytes / `None` / `false`. Handles are `!Send`/`!Sync` (they alias user
mappings valid only for the current syscall on the current CPU). Call
sites carry no `unsafe`.

**INV-KPTR-1..5 (owned kernel allocation, unsafe-slim round 3 lane A,
2026-11-19):** `safety::ptr::KPtr<T>` is the kernel's `Box` for
device-visible memory: INV-KPTR-1 construction is the single audited
`alloc` edge (null-checked, layout derived from the same `T` as the
eventual dealloc); INV-KPTR-2 uniqueness gives safe `Deref`/`DerefMut`
(exactly one owner, the `Box` aliasing contract); INV-KPTR-3 drop
deallocates with the same `Layout::new::<T>()` — the layout-drift
bug class is structurally closed; INV-KPTR-4 `as_ptr`/`phys`/
`into_raw`/`from_raw` are the DMA escape hatches (block must stay
alive while the device holds the address; re-adopt exactly once);
INV-KPTR-5 device-written memory is read via `read_volatile`, never
plain `Deref`.

**INV-SREF-1..3 (machine-lifetime shared references, round 3 lane
A):** `safety::ptr::StaticRef<T>` holds a shared view of storage that
outlives the machine (INV-SREF-1: static / boxed-once registry /
deliberate leak — each `from_parts` site names its storage), hands
out only `&T` (INV-SREF-2: mutation stays behind the storage's own
lock), and preserves provenance (INV-SREF-3: no offset arithmetic
inside the type; projections re-audit via `map`). The INV-BLKDEV-1
gen_disk hand-out generalized.

**INV-DMA-1..3 (device-shared carve, round 3 lane A):**
`safety::dma::DmaBlock` is one allocation carved into disjoint typed
slots for virtqueue-style rings: INV-DMA-1 single tracked allocation,
`Drop` deallocates with the stored layout; INV-DMA-2 `carve*` checks
alignment, bounds, and disjointness (append-only frontier) and the
owning block outlives its slots (both live in the same struct);
INV-DMA-3 device-written fields are read only through the
bounds-checked volatile paths, so accesses are neither torn nor
elided.

**INV-MMIO-1..3 (device-register window, round 3 lane A):**
`safety::mmio::MmioRegion` is a bounds-checked volatile window:
INV-MMIO-1 construction at probe carries the mapping proof;
INV-MMIO-2 every accessor checks `offset + width <= len` before the
access (an out-of-range offset panics loudly — a driver bug — instead
of walking foreign memory); INV-MMIO-3 all accesses are volatile.
Fence discipline (device ordering) stays with the driver.

**INV-SAFECALL-1..3 / INV-SAFECAST-1 (unsafe-fn-call discipline,
round 3 lane A):** an unsafe fn whose precondition discharges once
gets exactly ONE safe wrapper (INV-SAFECALL-1) whose signature makes
violations impossible or loud (INV-SAFECALL-2), and the unsafe
original is never routed back through the wrapper or itself at its
own call sites — the round-2 self-recursion class (INV-SAFECALL-3).
`safety_cast` is the transmute-shaped edge: size assert first, ONE
audited `transmute_copy` (INV-SAFECAST-1). The `safe_call!` macro
generates wrapper boilerplate with the unsafe call existing only in
the expansion.

### 2.1 The bug taxonomy v1 (round-3 sweep, 2026-11-03)

Method. The sweep covered the entire bug history available to this
repository: all 3,358 deduplicated non-merge commit subjects reachable
from main (cherry-picks across lanes deduplicated by subject), of which
2,702 are kernel-code subjects after excluding docs, session logs, LTP
scan results, test drivers, and instrumentation-only commits; the lane
hunt ledgers (docs/development/wildwrite-hunt.md,
docs/archive/r74-scribble-hunt.md, docs/development/review-coverage.md,
docs/development/security-posture.md); and the fix diffs themselves.
Every subject matching a corruption/race/panic vocabulary (169
candidates) was individually adjudicated, and each memory-corruption
row below had its fix diff inspected to establish WHERE the defect
lived: inside an explicit `unsafe` block / arch assembly / an unsafe
interior (raw-pointer or `UnsafeCell` metadata structures), or in safe
code. Containment-only commits (heals, guards, tripwires) are not
counted as bug rows; revert-and-reland pairs count once. Known limits:
a corruption bug whose commit subject carries none of the vocabulary
could escape the candidate net — the hunt ledgers were cross-checked
to bound this, and any later find appends a row here.

Classification: (a) memory-corruption class — the kernel itself read
or wrote memory it should not have (overrun, UAF, double-free,
race-on-memory); these are the CVE classes in C-kernel history.
(b) logic/semantic — wrong behavior with in-bounds, correctly-owned
memory (syscall parity, protocol semantics, lock discipline without
corruption, accounting drift). (c) safe-language panic surface — a
defect that manifested as a caught, loud panic instead of silent
corruption.

**The decisive table — every (a)-class bug found in the campaign
history, with residency:**

*Defect inside an explicit unsafe block, arch assembly, or unsafe
interior — 24 rows:*

| # | Bug (root cause) | Residency | Citation |
|---|---|---|---|
| 1 | kthread pt_regs zeroing: `write_bytes` element-count overrun (168×168 B on x86_64, 28,224 B past the frame; 28 KB-102 KB on the three arches; zeroed live buffer-cache/inode blocks — the defect behind the WalkClaim revert) | explicit `unsafe {}`, kernel/src/process/kthread.rs | d047afad |
| 2 | riscv64 trap.S `.Lfrom_user` stored live sp into ti_user_sp before the SPP origin check (thread_info smear producer #1) | arch asm, trap.S | c1539f6e (hunt: r74-scribble-hunt.md) |
| 3 | riscv64 trap.S sp→ti_kernel_sp propagation unvalidated — corrupted sp written verbatim, every consumer propagates it (smear producer #2; R85 anchors ksp at stack top on every touch) | arch asm, trap.S | 8b8bdd16 |
| 4 | ret_from_fork_user set ti_kernel_sp to the heap-allocated PtRegs — later trap frames pushed onto heap objects (FsStruct cwd Vec corrupted) | arch asm, trap.S | 08cdc1bcba76 |
| 5 | x86_64 entry left EFLAGS.DF dirty — user-set DF reversed `rep movsb`, kernel copies wrote N−1 bytes below destination (the x86 scribble-engine root: smashed saved registers, return addresses, lock words) | arch entry asm | e70702240725 |
| 6 | aarch64 trap.S restore-tail paired `ldp` at the wrong slot offsets (every restored x23..x30 from its neighbour) + SPSR.M tested on a clobbered register (EL1 traps returned corrupt) | arch asm, trap.S | 92799345 |
| 7 | aarch64 boot.S stored the vector-table base into dtb_pointer (latent; repaired later in boot; review-caught) | arch asm, boot.S | 6e808eea |
| 8 | x86_64 copy_kernel_mappings cloned the kernel root's low half into every user mm — fork/teardown demoted and freed device-window tables another tree still linked; buddy reused the frame and later walks read/wrote through recycled file data (self-propagating .text scribbler; closed by the kernel-half device alias + fixmap shape) | unsafe PTE walks, arch/x86_64/mm/mmu_init.rs | 963832aa0d5c (+27559fe4 guard, 7350fc30/d58d0221 stamps) |
| 9 | riscv64 copy_kernel_mappings copied kernel L1 entries that also pointed at user L0 tables — child execve overwrote parent PTEs; child exit freed the parent's L0 through the stale link | `unsafe fn copy_kernel_mappings` | 7a497838615b |
| 10 | address-space teardown ran put_page/rmap/free_pages on framebuffer DEVICE frames — page_desc accounting of unrelated descriptors corrupted | unsafe leaf walks, mmu_init.rs | 5332954b02c2 |
| 11 | early-boot page-table frames (memblock-allocated, not reachable from the kernel root walk) never stamped boot-permanent — teardown freed them twice in one walk (aliased links; the recycled-frame family) | unsafe tree walk/stamp, mmu_init.rs | d58d0221fb10 (+7350fc30) |
| 12 | buddy split left the final block unmarked as allocated — same memory handed out multiple times (FdTable 8 KB Vec corrupted; fork hangs) | allocator interior (UnsafeCell metadata arrays) | 016b3fa192f3 |
| 13 | review Wave-2 trio: remap_page rebuilt leaf PTE with a page number where a vaddr belonged; swap-out freed pages under live PTEs; buddy descriptor transitions outside the zone lock | unsafe PTE/buddy paths, review-found pre-merge | be73c63873f7 |
| 14 | virtio desc allocator reset reclaimed descriptors of in-flight requests + one shared used.idx for all cores (per-core completion confusion, stale data returns) | unsafe MMIO/shared rings | 9810e1313aea |
| 15 | virtio net TX DMA programmed with virtual addresses; MMIO register offsets off-spec; global-counter completion race (probabilistic stale reads) | unsafe MMIO writes | d5144ab7df81 |
| 16 | do_exit woke the parent before schedule() — parent reaped (freed) the still-running child; the freed Task's ti_cpu (−1) sign-extended through trap.S `lw` into per-CPU index corruption | raw `*mut Task` protocol + trap.S | 3b39b73270c6 |
| 17 | secondary CPU enabled timer IRQs before tp held a valid Task; the trap WFI-skip dereferenced garbage sepc (unmapped phys) — nested fault, loud panic (no silent read: the MMU caught it) | unchecked deref in trap path | 33b954a70b5a |
| 18 | devfs stored `Arc::as_ptr` without an owning clone — dangles when the map entry drops (review-found) | safe storage → unsafe deref boundary | 69f456923298 (F7-02) |
| 19 | KILLDUMP walked unpinned raw task pointers — freed mid-dump, poisoned tid printed, deepest boot page-faulted | dfx unsafe raw pointers | d14d9403bec7 |
| 20 | scheduler tick dereferenced a garbage cgroup_ptr (deterministic 0x652a... value; producer = the page-table teardown family of rows 8-11) | `unsafe { &*ptr }`, sched/cgroup.rs | 5393d3aa8a84 |
| 21 | io_uring SQE index read from the user-shared ring used unchecked in `kvirt.add(idx * 64)` raw-pointer read (review-found) | unsafe raw-pointer arithmetic | 5465735f8999 (F15-12) |
| 22 | ext4 write_group_descriptor `from_raw_parts` length taken from on-disk desc_size over a 32-byte struct — 64-byte read/write, on-disk descriptor fields corrupted | unsafe block, ext4 | 8bbb94fd534d |
| 23 | CR0.WP never set — supervisor stores ignored page-table RW bits; kernel-mode uaccess wrote through COW/share protections (cross-mapper content bleed with no trace) | boot asm config omission | 12f82297e85b |
| 35 | ptrace took 256 bytes (the riscv64 `user_regs_struct`) as the register set on every architecture; the x86_64 trap frame is 168 bytes, so PTRACE_SETREGS, SETREGSET and POKEUSR at 216..255 stored up to 88 bytes past the frame into the tracee's kernel stack, under the tracer's control (review-found: the frame overrun of a work-in-progress fix was read back against the base) | unsafe `copy_nonoverlapping`, process/unsafe.rs | 2b26b32c6 |

*Defect in SAFE code, corruption executed through a trusted unsafe
boundary — 11 rows:*

| # | Bug (root cause) | Residency | Citation |
|---|---|---|---|
| 24 | vmscan freed when `refcount <= 0` — the underflow arm freed a page another CPU had already freed (the zone double-free enabler; "same PFN to two owners") | safe comparison in mm/vmscan.rs driving a safe-signature free | f4b67f669f0d (F10) |
| 25 | page_cache stale puts: two failed decrements of one invalidated page each released the same frame (the convicted zone double-free stream) | safe release logic, fs/page_cache.rs | f4b67f669f0d (R14-16) |
| 26 | exec init early-return path dropped the RAII guard — PID 1's freshly built page tables freed to the zone while init kept executing on them | safe code omitted `mem::forget`, process/exec.rs | 7350fc304fe8 (pt 1) |
| 27 | Task::address_space `Option<Arc<MmStruct>>` swapped with no synchronization against foreign-task readers cloning the Arc — a racing clone resurrected freed memory and the resurrected Arc's drop ran MmStruct teardown twice on one pgd | safe lock-protocol omission (both accessors are safe fns) | 33960134670b |
| 28 | pty construction chain ran ~71 KB deep in the 64 KB kernel stack — spill zeroed the adjacent heap page (GDB watchpoint convicted `Spinlock<TtyInput>::new` memcpy below stack bottom) | safe-code stack depth; no guard page at the time | 7eeb5cb149ae |
| 29 | 80 KB packed kstack slot overrun on riscv64 (test kernel nests deeper; adjacent heap data corrupted — getpriority read nice=-120) | sizing decision in safe config; canary added only at re-land | f793c63f → fee7774fc468 → gated re-land 488955a38fa3 |
| 30 | ti_cpu steering TOCTOU (wake-affinity + deferred-exit-notify steers gated on an unlocked on_cpu read) — task ran on CPU A with ti_cpu=B; every subsequent schedule booked against the wrong task (upstream of the scribble/double-run engines) | safe unlocked check-then-write | ed236fffee63 |
| 31 | GRQ keyed-lock swap discarded the returned guard — the lock silently released at end-of-statement, every critical section ran unexcluded (CFS-timeline btree corruption panic family; convicted by 13-boot paired bisection) | safe API misuse; guards are `#[must_use]` since | 2b092c49, convicted b1fe066f/623c4736; mechanism corrected 75dbf637 |
| 32 | recvmsg family re-fetched the user iovec array after validating it — a racing thread redirected scatter copies to unvalidated addresses (review-found) | safe TOCTOU protocol | 32fd359f |
| 33 | PCACHE_SHARED defined as bit 10 — bit 10 is PPN[0] in Sv39, every shared mapping aliased a frame 4 KiB off the cache page (silent neighbour-page corruption; caught in snapshot review before any boot ran it) | safe constant at the unsafe PTE boundary | 6b49140ba1c6 |
| 34 | `add_block_to_inode` attached the new block to a COPY of the caller's inode — the caller's snapshot stayed stale (old i_size/extents); the htree directory writer then recomputed a colliding logical index and resolved its own leaf through the stale snapshot to block 0, writing a directory leaf over the primary superblock (dirent data over bytes 0-2K, sb magic smashed). Caught pre-merge by the htree verification probe + post-boot e2fsck; fixed by taking `&mut` and updating the caller's copy (fs/ext4/namei.rs) | safe copy-instead-of-mutate signature — staleness/ownership decision in safe code | 6d4f69e60 |

| 34 | preempt_count leak carriers (sc69-sc73: guard add/drop split across task contexts) left user-bound tasks permanently unpreemptible/unswitchable until the tick-side PREEMPT-HEAL stripped the count MID-KERNEL — the theft that produced the HZ=1000 sampling-rig crash family (wild-PC #UD/#PF/#GP, double-run cpu slots, measured 4/4 300 s lmbench+sample windows on b8ccee477) | repair at the one provably-safe boundary: user return (all guard frames unwound, count must be 0) zeroes stranded bits in the task's own context; kernel-thread carriers still rely on the tick heal, the upstream producer hunt stays open | b9957277b (UR-PC-REPAIR; evidence: live LEAK-ORIGIN captures pid 1 cnt=4 / pid 311 cnt=2, fdreapd PARK-REFUSED with the small_alloc class lock as outermost acquire) |

**Boundary rows — corruption-class consequences without a kernel
memory-safety violation** (counted separately, not in the 33): wrong
content or wrong bookkeeping delivered to the right addresses, the
corruption landed in user memory or on disk via legal stores:
mremap in-place expand over merged-VMA neighbours (gnome-shell heap
corruption, canary clobber at +0x21000; 56fc7e8b760e); the R71
file-position race on a shared `Arc<File>` (pages filled from the
wrong offsets — .text containing .rodata; c17f6ec07d63); VMA surgery
atomicity (MAP_FIXED piece drop, munmap zap window — thread stacks
lost VMAs while PTEs stayed live; 56b2baebf6cf); ext4 stale extents
aliasing reallocated blocks + symlink inline string freed as bitmap
bits + inode alloc off-by-one (on-disk corruption; 2f9763fc9e10,
f4b67f669f0d F1); the program break kept per-TASK instead of per-mm —
a thread's stale snapshot made its malloc_trim brk shrink munmap live
heap pages of the same process (x86 GNOME campaign boot-01: shell +
gdbus thread SIGSEGV on one heap page, one fault inside brk itself;
riscv face was pango/FcInit, c127e4bc1 — per-mm authority + per-mm
brk_lock, A/B 3/12 boots hit -> 0/12, f6e3b8837).

**The statistic, corrected from the draft claim.** The draft said
"every memory-corruption-class bug found lived inside an
explicitly-audited unsafe block; zero in safe code." The sweep
falsifies the strict form and replaces it with the residency split:
**35 memory-corruption-class bugs; 24 had the defect inside an
explicit unsafe block, arch assembly, or an unsafe interior (raw
`*mut Task`/cgroup protocols, `UnsafeCell` allocator metadata); 11 had
the defect in safe code — and every one of those eleven is an
ownership/refcount/lock-protocol/stack-depth/staleness decision that
safe Rust does not type-check today, executed through a trusted unsafe
boundary or an unguarded stack.** Zero pointer-expression defects (indexing
overrun, iterator invalidation, format-string, wild pointer
arithmetic) ever appeared in safe code: the classic C expression-level
classes are compile errors here. The one safe-code would-be
out-of-bounds WRITE (the pcp refill race, below) was stopped by the
bounds check and surfaced as a loud panic. Six of the 33 were caught
by code review before any boot ran them (rows 7, 13, 18, 21, 32, 33).
The honest reading: the language removed the C-class pointer bugs
from 100% of the safe-code surface; the remaining safe-code risk is
concentrated exactly where ownership is manual (physical frames,
page tables, cross-task lifetimes) — which is what the §5 gaps
register and the typed-guard/typed-key work attack.

Honesty notes from the same hunts: instruments get convicted too —
PTGUARD/FREEGUARD were misdiagnoses (mapcount=−1 was the
PAGE_MAPCOUNT_BIAS sentinel; e61f7a3a36e2), and the first PT_LEDGER
hash design produced false DOUBLE-FREE reports plus real frame leaks
(626658991200); the 2b092c49 "latent GRQ race" theory was wrong (the
discarded-guard mechanism above replaced it). Negative results with
receipts stay in the record.

**Bug classes structurally absent from safe code**: buffer overruns
(bounds-checked slices), use-after-free/double-free of Arc-owned
objects (ownership; row 18 shows the raw-pointer-storage boundary),
data races on typed shared state (Send/Sync), iterator invalidation
(borrowck), format-string injection (typed formatting). The classes
that dominate C-kernel CVE history cannot be expressed here outside
audited unsafe.

### 2.2 Panic surfaces enumerated, not latent
The kernel's panic paths are a designed surface (checked UTF-8 on
userspace-writable strings, bounded slot namespaces, stack-slot
recycling guards) — each found instance eliminated with a regression
test, not filed as a CVE class. Receipts (class (c) from the sweep —
caught loudly, each row a fix): the pcp refill race whose racing
store hit a bounds-checked index and panicked instead of writing past
the row ("index out of bounds: the len is 32 but the index is 32",
165ee5fcebc0); the UTF-8 printer family on userspace comms
(f0c57182 / 3ad32b9e); the stale negative-memo null-deref panic
(ea26d923); the mmprof scalar-slot namespace indexing panic
(276c2e70); the dfx switch-table array panic (363401cd); the memwatch
PFN→site bound panic on >2G RAM (cbd41b40); R81 garbage-pid print
hardening (2c044bb5); the R73 KERNPANIC stack-walk bound and dump
latch (9777f195); the taskdump lockless-timeline scan panic
(bf995f2a); the ext4 empty-index-root `idxs[0]` panic (b70a5deb);
the aarch64 trap-report regs[31] out-of-bounds (363ac70b); the binder
dead-proc `expect()` replaced by a bounded warning (619bf4b6); the
  timer same-CPU IRQ-reentrancy family (186a00b6); the Wave-1
  one-step-kill/panic class, 11 items (83d0b691), and the get_cwd UB
  + UTF-8 cmdline panic fix (830e3f8c). Test-harness-only panics
  (unit-test Vec drop) are excluded by method.

### Bug-class ELIMINATED by structure: the guard add/drop cross-task
split (p23-percpupreempt, 2026-11-28)

The sc69-sc73 family (a guard's +PREEMPT_OFFSET booked by the
acquire-time task, its -1 landing on the release-time task after a
switch inside the bracket) had three layers of treatment stacked on
it: the 119th per-CPU booked-task stack + remote
release_hardirq_base_on, the s14 IRQ-PAIR capture, and the
UR-PC-REPAIR boundary fix. The preempt_count per-CPU migration
(reference form pcpu_hot.preempt_count) removes the split surface
itself: a bracket's add and sub always hit the same cpu word.
Measured on the HZ=1000 sampling rig (the load that produced the
family's crash faces): IRQ-PAIR-SPLIT x0 and IRQ-BOOK-SPLIT x0
across every window of the final rig batches — the booking-discipline
probes, kept leakhunt-gated as migration witnesses, are silent by
construction. Remediation machinery that existed only because counts
could strand on innocent tasks is deleted (-2.2k lines): PREEMPT-HEAL,
PARKED-HEAL, PICK-PC-ZERO, WAKE-HEAL, the parkwalk, and the booking
stack. The schedule()-entry base check now mirrors the reference's
__schedule_bug clamp (report + preempt_count_repair + proceed) and
the user-return repair acts on the cpu word at the same provably-safe
boundary. Gates on this tree: riscv64 unit suite 1792/1792, x86_64
unit suite 1711/1711 (kernel_hz=100), tri-arch builds rc=0.

### Regression-class ELIMINATED: the tick-accounting collateral of the
same sweep, and the diagnostic wild-store it exposed (scribble-hunt,
2026-11-29)

The 385eddfab deletion swept out a contiguous tail region of
scheduler_tick that was NOT keyed on the per-task count: the tick-side
accounting engine itself (CFS update_curr + the check_preempt_tick
slice test, RR slice rotation, Deadline CBS throttle, RT bandwidth
tick, cgroup v2 cpu tick, RLIMIT_CPU/ITIMER/POSIX-CPUTIME delivery,
and the freed-slot TICK-GHOST lane). Nothing could tick-preempt a
running task any more: its sum_exec_runtime/vruntime froze at pick
(board census: MONOPOLIST act=0ms forever, RUNQ-STRAND vr/ts frozen,
need_resched stuck at 0 while rip advanced), so any runnable task left
linked against a busy incumbent with no further wake events stranded
forever — the fsperf p5e hand-off face (STRAND-ID spam, board wedge at
p5e on every uninstrumented stock-probe boot of post-series tip;
first-bad is 385eddfab by content: 8aa99950e still carries the block,
385eddfab deletes it, the intermediate series commits do not build).
Restored verbatim from 385eddfab^; the block compiles against the
current edges unchanged.

The same hunt closed the second producer the fsperf lane handed over
(the "wild store into a freed heap lock" face): the schedtrace
unix_wait_round park diagnostic derived the owning socket as
queue - offset_of!(UnixSocket, wait_queue), valid only for wait_queue
parks — the send path parks on the TARGET's peer_wait (offset 0x208
vs 0x1d0), so the derived pointer sat 0x38 bytes past the object and
the spinlock the diagnostic then ACQUIRED was &RecvQueue.charge
(obj+0xf8). The captured DEADLOCK line's locked=0xf8 was the
queued-bytes charge (248 bytes pending), never a lock word; on an
empty queue the same code wrote held_word/0 INTO the charge counter —
a genuine wild store into a live kernel object corrupting queue room
accounting, and on a nonempty queue a permanent non-preemptible spin
(the monopolist that stranded the cpu0-pinned peer). The print now
names the queue address and the lock-free waiter hint: no derived
deref, no data-path lock from a diagnostic. This is the
instrumentation-must-not-distort class: a hunt probe held the same
locking protocol as the data path through a mis-derived pointer.

Census honesty rode along: the 1 Hz STRAND-ID scan's not-traced arm
(ago = u64::MAX for any task the 32-slot pick-trace side table never
recorded) printed false strand rows for the healthy p5f child on every
board; it now requires the exec clock to be frozen across sweeps (the
RUNQ-STRAND freeze test).

Acceptance (same rig as the fsperf wedged runs, stock probe = the
wedge-inducing amplifier shape, q35 KVM smp2/2G): 8/8 boards complete
PBENCH DONE rc=0 (5 uninstrumented + 3 with fuxstuck+schedtrace), zero
DEADLOCK and zero STRAND-ID signatures; pre-fix tip wedged 1/1
uninstrumented and carried the charge-lock DEADLOCK face under
schedtrace. Gates on the final tree: x86_64 release rc=0, riscv64
build rc=0, aarch64 build rc=0, riscv64 unit suite all-pass (private
rootfs), mainline unsafe gate rc=0.



### Bug-class CLOSED: the packed-layer lying slot (heapaudit lane, 2026-11-29)

The buddy layer has had the R9-14/R17-A per-page free-bit double-free
tripwire since the zone OnFreelist family, but BOTH packed layers below it
accepted a free of an already-free slot on a partially-free page silently
(slab.rs checked only the completely-empty boundary; small_alloc.rs
documented the hole in its own magazine block comment — "the magazine only
defers the moment"). The freelist self-loop that results hands THE SAME
slot to two owners: the overlapping-allocation face behind the OH
btree-node parent-link wedges (USER_KEYRINGS leaf 144 B / internal 240 B
both land in slab cache 256, whose page neighbors are exactly the
129..256-byte Vec-growth population; a node's parent link is its first
qword). Fix: out-of-band per-page IN-USE bitmaps in both layers, checked at
both slot transitions under the existing class/cache locks (alloc arm: a
set bit means the freelist handed out a live slot -> retire + taint +
GUARD_ALLOC_COLLIDE; free arm: a clear bit means double/foreign free ->
refuse + taint + GUARD_REFUSED). Magazine fast paths never touch the bits
(zero fast-path cost); the deferred-free invariant is what makes the
deferred double free refuse at flush time. Also closed the forensic gap
that made the scribble-hunt face possible: the 16 MiB static slab region
had NO span probe (every slab-resident object resolved to "no live
allocator span") — slab_region_span() over a torn-tolerant INV-MM-4 probe
edge is now wired into both deadlock-printer resolvers. Offline proof
(host verify crate, no QEMU): the copied pre-fix model PROVES the overlap
(double free -> two allocations return the same slot), the guarded model
refuses it, and a proptested owner-oracle holds the
slot-in-freelist<=>bit-clear invariant over random sequences — 1154/1154
verify tests (6 new INV-HEAPAUDIT-1..6). Memory cost: ~1.25 MiB .bss of
guard tables. Gates on this tree: x86_64 build rc=0, default-arch build
rc=0, aarch64 rc=0, riscv64 rc=0, mainline unsafe gate rc=0; make test
deferred to the merge gate (the OH capture owned the machine during this
lane).


## 3. Performance, measured (each fast path IS a safe path)
- lmbench, same host, same accel, both kernels under one q35+KVM rig
  (kernel e264a64b, standing table 2026-11-03): 4 rows ahead of the
  reference — lat_ctx −s64 2: 1.98 vs 6.71 µs (3.4x), lat_pipe 5.11
  vs 13.30 µs (2.6x), lat_proc exec 62.9 vs 87.43 µs (1.39x),
  lat_syscall fstat 0.099 vs 0.118 µs (1.19x); the rest of the swept
  rows in the 1.17-2.28x band, both directions recorded
  [docs/test/lmbench-report.md]. Safety pairing: the measured switch
  path carries typed per-CPU storage whose guard lifetime IS the
  interrupt-disabled window (D-7) and keyed locks whose nestings are
  compile facts (D-11) — the fast rows run on designs whose IRQ/lock
  discipline the compiler checks, not on removed checking.
- Typed timer wheel (D-19): timer lock holds per op 924→697 ns class
  at matched volumes, nanosleep 772.6→662.7 ms — AND six timer-misuse
  classes (mixed-clock compare, periodic-Wake, zero interval,
  one-shot+interval, spent-guard misuse, double-cancel) became
  compile errors, verified by planted rustc catches on the real tree.
- WalkClaim lock-free dcache reads: stat 0.64→0.42 µs, open
  1.128→0.889 µs — AND reader progress became a type property (the
  SeqCst bank claim is the only currency the lock-free reads accept;
  no RCU protocol discipline to get wrong).
- vm-op fast path: mmap 72→30 µs under load, 749 ms tail → 2-3 ms —
  via an allocation-free leaf walk; the safety pairing is the
  ownership shape itself: the walk that cannot allocate cannot
  OOM halfway, and the translation artifact it removed (a
  cond_resched per chunk) was our own bug, not a checked cost.
- x86_64 context-switch levers: lat_ctx −s64 2 4.97→2.07 µs (−58%),
  −s64 8 4.68→1.94 µs (med-of-3 interleaved A/B; FSGSBASE + lazy FPU,
  PCID armed where hardware reports it) — pairing: the lazy-FPU move
  was verified against an FP-free kernel binary (no compiler-emitted
  FP to trap on), and the PCID arm-on-every-CPU class that would have
  #GP'd was itself fixed and boot-verified (af464fb9).
- p5 IPC family re-banks (perf-gate-baseline.md, 2026-11-01 board,
  main@afc41b8b): p5b_dgram 318.6→23.1 µs (−93%), p5c stream
  276.5→24.9-26.8 µs (−90-91%) — pairing: the wakeup-preemption gate
  and idle-CPU steering that produced the win sit behind keyed lock
  nestings (futex bucket→GRQ), and the cost side (tick-quantized
  wake→run ~10 ms behind an incumbent, both hog regimes) is banked in
  the same table — the ledger keeps the cost next to the win.
- Consolidation-layout A/B (release/LTO same-rig, perf-opt lane
  2026-11-27, pbench_boot q35 KVM smp2 2G, ABAB interleaved r1/r2 plus
  one reversed-order r3, main a6d1cdc2a vs archive f1900270e — both
  release+LTO): IPC family p5a_pipe 0.276→0.180 µs (−34.7%), p5c_stream_write
  0.331→0.220 (−33.5%), p5c2_stream_send 0.286→0.230 (−19.4%),
  p5c3_stream_wrecv 0.290→0.230 (−20.8%), p5e_stream_send 0.276→0.220
  (−20.1%), p5b_dgram_send 0.266→0.210 (−20.9%), p5b_dgram_recv_peek
  0.536→0.471 (−12.1%); fs family p6_stat 0.356→0.281 µs (−21.1%),
  p6_unlink 11.030→9.317 µs (−15.5%), p6_getdents 33.888→32.150 µs
  (−5.1%, boundary). Attribution: base..main carries ONLY
  consolidation commits in process/ipc/net/sched/sync/timer/mm/fs, so
  the family win is the code-move second order (layout/inline), no
  single wrapper to name — disassembly proof: base's 11 surviving
  non-inlined PtTable::from_phys wrapper calls on the page-fault path
  are ZERO on main, and the syscall-entry chain is fully inlined in
  both kernels. The ledger keeps the cost next to the win: the same
  board's p6_write_fsync +13.6% is a reproduced regression (min
  parity → wait-latency distribution shift, not wrapper cost —
  disassembly shows zero surviving consolidation-wrapper call sites on
  the commit/flush path; hunt continues); p2_ctxsw +2.0% is below
  threshold, recorded as flat. Safety pairing: the moved code is the
  same audited-unsafe collection, INV contracts unchanged — the win
  costs no audit surface (the inlining is the compiler doing more with
  the same contracts).
- TLB-shootdown lazy mm_cpumask (x86_64, OH boot lane 2026-11-12):
  every munmap/fork-COW/mprotect/COW-fault used to BROADCAST a
  full-TLB-flush IPI to all 8 CPUs — /proc/interrupts on a pristine
  OH boot counts 4,031,356 shootdown IPIs by t=200 s (~20k/s; each a
  KVM-intercepted LAPIC write plus a remote full flush that destroys
  the remote's working set). The per-mm cpu_mask (set at switch-in
  before the serializing CR3 write, cleared at switch-away where the
  plain CR3 write's full flush makes it sound; grow-only under PCID)
  drops the count to 10,209 — 395x fewer, 99.7% of the shootdown
  traffic gone — with flush semantics unchanged (remotes still
  full-flush; the mask only decides WHO can hold entries). Safety
  pairing: the mask's ordering argument is documented at the field
  (MmStruct::cpu_mask) and the lazy clear is PCID-gated so the
  NOFLUSH regime keeps the conservative grow-only mask.
- fs metadata family (same board): stat 200.9→71.1 µs, openclose
  512.9→156.3 µs, append 657.2→77.4 µs, mkdrmdir 22,814→2,757 µs —
  the D-8/D-12/D-13 write-through jbd2 + batched-publication stack;
  pairing: the same batching removed the sync-write cost class while
  keeping crash-consistency write-through (fsw counters show no new
  sync-write class outside provisioning).
- open/close registry empty-gates + per-CPU file ids (sysmm-2x lane
  2026-11-17, 9b7a9aef3): every regular-file open paid
  LEASE_TABLE.lock+scan (break_lease's conflict probe) and every
  File::drop paid FOUR more global lock pairs + scans (flock release,
  inode-open unregister's lease leg, oasync unregister) with all
  tables empty — the default boot state. Live-entry mirrors
  (FLOCK_COUNT/LEASE_COUNT/OASYNC_COUNT, the RECORD_LOCK_COUNT
  pattern) collapse each to one Acquire load. Safety pairing: the
  0-read vs racing-first-insert soundness argument is documented at
  each site — an insert runs inside flock/fcntl on a held File
  reference, and File::drop runs only after the last reference died,
  so the Arc refcount Release/Acquire chain orders the dropping CPU
  after the inserter's length store; file_id moved to per-CPU counters
  (cpu<<56|local) whose uniqueness argument (registries compare
  equality, never order; a racing same-CPU fetch_add still yields a
  distinct id) is at the field. Measured: lmbench open med 0.931→0.829
  µs (−11%, interleaved 3+3, SMP-8 KVM).
- VMA-range-bounded fork/teardown leaf scans (sysmm-2x lane
  2026-11-17, 1aa932fd4): munmap leaves emptied leaf tables behind
  (unmap_pages never frees them), so a fork-heavy parent carries 36
  leaf tables for 61 present PTEs and both whole-tree walks (fork COW
  copy, mm teardown) scanned all 512 PTEs per table — 18k streamed
  loads per fork+exit, the 20 µs mm_cow + 18 µs drop_ptfree phases of
  the SMP-8 fork decomposition. Both walks now scan only the PTE
  windows the VMA snapshot covers (8-window stack array; no-coverage
  tables and degenerate shapes keep the FULL scan so an orphan-PTE
  invariant break still frees what it finds — the defense is the
  fallback, not the assumption). Measured: forkprof-armed p4_fork_exit
  med 107.4→56.6 µs; the wall-clock row stays dominated by a bimodal
  51-69/90-107 µs child wake-to-run amplitude (sched/wakeup family,
  handed off with the forkprof evidence in run/SYSMM-2X.md).
  p3b_fault_cow unchanged (0.601-0.611 both arms) — the walk change
  does not touch the fault path.
- Emptied-leaf-table free in munmap behind a TLB-flush epoch + pcp
  table allocs (fork-frag lane 2026-11-17, 746678591): the SOURCE of
  the sysmm-2x fragmentation finding closed. munmap now unlinks a leaf
  table whose full 512 entries are raw-zero and frees the frame only
  after every CPU that ever loaded the mm completed a full TLB flush
  taken AFTER the PMD clear (per-CPU TLB_FLUSH_EPOCH incremented at
  the end of the shootdown IPI handler — the fire-and-forget flush
  finally has an ack side; drains at munmap entry/exit, fork and
  exit). The free never outruns the proof: a table frame reaches the
  allocator only with every stale paging-structure-cache holder
  flushed. Walker safety is by the same invariant the PTE lock always
  owned: the fork COW walk and teardown re-read the PMD entry INSIDE
  the per-table chunk (an unlinked table reads invalid, never a
  dangling dereference); ptrace/coredump walks take the target mm's
  PteLock (cold paths). Table allocations now use the per-CPU pageset
  fast path (the data-page discipline; the GFP slowpath stays out of
  the PteLock context). Measured (pbench SMP-8 KVM): p4_fork_exit
  68.6→39.0 µs vs reference 12.9 (5.31x→3.02x), p4_fork_exec
  77.2→44.3 vs 25.7 (3.00x→1.72x), quiet-host single boots; interleaved
  3+3 at host load 6-8: 89.7→49.1 / 66.5→46.6. forkprof: 36.0→7.0
  leaf tables per fork, mm_cow 22→5 µs, drop_ptfree 17→7 µs. Clean
  small-parent shape NOT regressed (lmbench lat_proc fork 46.3→45.2
  interleaved med); p3b_fault_cow 0.601→0.571-0.591. Lever C
  (deferred last-Arc mm drop via mmdropd kthread) measured
  NET-NEGATIVE (p4_fork_exec 44.3→76.0 µs — wake IPI + RCU-grace
  poll per queued mm on busy CPUs) and was reverted; record in
  run/FORK-FRAG.md. Full anatomy: run/FORK-FRAG.md.
- Geekbench multicore class: parity-to-ahead of the reference on the
  same host (7139 vs 7027, 4-CPU pinned class) — pairing: it runs on
  the D-1 global run queue, the single structure the wake/pick census
  adjudicates on every accepted quiet boot (TERM-DESCHED 8±2 /
  WAKE-REFUSED 32±4, exact across the board since 2026-10-25); the
  design that makes the workload fast is the design the safety
  instruments reason over.
- Trace records sequence per CPU, merge by timestamp (oh-tracepc
  round, 2026-11-06): the ONE global fetch_add every armed trace
  record paid (both CPUs, sys_enter+sys_exit+kmem class) became a
  per-ring counter + read-time timestamp merge — the reference's
  local_t/__find_next_entry shape, so cross-CPU recording no longer
  shares a cache line. Same-rig A/B (q35 KVM SMP2, debug kernels,
  events armed via the reference-parity trace_event= boot param):
  pbench p1_null median unchanged (0.701 µs both) while the tail
  recovered toward the events-off floor — p99 1.403→0.741 µs (−47%),
  avg −2.6%; p2_ctxsw median −3.4%; armed OH boot kernel ticks in the
  early window −1.4% at the same SA ladder (51/51 inserts, ceiling
  8301 both). Events-off census A/B identical (TERM 0/0, WAKE-REF
  0/0, zero panics) — the disabled path is byte-identical
  (p1_null 0.290/0.290 µs medians). Pairing: per-CPU sequencing
  removes the shared mutable state rather than narrowing a race
  window around it; the merge order is now a timestamp property the
  renderer asserts, not a global counter's arrival order. Artifacts:
  oh-tracepc TASK.md §5-7, run/ab-analyze.sh outputs
  (run/oh-abp1[ab]-*, run/oh-abe1[ab]-*, work/pbench-pb[oa]-[ab]-*).
- Unified-track vDSO (vdso-rearm lane, commit 4c0cabe85, 2026-11-15):
  clock_gettime syscalls per OH boot 8,259,773 → 0 (name-only
  same-rig A/B, tok-r4fix vehicle, KVM q35 SMP2 4G, 780 s;
  −29.4 CPU-s = −2.0% of the box, −26% total syscall volume),
  nanosleep avg and the GRQ lock-site avg flat, zero panics both arms
  — AND the speed came from a correctness construction: the kernel
  clock and the userspace vDSO now read ONE anchor under one seq
  protocol with identical arithmetic (bit-identical tracks — the
  property LTP clock_gettime04's strict adjacent-pair test enforces),
  where the previous fast attempt needed per-CPU correction spread
  and had to be disarmed. The seq word doubles as the writer lock
  (cmpxchg even→odd), eliminating the multi-writer publication tear
  as a class rather than narrowing it; the page is user-RO precisely
  because the kernel trusts its words. LTP clock_gettime04 6/6 incl.
  the vdso variants and both COARSE clocks. Artifacts: vdso-rearm lane
  run/VDSO-REARM.md, run/pa-vdsorearm-{a,b}-serial.log.

- close(2) grace-wait elimination (oc-rc, 2026-11-17): the
  unconditional-increment fd lookup made every close(2) wait out an
  RCU grace period (~250-330 ns) before its close decisions; the
  conditional-acquisition rework runs the decisions at the
  last-strong-reference drop (closer's own context — the strict
  userspace-observable timing is PRESERVED) and frees the ArcInner
  after an asynchronous grace via a parked Weak (call_rcu shape).
  p6_openclose 0.681 -> 0.591 µs, p6_read_cached 1.002 -> 0.912 µs
  (pbench KVM smp8, med-of-3; reference 0.371/0.551). Safety
  pairing: the once-only close op is decided by the refcount
  transition itself (exactly one drop-to-zero — the stale-flag and
  grace-observation hazard classes are structurally gone), the
  reader's failed CAS is EBADF (the reference fget race outcome),
  and the ArcInner layout the CAS depends on is boot-asserted, so a
  toolchain change fails loudly instead of corrupting. riscv64 make
  test 1328/1328. [run/OC-RC.md, lane worktree oc-rc]

- O_DIRECT fresh-write unwritten allocation + completion-time
  conversion, and delalloc reservations (fio-delalloc, 2026-11-18):
  the fresh 1 MiB direct write allocated written extents and
  breaded/zeroed/dirtied every fresh block — synchronous garbage
  reads, 256 dirty cache victims per op, and a cache-resident target
  set that forced the data off the direct path. The reference shape
  (unwritten extents at submit, bios over them, bulk state conversion
  at completion — ext4_map_blocks(PRE_IO) + iomap_dio_complete ->
  ext4_convert_unwritten_io_end_vec) took the fresh row from 3429 to
  4000-4800 MiB/s, EQUAL to the overwrite row (fio KVM smp8 med-of-3,
  same-window interleaved vs main). Safety pairing: conversion now
  runs AFTER the data is device-acked — data-before-metadata ordering,
  so the crash window between data and extent-state flip exposes
  unwritten extents (readers see zeros) instead of preallocation
  stale bytes (the strictly safer exposure; the old shape documented
  the stale-bytes window as the NJ stance). The delalloc reservation
  skeleton moves buffered-write ENOSPC to write(2)
  (ext4_da_reserve_space shape): concurrent writers on a nearly full
  fs can no longer race past the zero-free gate and strand
  unflushable dirty pages — the dirty-balloon bug class the
  falloc-wedge lane documented is refused at the reservation gate,
  with the file consistent (probe battery T9: partial land, size ==
  landed, read-back clean). Gate discipline caught the skeleton's own
  representation costs: pbench boards measured p6_append 4.9 -> 27+
  µs (O-files-ever-written total scan) and +24% (per-block BTreeSet)
  before merged runs + an exact counter brought it to +10.9%
  in-band — the boards gate what the functional battery cannot.
  37/37 probe battery, fio verify=md5 clean (direct + buffered),
  riscv make test 1333/1333. [lane worktree fio-delalloc
  run/FIO-DELALLOC.md]

## 4. Nothing traded away
The compatibility checklist stands while both ledgers hold: 345+
syscalls with reference-matched semantics; LTP 1,059/1,869 and
climbing (35→524→801→945→1,005→1,059); unmodified Ubuntu 22.04 to a
GNOME Shell desktop; unmodified OpenHarmony with 135+ services; three
architectures from one tree. Speed did not cost compatibility; safety
did not cost speed.


### Primitive INV index (the literal registry — gate-verified)

Every `INV:<id>` artifact row in the sidecar must resolve here. One
line per id; the contract lives in the owning module.

- **INV-BLKDEV-1** — GenDisk registry + driver ABI (drivers/blkdev, L5)
- **INV-CBYTES-1** — CopyBytes byte-image family (kernel/src/safety/bytes.rs)
- **INV-CBYTES-2** — CopyBytes byte-image family (kernel/src/safety/bytes.rs)
- **INV-DMA-1** — DmaBlock device-shared carve (kernel/src/safety/dma.rs)
- **INV-DMA-2** — DmaBlock device-shared carve (kernel/src/safety/dma.rs)
- **INV-DMA-3** — DmaBlock device-shared carve (kernel/src/safety/dma.rs)
- **INV-FOR-1** — hunt-era forensics edges (kernel/src/dfx/forensics_edges.rs, L5)
- **INV-FOR-2** — hunt-era forensics edges (kernel/src/dfx/forensics_edges.rs, L5)
- **INV-FOR-3** — hunt-era forensics edges (kernel/src/dfx/forensics_edges.rs, L5)
- **INV-KPTR-1** — KPtr owned allocation (kernel/src/safety/ptr.rs)
- **INV-KPTR-2** — KPtr owned allocation (kernel/src/safety/ptr.rs)
- **INV-KPTR-3** — KPtr owned allocation (kernel/src/safety/ptr.rs)
- **INV-KPTR-4** — KPtr owned allocation (kernel/src/safety/ptr.rs)
- **INV-KPTR-5** — KPtr owned allocation (kernel/src/safety/ptr.rs)
- **INV-LOCK-5** — primitive contract (see owning module)
- **INV-LOCK-7** — primitive contract (see owning module)
- **INV-MMIO-1** — MmioRegion register windows (kernel/src/safety/mmio.rs)
- **INV-MMIO-2** — MmioRegion register windows (kernel/src/safety/mmio.rs)
- **INV-MMIO-3** — MmioRegion register windows (kernel/src/safety/mmio.rs)
- **INV-NETARC-1** — socket-file Arc recovery (net/mod.rs, L5)
- **INV-PCP-1** — primitive contract (see owning module)
- **INV-RING-1** — SpscRing lock-free ring (kernel/src/safety/ring.rs)
- **INV-RING-3** — SpscRing lock-free ring (kernel/src/safety/ring.rs)
- **INV-SAFECALL-1** — safe_call discipline (kernel/src/safety/call.rs)
- **INV-SAFECAST-1** — primitive contract (see owning module)
- **INV-SCE-1** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-2** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-3** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-4** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-5** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-6** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-7** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-8** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SCE-9** — sched framework edges (kernel/src/sched/edges.rs, L1)
- **INV-SLOT-1** — OnceSlot publish-once singletons (kernel/src/safety/slot.rs)
- **INV-SREF-1** — StaticRef machine-lifetime storage (kernel/src/safety/ptr.rs)
- **INV-SY-1** — sync framework edges (kernel/src/sync/edges.rs, L1)
- **INV-SY-3** — sync framework edges (kernel/src/sync/edges.rs, L1)
- **INV-SY-7** — the RCU state family (kernel/src/sync/unsafe.rs): `RcuData` sits in a
  static array and `RcuNode` in a static, so their addresses are stable for the life of the
  kernel; every `rcu_seg*` edge mutates or reads one cpu's segmented callback list, which only
  that cpu touches and only with its interrupts disabled (`call_rcu`, `rcu_core` and
  `rcu_do_batch` bracket their edits with `local_irq_save` — the disabled interrupts are the
  list's lock, the reference's `rcu_lockdep_assert_cblist_protected()`); `rcu_head_setup` and
  `rcu_cb_invoke` write and read the two words of an `RcuHead` its owner handed to `call_rcu`,
  which belongs to the list from the enqueue to the end of its callback; `rcu_container_of`
  subtracts an `offset_of!` the caller computed on its own type.
- **INV-UACCESS-1** — UserPtr family (arch/uaccess_safe.rs)
- **INV-WINDOW-1** — KernelStackWindow stack reads (kernel/src/safety/frame.rs)

## 5. Honest gaps register v1 (what the reference kernel carries that Rux does not YET)
Credibility ordering: by-construction answers first (where the
reference needs tooling because the language cannot provide the
property), then what Rux has with artifacts, then partials, then
absents stated plainly. Each absent names what closing looks like.

**By construction (the property is the language, not a build option):**
- Memory safety of the non-unsafe bulk — the reason KASAN-class tools
  exist in C. Evidence: 3,936 unsafe lines = 0.99% of `kernel/src`
  physical lines, confined to 18 audited per-subsystem `unsafe.rs`
  files plus `tests/` (§2.0), 401 `forbid(unsafe_code)` files,
  §2.1's zero pointer-expression defects in safe code.
- Bounds-checked indexing everywhere in safe code (FORTIFY-class).
  Receipt: §2.2's pcp refill race — the would-be OOB write panicked
  at the check (165ee5fcebc0).
- Data-race freedom for typed shared state (KCSAN's heap-object
  target class). The safe-code races found (§2.1 rows 27, 30-32) were
  lock-protocol omissions on manually-owned lifetimes — not
  type-expressible races.
- Iterator/borrow invalidation, format-string injection — compile
  errors in safe code.

**Have, with artifacts:**
- SMAP on x86_64 with EFLAGS.AC brackets (~55 ns/bracket,
  security-design.md L2); capability bit read from CPUID leaf 7
  EBX[20] (the G1 register-read bug is fixed, 763e9f3c; boot-log
  assertion from live CR4+CPUID, bec6c79b); zero SMAP-VIOL beacons
  across the suite (D-18).
- CR0.WP from earliest boot (12f82297; §2.1 row 23).
- No identity/physical-memory window: MMIO behind kernel-half alias
  windows, bootstrap identity map unlinked after boot (D-17); a bad
  user pointer faults instead of returning kernel bytes (x86_64 suite
  1194/1194 with the window gone).
- User-space W^X: NX on x86_64 user mappings, PT_GNU_STACK consulted,
  READ_IMPLIES_EXEC honored (1de56837).
- seccomp STRICT/FILTER engine gated before dispatch +
  PR_SET_NO_NEW_PRIVS (security-posture.md; LTP prctl02/04).
- Capability model: 41 CAP_* constants (CAP 0..40,
  security/capability.rs) with UAPI numbering, exec transitions with
  rollback, no_new_privs; enforcement breadth partial (below).
- Kernel-stack guard rails: per-slot canary (R18-2), KSTACK-HW depth
  probe, freed-stack ring with 0xC3 free-paint (dfx-gated) — the
  stack-protector + overflow-detection analog for kernel stacks.
- Deferred-free quarantine for teardown-raced objects
  (mm/deferred_free.rs; the call_rcu idea, wall-clock so preempted
  readers are covered).
- Oops/panic discipline: oops path with the reference report shape,
  panic_on_oops sysctl, panic= reboot, pstore console capture.
- Unified tracepoints (tracefs, D-15): disabled site compiles to one
  load + test + branch (verified in release disasm), +18-19 ns per
  enabled record, +0.12% image — ftrace-class observability.
- Verification rig with no reference-kernel analog: 157 Kani
  harnesses, 1104 proptests, 4 SPIN models, Miri, loom on the sync
  mirror (S-1).

**Partial:**
- lockdep-class lock debugging: typed lock keys make the named
  nestings compile facts (D-11) and the preempt-count census/heal
  adjudicates phantom-bracket classes (model-vs-reality MISS = 0
  banked); a full runtime held-lock graph over the whole tree is
  absent. Closing: extend the keyed coverage to the remaining
  nestings; a debug-build held-lock bitmap is the drop-in shape.
- Refcount hardening (refcount_t-class saturation/leak semantics):
  page/frame refcounts are plain atomics. Two of §2.1's ten safe-code
  corruption bugs (rows 24-25) are exactly the class a checked
  Refcount newtype catches. Closing: typed Refcount with
  decrement-must-hit-zero-to-free as the only free path.
- Data-frame free vs shootdown completion (found by the fork-frag
  lane 2026-11-17 while building the stricter table-free protocol):
  unmap_pages frees DATA frames inside the PTE lock, BEFORE the
  fire-and-forget flush_tlb_others_mm IPIs complete — a remote CPU of
  a MULTI-THREADED mm holding a stale writable TLB entry can touch a
  reused frame until its flush lands. Single-threaded mms are sound
  (mask = self, local flush covers); the table-free protocol now
  carries the proof the data path lacks (TLB_FLUSH_EPOCH acks). The
  reference batches data frees behind completed shootdowns
  (mmu_gather). Closing shape: route order-0 data frees from
  same-mm shootdown paths through the epoch list (or wait-variant
  shootdowns) for CLONE_VM mms; owner: mm lane, evidence
  run/FORK-FRAG.md §gaps.
- Arithmetic hardening in release builds: overflow-checks are off in
  the release profile (Cargo.toml), on in dev. Closing: one line plus
  a measured boot/perf cost through the merge gate.
- KASAN-style allocator poisoning breadth: today's poisoning is
  task-page paint + header audits + the buddy-meta shadow, all
  dfx-gated (metawatch, R83); no redzones on small_alloc. Closing:
  build-flag redzones and poison-on-free in small_alloc/slab.
- LSM surface: a Linux-like hook point exists; selinuxfs is a
  label-carrying compat mount, permissive by construction
  (security-posture.md). Closing: policy parse + AVC decisions.
- Namespaces: PID and UTS real (PID since 1bde7490), mount real as a
  per-namespace copy of the mount table (no propagation), IPC and user
  partial (the user namespace grants no capabilities; `capable()` has no
  namespace argument), net a stub, cgroup and time absent (read
  2026-12-24; the earlier "PID and IPC real, net/user/mount stubs" line
  is superseded). Closing: the reference semantics one namespace at a
  time (security-remediation-plan.md items 1.8 and 2.17).
- Capability enforcement breadth: 41 constants, about 100 `capable()`
  sites covering 32 of them (counted 2026-12-24) vs the reference's
  ~120; the 9 without a site belong to subsystems Rux does not have.
  Open: namespace-aware checks and file capabilities on exec
  (security-remediation-plan.md items 1.11 and 2.17).

**Absent (plainly):**
- KASLR: the offset field and plumbing exist; no entropy source is
  wired at boot (posture row). Closing: RDRAND/seed at entry, boot
  print of a varying offset.
- Kernel text/rodata W^X tightening: the image is mapped RWX
  (riscv64) / RW without NX (x86_64); no mark_rodata_ro pass exists
  (posture row). Closing: post-init RO flip + a dfx page-table walk
  tripwire.
- Compiler stack-protector / shadow-call-stack instrumentation: none
  today (the kernel-stack canary above is kernel-side, not
  compiler-generated). Closing: rustc stack-protector attribute +
  build flag, cost measured through the gate.
- Hardened usercopy (allocation-region whitelists): access_ok bounds
  checks only. Closing: a per-object usercopy-region check at the
  uaccess capsules.
- Module signing: moot today — the module surface is registration
  only (no runtime code loading, kernel/src/module/mod.rs); when a
  real loader lands, signature verification must ship with it.
- KCSAN-class watchpoint race checker: absent; §2.1 shows the
  residual safe-code race classes are protocol-level. Closing: a
  watchpoint checker is a project, the loom/Kani mirror covers the
  primitives it can.
- eBPF-class runtime mitigation channel (security-design L6): absent.
  The base exists (kernel/src/bpf: verifier and interpreter, tracepoint
  and kprobe programs, every command behind CAP_BPF or CAP_SYS_ADMIN);
  the mitigation channel is the part that is missing.
- The reclaim daemon of the reference's memory controller (`zswapd` in
  mm/zswapd.c, working by the per-cgroup score and ratios and the
  available-buffer targets): absent. The files the memory manager
  service opens exist since 2026-12-23 (`memory.app_score`,
  `memory.zswapd_single_memcg_param`, `memory.avail_buffers`;
  fs/cgroup.rs) and store and report what is written to them, and
  nothing is reclaimed by those values: under memory pressure this
  kernel has the page cache and the OOM killer, no graded reclaim of
  anonymous memory. The other files of the reference's two tables
  (mm/memcg_control.c, mm/zswapd_control.c: `memory.name`,
  `memory.force_shrink_anon`, `memory.force_swapin`,
  `memory.ub_ufs2zram_ratio`, `memory.active_app_info_list`, the
  zswapd pressure event and the rest) are not there; the service did
  not open one of them in the boots of 2026-12-23. Closing: the daemon
  in the reference's shape, then the files as a service opens them,
  each through the gate.
- kptr_restrict: the knob exists (fs/procfs/sysctl.rs, default 0) and
  /proc/kallsyms follows it; /proc/[pid]/stack and wchan do not, and
  the test images leave the knob at 0 (posture quick rows). The item-by-
  item comparison against the reference kernel and the rounds that
  close the remaining gap are in
  [../development/security-remediation-plan.md](../development/security-remediation-plan.md).

### 5.1 The irreducibility register (D-round ledger, round 5 — 2026-11-20)

The per-block proofs the <=5,000-line plan requires: for every unsafe
family that survived the round-5 conversion, what it reads, why no safe
shape exists, the reference kernel's counterpart, and the containment.
Owners are named files; the blocks live there and nowhere else.
Territory context: lane L5 converted drivers/dfx/interrupt/net from
5,036 dual lines to ~1,900; what follows is what could NOT convert and
why, family by family.

**F1. Stale-handle task forensics** — owner
`kernel/src/dfx/forensics_edges.rs` (INV-FOR-1/2/3) + the hunt modules'
walkers (scribble 192L, leakorigin 190L, r83hunt 107L, treehunt 78L,
wildwatch 190L, softirq's bracket-leak, preempt's orphan/pair scans).
*Reads:* `*mut Task` handles captured one tick ago by a census or IRQ
record and read NOW — the task may have exited and freed in between;
kernel-stack qwords via captured frame pointers; seed words at guarded
pages. *Why no safe shape exists:* the diagnostic exists BECAUSE a typed
invariant is suspected broken; its input is a handle whose liveness no
type can prove — a `TaskRef` acquisition would either resurrect the
liveness claim (unsound) or refuse (and the hunt reports nothing). The
reference's equivalents do the same: `sched_show_task` dereferences
tasks under `tasklist_lock` without refcounts, the hung-task checker's
`do_each_thread` reads, KASAN's quarantine walks. *Containment:* every
read is <=16 bytes, volatile, value-only (never re-dereferenced);
callers gated by their `rux:` cmdline flag / tracepoint, all default-OFF
in release; zero cost when disarmed (flag check only).

**F2. backtrace (139L)** — owner `kernel/src/dfx/backtrace.rs`. *Reads:*
the caller's own frame pointer / return address (asm: `mv s0`, `mov
rbp`, `ldr x29`), register save blocks, CSR dumps. *Why:* the frame
chain and register file have no Rust-level representation at all — this
IS the machine state, and the register-read asm is the only instruction
sequence that can capture it (the module documents the rbx-clobber
compiler hazard on the x86 side). *Reference:* `save_stack_trace` /
`unwind_frame` — the same asm. *Containment:* panic/oops paths and
explicit `dump_stack()` sites only; never on a measured hot path.

**F3. memwatch fp-chain walks (101L, 3 arch twins)** — owner
`kernel/src/dfx/memwatch.rs::walk_fp_chain`. *Reads:* frame-pointer
chains through ARBITRARY tasks' kernel stacks mid-execution. *Why:* the
chain is self-describing only in memory — each `fp` word names the next
frame; a wrong or racing value yields garbage the walk must tolerate,
not a type error. `KernelStackWindow` (round-4D) bounds each read to
the task's stack region — the remaining rawness is the chain-follow
itself. *Reference:* `save_stack_trace_tsk` under `try_to_unuse`-style
best-effort discipline. *Containment:* `rux:memwatch` gated, cold path.

**F4. pstore (60L)** — owner `kernel/src/dfx/pstore.rs`. *Reads/writes:*
the reserved-RAM record header at a fixed physical window, EARLY in boot
(before the allocator exists) and at panic time (when locks are
unusable). *Why:* both ends run outside every subsystem — pre-heap boot
and the panic path cannot take a typed handle that heap-allocates or
locks. *Reference:* ramoops' `persistent_ram_zone` postcard headers.
*Containment:* boot/panic-only, fixed window, header-validated.

**F5. asm register/MSR/IO-port edges** — owners
`kernel/src/drivers/intc/apic.rs` (rdmsr/wrmsr/inb/outb, KVM-pv hc),
`gicv3.rs` (icc_* system registers), `clint.rs` (rdtime, sbi ecall),
`taskdump.rs` (frozen-CPU gs: probe), `backtrace.rs` (F2). *Why:* the
instruction IS the interface (MSR/CSR/port access has no Rust
representation); the compiler must be told the exact register
constraints. *Reference:* the whole arch layer. *Containment:* each is
a named fn wrapping one instruction; call sites are safe.

**F6. intrusive tasklet list** — owner
`kernel/src/interrupt/tasklet.rs` (`splice_all` + `drain_tasklet_list`,
the two audited edges after round-5 deduped the twin handlers). *Reads:*
`TaskletStruct::list` nodes embedded in driver-owned structures,
linked through raw `ListHead`s; the walk recovers containers by
`offset_of!` (container_of). *Why:* the intrusive shape is the
interface (drivers embed the node; no allocator indirection on the BH
path); a safe iterator over raw-linked nodes cannot prove the
container liveness the links themselves encode. *Reference:*
`tasklet_action`'s `list_for_each` + `from_tasklet`. *Containment:*
per-CPU lists under irqsave locks; the splice+walk edges are the only
two blocks; the rest of the file is safe.

**F7. virtio ring/DMA bottoms** — owner `kernel/src/drivers/virtio/`
(the 3a-landed descriptor-window discipline; ~250L) +
`safety/dma.rs`/`safety/ring.rs`. *Reads:* descriptor tables, avail/used
rings the DEVICE writes concurrently (volatile, ordered by fences);
io_buf pool chunks whose first 8 bytes are reinterpreted as a freelist
link while parked. *Why:* the device is a concurrent writer the type
system cannot see; the pool link overlays the buffer by design (the
allocation is metadata-free). *Reference:* virtio-ring's `vring.h`
macros. *Containment:* INV-tagged per edge (3a's contract), lock-order
doc, per-slot locks.

**F8. net staged copies + whole-table views** — owners
`kernel/src/net/unix.rs` (write_user staged copy; park_audit = F1
class), `tcp.rs`/`udp.rs`/`route.rs` whole-table `&'static mut` views.
*Why (staged copies):* `set_len` on a pre-sized Vec filled by an
exception-table copy is the one-shape zero-copy path; the safe API
covers the common case, this is the high-throughput edge. *Why (table
views):* the `&'static mut` hand-out predates the round; threading
TCP_TABLE_LOCK guards through every caller is a hot-path change that
must ride the perf gate, not a mechanical conversion — REGISTERED AS
OWED (the witness pattern landed this round for the manager accessors;
the table accessors follow next round). *Reference:* `local_bh_disable`-
style discipline on the C side. *Containment:* documented contracts per
accessor.

**F9. GEM aperture + alloc edges (drm ~65L)** — owner
`kernel/src/drivers/drm/mod.rs`. *Reads:* composer GEM buffers via
`gem.kva` word walks (import verification sampling); two raw
alloc/dealloc edges. *Why:* the aperture is device-shared memory sized
by the host display protocol (not a Rust object); the alloc edge pairs
with a Drop that releases the host resource. *Reference:* GEM object
pages. *Containment:* DRM ioctl paths only; the walks are clamped.

**F10. oops-path fault probes** — owner `kernel/src/dfx/mod.rs`
(register_debugfs_knobs: read of a poisoned const, `csrr x0`, `ud2`).
*Why:* these edges exist to FAULT — deliberate fault-injection knobs
exercising the oops/trap path; "safety" here means the trap, not the
absence of UB at the probe. *Reference:* Linux's `BUG()`/`BUG_ON`
selftests. *Containment:* debugfs-gated, boot-diagnostic only.

**F11. buffer-cache intrusive protocol** — owner
`kernel/src/fs/bio.rs`. *Reads/writes:* the hash chains and LRU list
that link `CacheEntry` nodes by raw pointers (move/push/remove_lru,
evict_one's four-phase pick/unhash/unlink/free, get()'s insertion
relink). *Why no safe shape exists (this round):* the cache is ONE
allocator-lifetime structure — entries are Boxed once, linked into two
intrusive lists, and freed exactly when both unlinked and count==0; the
eviction protocol's correctness IS the ordering of those raw relinks
(R7-C1's orphaned-tail race, R11-1's presence-is-authoritative fix —
both landed as raw-link-order fixes with panic evidence). A typed
redesign (entry handles + link methods, tasklet's splice_all shape)
is the right end state but changes the hot metadata path of the
data-integrity domain: it must land WITH the fio --verify battery and
pbench fs rows in band, not inside a conversion lane. Registered as
the next measured step; the protocol blocks stay behind INV-BIO-ENTRY/
INV-BIO-BH/INV-BIO-PIN with their history comments.
*Containment:* all link ops run under the bucket/LRU locks; the
pinned-handle family (`bh_pinned`, one edge) fronts every caller-facing
deref; BLOCK_CACHE is an OnceSlot now (INV-SLOT-1/2).
*Reference:* `buffer_head`'s `b_hash`/`b_assoc_map` intrusive links —
the same C shape with no type discipline at all.

**F12. boot provenance (init.rs)** — owner `kernel/src/init.rs`.
*Reads/writes:* PID 1's task constructed IN a static storage slot
(INIT_TASK_STORAGE) before the allocator, scheduler, or any typed
lifecycle exists; the address-space switch into the fresh user root;
the handoff of the child's pt_regs frame. *Why no safe shape exists:*
there is nothing to borrow FROM yet — no fdtable, no pid hash, no
scheduler; every typed handle in the kernel presumes a state this code
is CREATING (the same reason main.rs's boot provenance is F-family).
*Reference:* `start_kernel`/`rest_init` — C has no shapes to violate.
*Containment:* runs once, BSP, IRQs off; the ELF parse itself rides
CopyBytes (from_bytes is safe since round-5 batch 9).

**F13. page-cache frame fills + intrusive hash chains** — owner
`kernel/src/fs/page_cache.rs`. Round-5 split: the nine copy-into-frame
sites (insert/insert_ext/insert_batch_ext/insert_dirty_user fills and
revives, writeback partial spans, the DIO user->frame copies) are now
SAFE calls over FOUR named edges — fill_page_from / copy_page_page /
copy_into_page / copy_user_into_page (INV-PC-PAGECOPY: the frame is
this call's private zone allocation and the span stays inside
PAGE_SIZE; the user variant rides the exception-table primitive).
What stays raw: (a) the bucket chains' `(*p).key` walks and the
Arc::from_raw revival in get/claim — the same intrusive-cache protocol
class as F11's bio (lock-scoped relinks; the Arc discipline IS the
table's ownership), (b) shared_file_fault's zero-fill + install (the
fault path fills a bounce frame then publishes under the table lock —
one coherent publish edge), (c) the &*p entry adoptions in the walk
helpers (INV-PC-CLAIM's claim protocol). *Reference:* the page cache's
radix/XArray slots + page->mapping — C's whole-tree equivalent.
*Containment:* all under the per-inode table locks; the copy edges are
the only writers before publication.

**F14. console TX asm stores + x86 port-IO** — owner
`kernel/src/console.rs`. *What stays raw:* the riscv `sb`/aarch64 `str`
asm stores in putc/puts_batch (and uart_data_ready's `ldr`) — deliberate
per-byte MMIO store instructions with `nostack, nomem`, kept because the
console row is its own measured fleet (the riscv per-byte batch comment);
the x86 8250 `outb`/`inb` register pair and the `rep outsb` string-IO
burst (port-IO has no MmioRegion shape — the instruction IS the only
access path). *Why no safe shape exists:* port-IO instructions have no
typed region primitive; the asm stores pre-date and deliberately bypass
the region API for the measured TX path. *Reference:* Linux 8250's
`outb`/`iowrite8` pairs. *Containment:* console-only, TX path, called
under the printk lock or early-boot single-CPU. Everything else in the
file rides MmioRegion (INV-MMIO-1/2/3): read_reg/write_reg (MMIO
arches), the PL011 FR/DR/ICR/IMSC reads+writes and getchar's pre-arm
DR poll (UR-L4b conversion).

**F15. intrusive ListHead primitive** — owner `kernel/src/list.rs`
(the Linux `list_head` port: task tree, runqueue, device lists — 10
users). *Shape:* the unsafe fns ARE the primitive's surface (add/del/
move/for_each over embedded raw links); each carries its per-method
Safety contract. *Why no safe shape exists:* the links live inside
arbitrary embedding types and the list protocol's invariants (unlink
ordering under the owner's lock) are exactly what the callers enforce
per use site — a container_of/typed-handle redesign is the same class
as F11/F13's intrusive caches (their registry rows explain why that
lands with its own measurement, not in a conversion lane).
*Reference:* Linux `include/linux/list.h` — the identical shape with
zero contracts. *Containment:* never exported past kernel/; callers
hold the embedding structure's lock.

**F16. SBI ecall + boot stack asm** — owners `kernel/src/sbi.rs`,
`kernel/src/main.rs`. *What stays raw:* the two SBI ecall asm blocks
(system-reset, send-IPI) — the `ecall` instruction is the ONLY path to
the RISC-V firmware ABI; and main.rs's x86_64 boot stack-switch `asm!`
(the context-entry primitive; see boot_edges.rs's module doc — F12's
sibling). *Why no safe shape exists:* firmware-call and stack-switch
instructions have no Rust-level abstraction in-tree; wrapping them in
a "safe" fn would only hide the edge, not type it.
*Reference:* Linux's `sbi_ecall` asm + `cpu_startup_entry` handoff.
*Containment:* sbi.rs riscv-only, reset/IPI only; main.rs runs once at
boot entry.

**F17. binder buffer block-views** — owner `kernel/src/ipc/binder.rs`.
*Shape:* r3c's consolidated view primitives — INV-BINDER-BLOCKVIEW
(the ONE raw window over the mmap'd binder buffer: bounds-checked
slice/word/POD views), INV-BINDER-STAGE-POD (bytewise view of Copy
values), INV-BINDER-HELD (token-checked accessors) — plus the narrow
call sites beneath them. Every access goes through the bounds-checked
view methods; no raw `.add()` escapes the primitive.
*Why no safe shape exists:* the binder buffer is one mmap'd arena
shared with user binder threads, sized by the protocol — the same
device-window relationship as MmioRegion, but with the r3c view API
already measured in place (SLOW-TXN families are gated on it).
*Reference:* Android's flat_binder_object walks over the same arena.
*Containment:* ipc/binder.rs only; world lock discipline per the
guarded-domain notes.
**F18. mm-forensics page-descriptor walkers** — owners
`kernel/src/dfx/mmforensics.rs` (note_ref, capture_frame), 
`kernel/src/dfx/ledger.rs` (the census walks), and
`kernel/src/dfx/pathstash.rs` (per-tid static slot table).
*Reads:* raw `*const Page` descriptors across the whole mapped vmemmap
span (refcount/flags/type/mapping/index — value-only, never
re-dereferenced), exactly like F1's stale-task reads but for PAGE
descriptors; pathstash's static SLOTS are written per-tid exclusively
(publication ordered via tid/len atomics — the slowtask-SLOTS
discipline twin). *Why no safe shape exists:* these instruments exist
to report on descriptors whose invariants are SUSPECTED broken (the
wild-write/fake-OOM hunt lines) — a typed handle would presume the
invariant under investigation. *Reference:* Linux's
`dump_page`/page-type census walkers (the same untyped descriptor
reads). *Containment:* gated by rux:mmforensics / the census flag,
default-off, value-only reads <= one descriptor at a time.

Also under this row's neighborhood (already-per-site-documented
residue): taskdump's %gs:PC_MAGIC read is F5-class (asm register
edge); its CURRENT_PT_REGS frame read is the one-frame-edge
discipline; slowtask's `audit` call is the single-auditor CAS
contract; oops.rs's putchar_no_lock is the panic-path console twin
(F4-adjacent).

# INV index — code-resident contracts (Round D step 1)


Every INV id below is DEFINED at its owner site in kernel/src (the
comment carries the full contract; this index is the gate-resolvable
registry so `INV:<id>` artifacts verify). Round-D retags cite these
ids; the full text lives at the owner line.


| INV id | owner file | contract (headline) |
|---|---|---|
| INV-AE-COPY-1 | `arch/aarch64/mm/unsafe_edges.rs` | Copy one page between two linear-map addresses (INV-AE-COPY-1): both |
| INV-AE-PT-1 | `arch/aarch64/mm/unsafe_edges.rs` | ! - **INV-AE-PT-1 (liveness)** — [`PtTable`] is only constructed from a |
| INV-AE-PT-2 | `arch/aarch64/mm/unsafe_edges.rs` | ! - **INV-AE-PT-2 (bounds)** — accessors take any `usize` index and |
| INV-AE-PT-3 | `arch/aarch64/mm/unsafe_edges.rs` | ! - **INV-AE-PT-3 (aliasing)** — tables are shared across CPUs; `get` |
| INV-AE-PT-4 | `arch/aarch64/mm/unsafe_edges.rs` | ! - **INV-AE-PT-4 (stage discipline)** — construction routes through |
| INV-BLKDEV-3 | `drivers/blkdev/mod.rs` | audited edge for the driver-private slot (INV-BLKDEV-3). |
| INV-BOOT-PANICBUF-1 | `boot_edges.rs` | INV-BOOT-PANICBUF-1: the single-panicking-CPU path — the UART line |
| INV-BOOT-RAWFRAMES-1 | `boot_edges.rs` | INV-BOOT-RAWFRAMES-1: diagnostic read-only walk of the current |
| INV-BOOT-REGIONS-1 | `main.rs` | module (INV-BOOT-REGIONS-1). |
| INV-BOOT-SETUP-1 | `boot_edges.rs` | INV-BOOT-SETUP-1: `rust_main` runs this exactly once, before any |
| INV-BOOT-SYM-1 | `boot_edges.rs` | INV-BOOT-SYM-1: only the symbol's ADDRESS is read — the linker |
| INV-BOOT-ZEROPAGE-1 | `main.rs` | (INV-BOOT-ZEROPAGE-1 in the framework module). |
| INV-BUDDY-1 | `mm/buddy_allocator.rs` | ! The same INV-BUDDY-1 through INV-BUDDY-5 invariants from `zone.rs` apply, |
| INV-BUDDY-2 | `mm/zone.rs` | ! - **INV-BUDDY-2**: A page's `private` order field matches the order of the |
| INV-BUDDY-3 | `mm/zone.rs` | ! - **INV-BUDDY-3**: Each order's free list forms a valid singly-linked list |
| INV-BUDDY-4 | `mm/zone.rs` | ! - **INV-BUDDY-4**: `free_count[order]` matches the actual list length for |
| INV-BUDDY-5 | `mm/buddy_allocator.rs` | ! The same INV-BUDDY-1 through INV-BUDDY-5 invariants from `zone.rs` apply, |
| INV-COW-1 | `arch/aarch64/mm/page_fault.rs` | deferred through COW per INV-COW-1); otherwise the access is a real |
| INV-COW-2 | `arch/riscv64/mm/mm_ops.rs` | ! - **INV-COW-2**: When the COW bit is set, the page's `_refcount >= 2` |
| INV-COW-3 | `arch/aarch64/mm/mm_ops.rs` | Handle copy-on-write page fault (INV-COW-3/4; twin contract): |
| INV-COW-4 | `arch/aarch64/mm/mm_ops.rs` | Shared: install the private copy (INV-COW-4). The page came from |
| INV-COW-5 | `arch/aarch64/mm/mm_ops.rs` | INV-COW-5: downgrade BOTH parent and |
| INV-CS-1 | `arch/riscv64/context.rs` | ! - **INV-CS-1**: `__switch_to` saves and restores all callee-saved registers |
| INV-CS-2 | `arch/riscv64/context.rs` | ! - **INV-CS-2**: FPU state (if `Fs != Off`) is saved/restored via |
| INV-CS-3 | `arch/riscv64/context.rs` | ! - **INV-CS-3**: The MMU (satp) is switched via `switch_mm()` **before** |
| INV-CS-4 | `arch/riscv64/context.rs` | ! - **INV-CS-4**: `__switch_to` does NOT enable SIE (interrupts). The caller |
| INV-CS-5 | `arch/riscv64/context.rs` | ! - **INV-CS-5**: After `__switch_to`, the previous task's stack pointer |
| INV-DFXWALK-1 | `dfx/mod.rs` | for the dfx family; INV-DFXWALK-1: `root` is the diagnosed task's own |
| INV-EXT4-SBRES-1 | `fs/ext4/file.rs` | The cached Ext4Inode box behind inode.sb (INV-EXT4-SBRES-1), |
| INV-FDT-1 | `cmdline.rs` | (INV-FDT-1): boot.S maps the bootloader-provided DTB blob at its |
| INV-FRAME-1 | `ipc/binder.rs` | INV-FRAME-1 typed descriptor (out-of-range -> None). |
| INV-FS-FILEPRIV-1 | `io_uring/mod.rs` | (the cell discipline's close-path take, INV-FS-FILEPRIV-1), then we |
| INV-FS-GLOBALSB-1 | `printk.rs` | GLOBAL) — resolved through the framework edge (INV-FS-GLOBALSB-1 |
| INV-FS-PRIVDATA-1 | `fs/unsafe_edges.rs` | INV-FS-PRIVDATA-1: `inode.private_data`, when `Some(p)`, is a raw |
| INV-HEAP-1 | `dfx/metawatch.rs` | ! cross-checks INV-HEAP-1/2/3. Pass 1 is lock-free (transient |
| INV-HEAP-2 | `mm/buddy_allocator.rs` | ! - **INV-HEAP-2**: `free_lists[order]` is either `EMPTY_LIST` or a valid |
| INV-HEAP-3 | `mm/buddy_allocator.rs` | ! - **INV-HEAP-3** (session 5, wedge fix): the per-page FREE bit lives in |
| INV-IOURING-RING-1 | `io_uring/mod.rs` | Write SQ ring header (INV-IOURING-RING-1: the region is in hand, |
| INV-LIST-1 | `list.rs` | ! INV-LIST-1 (F15-registered primitive, safety-and-performance.md): |
| INV-MEMFILE-1 | `fs/vfs.rs` | INV-MEMFILE-1 (unsafe-slim r3): open_mem_file stores an OWNED |
| INV-PCP-2 | `mm/mod.rs` | (INV-PCP-1), zone-counter parity (INV-PCP-2) and irq-off same-CPU |
| INV-PCP-3 | `mm/mod.rs` | exclusivity (INV-PCP-3); see that module's header for the invariants. |
| INV-PROC-ACTIVEMM-1 | `process/unsafe_edges.rs` | INV-PROC-ACTIVEMM-1: `mm_ptr` names an AddressSpace whose owning |
| INV-PROC-APPPARK-1 | `process/unsafe_edges.rs` | INV-PROC-APPPARK-1: `t` is the current, still-live dying task (the |
| INV-PROC-BORROW-1 | `process/ptrace.rs` | task is current (INV-PROC-BORROW-1's current-task arm). |
| INV-PROC-COREDUMP-1 | `process/unsafe_edges.rs` | ! * [`dump_read_page`] — INV-PROC-COREDUMP-1: page-table walk + one |
| INV-PROC-DIAG-1 | `process/unsafe_edges.rs` | INV-PROC-DIAG-1: bounded, read-only forensics of a possibly-racing |
| INV-PROC-EXEC-COPY-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-COPY-1: `root_ppn` is a valid user page-table root of |
| INV-PROC-EXEC-ELF-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-ELF-1: `ehdr`/`data` come from a validated ELF image |
| INV-PROC-EXEC-FREETREE-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-FREETREE-1: `root_ppn` was allocated by |
| INV-PROC-EXEC-MAP-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-MAP-1: `root` is a freshly allocated page-table root |
| INV-PROC-EXEC-MMNEW-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-MMNEW-1: `user_ppn` is a freshly allocated page-table |
| INV-PROC-EXEC-PROBE-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-PROBE-1: `root` is the loader's fresh tree and `va` a |
| INV-PROC-EXEC-PTE-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-PTE-1: the walk descends the fresh tree's own tables |
| INV-PROC-EXEC-SWITCH-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-SWITCH-1: `user_ppn` is the new image's page-table |
| INV-PROC-EXEC-TRAMP-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-TRAMP-1: `kva` is the linear-map address of a frame |
| INV-PROC-EXEC-VDSO-1 | `process/unsafe_edges.rs` | INV-PROC-EXEC-VDSO-1: `root` is the freshly created page-table root; |
| INV-PROC-FORK-COW-1 | `process/unsafe_edges.rs` | INV-PROC-FORK-COW-1: child_root is the child's fresh root ppn; va is |
| INV-PROC-FORK-FPU-1 | `process/unsafe_edges.rs` | INV-PROC-FORK-FPU-1: called on the live current task in syscall |
| INV-PROC-FORK-TIDWRITE-1 | `process/unsafe_edges.rs` | INV-PROC-FORK-TIDWRITE-1: `kva` is the linear-map address of the |
| INV-PROC-FORK-WALK-1 | `process/unsafe_edges.rs` | INV-PROC-FORK-WALK-1: `root` is the child's fresh root ppn and `va` |
| INV-PROC-FRAME-1 | `process/ptrace.rs` | (INV-PROC-FRAME-1's read arm). |
| INV-PROC-JOURNAL-1 | `process/unsafe_edges.rs` | INV-PROC-JOURNAL-1: the slot is written only by the task itself |
| INV-PROC-KSTACK-1 | `process/unsafe_edges.rs` | INV-PROC-KSTACK-1: `entry` is a dead stack bottom previously linked |
| INV-PROC-KSTACK-2 | `process/unsafe_edges.rs` | INV-PROC-KSTACK-2: `layout` is a valid nonzero layout the caller |
| INV-PROC-KSTACK-3 | `process/unsafe_edges.rs` | INV-PROC-KSTACK-3: `base + off` stays inside the caller's live |
| INV-PROC-LIST-1 | `process/unsafe_edges.rs` | INV-PROC-LIST-1: the caller holds PROCESS_TREE_LOCK (or owns both |
| INV-PROC-NSFILE-1 | `process/unsafe_edges.rs` | INV-PROC-NSFILE-1: the slot was populated by this file type's |
| INV-PROC-NSFILE-2 | `process/unsafe_edges.rs` | INV-PROC-NSFILE-2: the exactly-once reclaim edge for the close path |
| INV-PROC-PICKQWORD-1 | `process/unsafe_edges.rs` | INV-PROC-PICKQWORD-1: `addr` is the aligned address of the task's |
| INV-PROC-PIDHASH-1 | `process/unsafe_edges.rs` | INV-PROC-PIDHASH-1: the caller holds the bucket's irqsave lock (the |
| INV-PROC-PLACE-1 | `process/unsafe_edges.rs` | ! * [`place_task`] — INV-PROC-PLACE-1: placement-new of a whole `Task` |
| INV-PROC-PLACE-2 | `process/unsafe_edges.rs` | INV-PROC-PLACE-2 (self-reference rule, added by the slim4-fix lane |
| INV-PROC-PTRACE-GREG-1 | `process/ptrace.rs` | (INV-PROC-PTRACE-GREG-1/MEM-1). |
| INV-PROC-PTRACE-ICOH-1 | `process/unsafe_edges.rs` | INV-PROC-PTRACE-ICOH-1: the standard per-arch text-write coherence |
| INV-PROC-PTRACE-MEM-1 | `process/ptrace.rs` | (INV-PROC-PTRACE-MEM-1). |
| INV-PROC-PTRACE-WALK-1 | `process/unsafe_edges.rs` | INV-PROC-PTRACE-WALK-1: `mm` is the pinned target mm whose root the |
| INV-PROC-PTRD-1 | `process/unsafe_edges.rs` | INV-PROC-PTRD-1: `pr` is a shared read view of a live task's own |
| INV-PROC-PTREGS-FREE-1 | `process/unsafe_edges.rs` | INV-PROC-PTREGS-FREE-1: the pointer came from the fork path's |
| INV-PROC-RCU-1 | `process/unsafe.rs` | INV-PROC-RCU-1: `p` names a `Task` that is off every CPU and unreachable, queued once; `task_rcu_head` computes the address of its `rcu` head for `call_rcu()` (no field is read or written). |
| INV-PROC-ROOTSWITCH-1 | `process/unsafe_edges.rs` | INV-PROC-ROOTSWITCH-1: reads the boot-time root-table constant and, |
| INV-RE-COPY-1 | `arch/riscv64/mm/unsafe_edges.rs` | Copy one page between two linear-map addresses (INV-RE-COPY-1): both |
| INV-REF-1 | `mm/page_desc.rs` | ! - **INV-REF-1**: `_refcount` must never be negative. |
| INV-REF-2 | `mm/page_desc.rs` | ! - **INV-REF-2**: `_refcount == 0` ⟺ page is on a buddy free list (or otherwise free). |
| INV-REF-3 | `mm/page_desc.rs` | ! - **INV-REF-3**: `_refcount > 0` ⟺ page is in use by at least one owner. |
| INV-REF-4 | `mm/page_desc.rs` | ! - **INV-REF-4**: `_mapcount == -1` (PAGE_MAPCOUNT_BIAS) ⟺ page is not mapped |
| INV-REF-5 | `mm/page_desc.rs` | ! - **INV-REF-5**: `_mapcount > -1` ⟺ page is mapped in `(_mapcount + 1)` page tables. |
| INV-REF-6 | `mm/page_desc.rs` | ! - **INV-REF-6**: If `Cow` flag is set ⟹ `_refcount >= 2` AND the PTE `W` bit is clear. |
| INV-RE-FRAME-1 | `arch/riscv64/unsafe_edges.rs` | ! - **INV-RE-FRAME-1 (origin)** — [`SavedFrame`] is constructed only |
| INV-RE-FRAME-2 | `arch/riscv64/unsafe_edges.rs` | ! - **INV-RE-FRAME-2 (liveness)** — the frame lives on the interrupted |
| INV-RE-FRAME-3 | `arch/riscv64/unsafe_edges.rs` | ! - **INV-RE-FRAME-3 (aliasing)** — exactly one &mut frame handle |
| INV-RE-PT-1 | `arch/riscv64/mm/unsafe_edges.rs` | ! - **INV-RE-PT-1 (liveness)** — [`PtTable`] is only constructed from a |
| INV-RE-PT-2 | `arch/riscv64/mm/unsafe_edges.rs` | ! - **INV-RE-PT-2 (bounds)** — accessors take any `usize` index and |
| INV-RE-PT-3 | `arch/riscv64/mm/unsafe_edges.rs` | ! - **INV-RE-PT-3 (aliasing)** — tables are shared across harts; `get` |
| INV-RE-PT-4 | `arch/riscv64/mm/unsafe_edges.rs` | ! - **INV-RE-PT-4 (stage discipline)** — construction routes through |
| INV-SCE-10 | `sched/sched.rs` | PER_CPU moved into crate::sched::edges (INV-SCE-10): the per-CPU |
| INV-SCHED-EVRING-1 | `sched/side_edges.rs` | INV-SCHED-EVRING-1: `slot` is the modulo-bounded index of a unique |
| INV-SLOT-2 | `safety/slot.rs` | ! * **INV-SLOT-2 (barrier)** — publish stores with `Release`; `get` |
| INV-SLOT-3 | `safety/slot.rs` | ! * **INV-SLOT-3 (exclusive mut access)** — `get_mut_locked` requires |
| INV-SY-2 | `sync/edges.rs` | ! - INV-SY-2 `entry_frame_*` — the task's trap frame at the top of |
| INV-SYSC-1 | `syscall/misc.rs` | (INV-SYSC-1 via edges::list_*). |
| INV-SYSC-2 | `syscall/file.rs` | non-null (INV-SYSC-2 reachability arm). |
| INV-SYSC-3 | `syscall/edges.rs` | ! - INV-SYSC-3 (current-task park/unwind) — the repeated |
| INV-SYSC-4 | `syscall/edges.rs` | Arch reset edges (INV-SYSC-4: the reboot/panic ladder's port I/O and |
| INV-SYSC-5 | `syscall/edges.rs` | INV-SYSC-5: the caller has verified the File's ops identity |
| INV-SYSC-7 | `syscall/file.rs` | read/write lease on the inode — INV-SYSC-7 pre-publish arm. |
| INV-SYSC-8 | `syscall/edges.rs` | INV-SYSC-8: the mmap/mremap/msync/mprotect page-table family. The |
| INV-TASKREF-1 | `process/task_ref.rs` | INV-TASKREF-1 (pin exclusivity, added by the slim4-fix lane |
| INV-TL-1 | `sched/sched.rs` | Slot take (INV-TL-1): the ownership-take half of the task-page |
| INV-TL-2 | `sched/sched.rs` | Slot release (INV-TL-2): the terminal-release half of the |
| INV-TRACERING-1 | `trace/mod.rs` | interior mutability is behind the slot protocol (INV-TRACERING-1). |
| INV-VFSOPS-1 | `fs/vfs.rs` | INV-VFSOPS-1 dispatchers (best-effort clone |
| INV-VMA-1 | `mm/vma.rs` | ! - **INV-VMA-1**: No two VMAs in the same address space overlap |
| INV-VMA-2 | `mm/vma.rs` | ! - **INV-VMA-2**: VMAs are sorted by start address, enforced by the BTreeMap key. |
| INV-VMA-3 | `mm/vma.rs` | ! - **INV-VMA-3**: `max_end` (if maintained) equals `max(end)` across all VMAs |
| INV-VMA-4 | `arch/x86_64/mm/page_fault.rs` | Window bounds: VMA end (INV-VMA-4), then EOF — a |
| INV-XE-COPY-1 | `arch/x86_64/mm/unsafe_edges.rs` | Copy one page between two linear-map addresses (INV-XE-COPY-1): both |
| INV-XE-FRAME-1 | `arch/x86_64/unsafe_edges.rs` | ! - **INV-XE-FRAME-1 (origin)** — [`SavedFrame`] is constructed only |
| INV-XE-FRAME-2 | `arch/x86_64/unsafe_edges.rs` | ! - **INV-XE-FRAME-2 (liveness)** — the frame lives on the interrupted |
| INV-XE-FRAME-3 | `arch/x86_64/unsafe_edges.rs` | ! - **INV-XE-FRAME-3 (aliasing)** — exactly one &mut frame handle |
| INV-XE-PT-1 | `arch/x86_64/mm/unsafe_edges.rs` | ! - **INV-XE-PT-1 (liveness)** — [`PtTable`] is only constructed from a |
| INV-XE-PT-2 | `arch/x86_64/mm/unsafe_edges.rs` | ! - **INV-XE-PT-2 (bounds)** — accessors take any `usize` index and |
| INV-XE-PT-3 | `arch/x86_64/mm/unsafe_edges.rs` | ! - **INV-XE-PT-3 (aliasing)** — tables are shared across CPUs; `get` |
| INV-XE-PT-4 | `arch/x86_64/mm/unsafe_edges.rs` | ! - **INV-XE-PT-4 (stage discipline)** — construction routes through |

**F19. arch trap entry/exit + context switch + IPI asm** — owners
`kernel/src/arch/*/trap.rs`, `thread.rs`, `context.rs`, `process.rs`
(arch twins), `mm_ops.rs` (switch/TLB flush parts), `ipi.rs`,
`exception.rs` walkers, `asid.rs`, `fixmap.rs`. *What stays raw:* the
entry/exit stubs and `ret_from_fork` trampolines (asm by definition),
FPU/xstate save-restore spans, satp/CR3 switch + TLB ops, IPI
send/receive (the only cross-CPU doorbell), the frame-pointer walks
the trap printer runs on the interrupted frame. *Why no safe shape
exists:* these ARE the machine's context manipulation — the plan's
Round-D floor names them ("context switch, the interrupt entry — must
be hand-written in every kernel"); a safe wrapper would only relocate
the asm, not type it. *Reference:* Linux's `entry.S`/`__switch_to`/
`smp_call_function` — identical asm with zero contracts.
*Containment:* entry paths run with IRQs off on the taken CPU; the
IPI/TLB edges hold the sending CPU's ordering (fence/ipi discipline
per arch).

**F20. page-table walk/map protocol (boot init + fault path)** —
owners `kernel/src/arch/*/mm/mmu_init.rs` (boot-time table build —
before the typed PtTable wrappers exist), `page_fault.rs` (the
demand-fault protocol: PTE-locked walk + map_user_page install +
page-descriptor flag set on the exclusively-owned page),
`pagetable.rs` runtime edges. *Why no safe shape exists:* the walk/map
pair is the page-table protocol itself — the AE/RE/XE-PT INVs own the
table ACCESSOR discipline at their edges; these rows are the
lock-scoped INSTALL protocol on top (the R7-C3 race re-check, the
loser-frees rule sampled at the fault sites). *Reference:* Linux's
`handle_mm_fault`/`_pte_alloc_map_lock` — the same locked
walk-then-install dance. *Containment:* every install under the PTE
lock; the descriptor stores precede publication.


## Index addendum (retag-discovered)

| INV id | owner file | contract (headline) |
|---|---|---|
| INV-BINDER-DIAG-COMM | `ipc/binder.rs` | INV-BINDER-DIAG-COMM (unsafe-slim r3): the ONE audited raw-task comm |
| INV-BINDER-ENTRYFRAME | `ipc/binder.rs` | INV-BINDER-ENTRYFRAME (unsafe-slim r3): the ONE audited entry-frame read |
| INV-BINDER-PINTASK | `ipc/binder.rs` | INV-BINDER-PINTASK (unsafe-slim r3c): RAII twin of procfs's PinnedTask |
| INV-BINDER-PRIV | `ipc/binder.rs` | INV-BINDER-PRIV (unsafe-slim r3): only binder_open installs |
| INV-BINDER-PROBE | `ipc/binder.rs` | target's live user page tables. INV-BINDER-PROBE: read-only, the one |
| INV-BINDER-WORLDSEC | `ipc/binder.rs` | (INV-BINDER-WORLDSEC: the table only ever holds those keys). |
| INV-BIO-BHREF | `fs/ext4/file.rs` | INV-BIO-BHREF: bread pins the BufferHead until brelse; the |
| INV-EXT-VIEW | `fs/ext4/mod.rs` | INV-EXT-VIEW twin for the on-disk superblock: the single cast point, |
| INV-EXT4-ATIME | `fs/ext4/file.rs` | INV-EXT4-ATIME: the cached Ext4Inode in inode.sb is |
| INV-EXT4-FILERES | `fs/ext4/file.rs` | INV-EXT4-FILERES (unsafe-slim r3c): the ONE audited resolution of a |
| INV-EXT4-GLOBALFS | `fs/ext4/mod.rs` | GLOBAL_EXT4_FS stores the mount's instance (INV-EXT4-GLOBALFS); |
| INV-EXT4-IBLOCK-HDR | `fs/ext4/file.rs` | INV-EXT4-IBLOCK-HDR: typed header view of the 60-byte root. |
| INV-PIPE-PRIV | `ipc/binder.rs` | fd owning the Arc (same contract as fs/pipe.rs's INV-PIPE-PRIV). |

**F17. binder buffer block-views** — owner `kernel/src/ipc/binder.rs`.
*Shape:* r3c's consolidated view primitives — INV-BINDER-BLOCKVIEW
(the ONE raw window over the mmap'd binder buffer: bounds-checked
slice/word/POD views), INV-BINDER-STAGE-POD (bytewise view of Copy
values), INV-BINDER-HELD (token-checked accessors) — plus the narrow
call sites beneath them. Every access goes through the bounds-checked
view methods; no raw `.add()` escapes the primitive.
*Why no safe shape exists:* the binder buffer is one mmap'd arena
shared with user binder threads, sized by the protocol — the same
device-window relationship as MmioRegion, but with the r3c view API
already measured in place (SLOW-TXN families are gated on it).
*Reference:* Android's flat_binder_object walks over the same arena.
*Containment:* ipc/binder.rs only; world lock discipline per the
guarded-domain notes.

**F18. mm-forensics page-descriptor walkers** — owners
`kernel/src/dfx/mmforensics.rs` (note_ref, capture_frame), 
`kernel/src/dfx/ledger.rs` (the census walks), and
`kernel/src/dfx/pathstash.rs` (per-tid static slot table).
*Reads:* raw `*const Page` descriptors across the whole mapped vmemmap
span (refcount/flags/type/mapping/index — value-only, never
re-dereferenced), exactly like F1's stale-task reads but for PAGE
descriptors; pathstash's static SLOTS are written per-tid exclusively
(publication ordered via tid/len atomics — the slowtask-SLOTS
discipline twin). *Why no safe shape exists:* these instruments exist
to report on descriptors whose invariants are SUSPECTED broken (the
wild-write/fake-OOM hunt lines) — a typed handle would presume the
invariant under investigation. *Reference:* Linux's
`dump_page`/page-type census walkers (the same untyped descriptor
reads). *Containment:* gated by rux:mmforensics / the census flag,
default-off, value-only reads <= one descriptor at a time.

Also under this row's neighborhood (already-per-site-documented
residue): taskdump's %gs:PC_MAGIC read is F5-class (asm register
edge); its CURRENT_PT_REGS frame read is the one-frame-edge
discipline; slowtask's `audit` call is the single-auditor CAS
contract; oops.rs's putchar_no_lock is the panic-path console twin
(F4-adjacent).

**Escape-hatch audit (Layer 4.1, 2026-11-21)** — the tree-wide
inventory of public raw-land hatches on the handle primitives, each
with its per-site row (the unsafe_gate escape_hatch_check rule
enforces: a public hatch without a doc-resolvable INV citation within
25 lines fails the gate):

| hatch | owner INV | contract headline |
|---|---|---|
| KPtr::as_ptr / ::phys | INV-KPTR-4 | address-of for DMA descriptor programming; the KPtr stays alive (no ownership transfer) |
| KPtr::into_raw / from_raw | INV-KPTR-4 | ownership transfer through raw land; re-adopt exactly once or leak |
| DmaSlot::as_ptr / ::phys | INV-DMA-2 | window-lifetime address for descriptor programming; block-lifetime rule applies |
| TaskBorrow::as_ptr / from_raw | INV-TASKREF-1 | shared-borrow read/write only, no store, no yield; adopt-once under the caller's liveness proof |
| TaskRef::as_ptr / into_raw | INV-TASKREF-1 | address-of under the live pin; into_raw transfers the pin (exactly-one task_put) |
| File::get_private_data / private_data_ptr / take_private_data | INV-FS-FILEPRIV-1 | raw-word slot copies (open/close cell discipline); typed views must go through fs/unsafe_edges |

Non-hatches verified: everything else in kernel/src/safety/ is either
typed-safe surface or pub(crate); frame.rs/dma.rs windows are
constructed through their INV'd ctors.

**Layer 2.2 machine-checked rows (Kani, 2026-11-21)** — the two
riskiest INV families now carry bounded proofs (harnesses:
kernel/safety-tests/src/kani.rs, `cargo kani` 12/12 green):

- **INV-KPTR-1/2/4 (exactly-once free, layout lock)** — machine-
  checked: the new->use->Drop lifecycle, the into_raw->from_raw
  re-adoption (exactly one dealloc), and the leak arm (zero
  deallocs, not UB) all verify UB-free for symbolic values; a
  dealloc-layout drift or double free fails the proof.
- **INV-MMIO-1/2/3 (no OOB window)** — machine-checked: for EVERY
  offset value, each accessor (u8/u32/u64, read+write) either
  accesses inside the declared window or reaches the designed
  check() panic; no path performs an OOB access.
- **INV-DMA-2/3 + INV-WINDOW-1/2/3 (the Miri-excluded families)** —
  bounded proofs added: DmaBlock carve/volatile lifecycle and
  KernelStackWindow read_u64's Some-only-in-window discipline.

Two Kani convictions fixed in the same change (the proofs doing
their job on the checker infrastructure itself):
1. MmioRegion::check's alignment debug_assert computed `base + off`
   with raw addition — off near usize::MAX overflowed the CHECKER
   before the window guard ran (wrapping_add now; alignment is a
   modulo property).
2. KernelStackWindow::read_u64's guard computed `addr + 8` raw —
   same class, the guard was UB-prone for the very addresses it
   exists to reject (checked_add now).

## Round-D contract addendum: the fs pre-convention population

| INV id | owner file | contract (headline) |
|---|---|---|
| INV-FILE-ARC-1 | `fs/file.rs` | ArcInner strong-word offset pinned at boot (verify_arc_inner_layout); caller pins the allocation; CAS wins nonzero or fails clean |
| INV-FILE-CELL-1 | `fs/file.rs` | inode/dentry/ops cells write-once at open pre-publication; private_data adds only the close-path take (INV-FS-FILEPRIV-1) |
| INV-FILE-SEND-1 | `fs/file.rs` | File Sync/Send carried per-field: write-once cells, locked pos/cloexec/dirent_cache, atomics, real mutex |
| INV-DENTRY-ADOPT-1 | `fs/dentry.rs` | claim-then-adopt: WalkClaim blocks the retirement drain; increment_strong_count+from_raw under the claim |
| INV-DENTRY-MEMO-1 | `fs/dentry.rs` | child-memo family: seqlock small slots, children-lock Release big table, immutable nslots, claim-blocked drain |
| INV-DENTRY-SEND-1 | `fs/dentry.rs` | Dentry/VfsMountInternal/BigMemoTable Sync/Send carried per-field (locks, seqlock, drain lock) |
| INV-VFS-WALK-1 | `fs/vfs.rs` | path-walk raw-position family: every deref under a held WalkClaim or refreshed from a live Arc; adopts ride INV-DENTRY-ADOPT-1 |
| INV-EXT4-JHANDLE-1 | `fs/ext4/namei.rs` | per-task journal-handle cell: set/clear/get/take_pre_capture all task-local |
| INV-EXT4-SBINFO-1 | `fs/ext4/namei.rs` | in-memory sb_info installed once at mount, counters mutated under EXT4_BIG_LOCK |
| INV-JBD2-BH-1 | `fs/jbd2/recovery.rs` | journal block IO family: bread-pinned blocks, bounds-checked byte views, single-threaded state machines |
| INV-JBD2-INIT-1 | `fs/ext4/journal.rs` | journal init at mount: bh-pinned superblock probe + handle setup (single-threaded) |
| INV-PROC-PIN-1 | `fs/procfs/pid.rs` | PinnedTask: pinned at construction, released in Drop; readers borrow through the pin |
| INV-FSCTX-1 | `fs/fsctx.rs` | fs_context fd family: OPS-identity-checked typed views; close is the single Box reclaim |
| INV-PIDFD-PIN-1 | `fs/pidfd.rs` | pidfd family: pid_hash_lookup_pinned + thread-ring leader pins, Drop releases exactly the pins taken |
| INV-VT-PRIV-1 | `fs/vt.rs` | VT device fd family: Box<DevNo> cell, close is the single reclaim |
| INV-TMPFS-SB-1 | `fs/tmpfs.rs` | tmpfs mount-lifetime family: leaked-in-registry sb (GLOBALSB provenance); name cells under the children lock |
| INV-PIPE-BUF-1 | `fs/pipe.rs` | pipe buffer family: ring pages/cursors mutated only under the pipe inode lock; resize under the same lock |
| INV-TTY-WIRE-1 | `fs/tty.rs` | termios/termio wire converters: POD struct-bytes casts, fixed sizes, no pointers |
| INV-INODE-STATDEV-1 | `fs/inode.rs` | stat-dev registry family: locked map; advisory-mode volatile store (ATIME shape) |
| INV-EXT4-INODEIO-1 | `fs/ext4/inode.rs` | on-disk inode IO: bread-pinned table blocks, fixed-offset field writes, EXT4_BIG_LOCK |
| INV-EXT4-HTREE-1 | `fs/ext4/htree.rs` | htree dir-block views: bounds-checked entry/leaf walks over the pinned dir block |
| INV-BUFCHUNK-1 | `fs/buffer.rs` | chunked-buffer family: CopyBytes-shaped POD views + chunk-table stores under the buffer lock |
| INV-DEVFS-SHARED-1 | `fs/devfs/mod.rs` | coherent shared-backing family: grows/mutates under the entry shared lock; pages pinned through the table |
| INV-INOTIFY-PRIV-1 | `fs/inotify.rs` | inotify fd family: Box'd instance state cell; watches under the group lock; close is the reclaim |
| INV-LOCKS-KEY-1 | `fs/locks.rs` | file-lock family: keys/registries in locked maps; raw words are identity keys, never dereferenced |
| INV-EXT4-IND-1 | `fs/ext4/indirect.rs` | indirect-block family: bread-pinned chain steps, triple bounds-checked |
| INV-SYSRQ-1 | `fs/procfs/sysrq.rs` | sysrq diagnostics: task words/stacks through TaskBorrow pins held across the print |
| INV-SBTYPE-1 | `fs/superblock.rs` | FileSystemType table ABI: raw-pointer extern "C" mount/kill_sb slots |
| INV-CHARDEV-PRIV-1 | `fs/char_dev.rs` | char-device fd family: driver tag/state word cell (FILEPRIV discipline) |
| INV-EXT4-ALLOC-1 | `fs/ext4/allocator.rs` | bitmap family: bread-pinned RMW blocks under EXT4_BIG_LOCK |
| INV-PROCFS-SEND-1 | `fs/procfs/mod.rs` | ProcFSNode Sync/Send carried per-field (children/override fields under their locks) |

## Round-D contract addendum (GAP pass 2)

| INV id | owner file | contract (headline) |
|---|---|---|
| INV-MM-1 | `mm/edges.rs` | ! - INV-MM-1 (node borrow) — the single UMA node's `PglistData` as a |
| INV-MM-2 | `mm/lru.rs` | (INV-MM-2 owned-frame arm). |
| INV-MM-3 | `mm/memblock.rs` | mm::edges (INV-MM-3) use to reach it; never called from elsewhere |
| INV-MM-4 | `mm/edges.rs` | INV-MM-4: the slab allocator's in-region raw accesses. All pointers are |
| INV-MM-COMPACT-1 | `mm/compact.rs` | (INV-MM-COMPACT-1: the compactor family — page migration walks |
| INV-PERCPU-1 | `sync/percpu.rs` | (INV-PERCPU-1: the per-CPU bank family — banks are addressed by |
| INV-PERF-EV-1 | `perf/mod.rs` | (INV-PERF-EV-1: the perf-event family — the registry's Box<PerfEvent> |
| INV-RCU-1 | `sync/rcu.rs` | (INV-RCU-1: the RCU family — grace-period state is per-CPU |
| INV-RWLOCK-1 | `sync/rwlock.rs` | (INV-RWLOCK-1: the rwlock family — reader counts and the writer |
| INV-SCE-11 | `sched/unsafe.rs` | INV-SCE-11: the single-source CPU identity (the sched slot on x86_64, the tp register on riscv64/aarch64) lives in the edges |
| INV-SKB-1 | `net/buffer.rs` | (INV-SKB-1: the sk_buff family — heads are allocator-owned blocks |
| INV-SMALLALLOC-1 | `mm/small_alloc.rs` | (INV-SMALLALLOC-1: the small allocator family — the magazine |
| INV-SPIN-1 | `sync/spinlock.rs` | (INV-SPIN-1: the spinlock family — guards deref through the |
| INV-TASKLET-1 | `interrupt/tasklet.rs` | (INV-TASKLET-1: the tasklet family — the intrusive list protocol is |
| INV-TESTHARNESS-1 | `tests/fair_timeline.rs` | (INV-TESTHARNESS-1: the in-kernel test-harness family — fair_timeline/ |
| INV-UACCESS-SAFE-1 | `arch/uaccess_safe.rs` | (INV-UACCESS-SAFE-1: the capsule's own edges — each safe wrapper |
| INV-VDSO-DATA-1 | `mm/vdso.rs` | (INV-VDSO-DATA-1: the vDSO data page family — the page is a fixed |

| INV-SKB-1 | `net/buffer.rs` | sk_buff family: allocator-owned heads, headroom-tracked data spans, bounds-checked slices |
| INV-VDSO-DATA-1 | `mm/vdso.rs` | vDSO data page: fixed static mapping, page-constant offsets, seqlock write discipline |
| INV-RWLOCK-1 | `sync/rwlock.rs` | rwlock family: atomic reader counts + writer word with documented pairing; guards ride the held lifetime; panic rows best-effort |
| INV-SPIN-1 | `sync/spinlock.rs` | spinlock guards ride the held-lock lifetime; panic/deadlock-warn rows are PANIC-TIME BEST-EFFORT (tolerate garbage; the machine is already failing) |
| INV-TASKLET-1 | `interrupt/tasklet.rs` | tasklet family: intrusive list is F6-registered; clone-to-claim rides the per-CPU list lock + Release count |
| INV-SMALLALLOC-1 | `mm/small_alloc.rs` | small allocator: magazine spans/class pages owned by the class lock; arena base installed once |
| INV-UACCESS-SAFE-1 | `arch/uaccess_safe.rs` | the capsule's own edges: one audited primitive call per wrapper (INV-UACCESS-1); UserPtr/Slice carry the addr/len pair |
| INV-TESTHARNESS-1 | `tests/*.rs` | in-kernel test harnesses: adversarial raw statics are the thing under test; unit-test feature only |

| INV-KSWAPD-1 | `mm/kswapd.rs` | reclaim scanner: zone/LRU-locked list walks; descriptor updates inside the isolation window |

| INV-SEQLOCK-1 | `sync/seqlock.rs` | seqlock family: even-sequence validated reads, exclusive writer phase, the UnsafeCell IS the discipline |
| INV-RWSEM-1 | `sync/rwsem.rs` | rwsem family: count-word protocol pairs with the waitqueue; guards ride the held lifetime; panic rows best-effort |
| INV-RMAP-1 | `mm/rmap.rs` | reverse-map family: map-locked walks; index words read under the rmap lock's Release publication |
| INV-PAGEDESC-1 | `mm/page_desc.rs` | vmemmap family: pfn-addressed descriptors through the managed-range-checked linear array; lock-free flag atomics |

| INV-SENDSYNC-1 | cross-file | per-field Send/Sync impls on device/node structs (virtio_gpu/input, NetDevice, DebugFsNode, KObject, VfsMount, FsStruct, RootFSPathCache, MmStruct, VmaManager, fair-timeline nodes): each carried by that struct's own locks/atomics/write-once cells — spot-checked per impl at retag |
| INV-COV-1 | `cov.rs` | coverage runtime's instrumented edge (capture under the cov-dump feature only) |
| INV-STATIC-CELL-1 | cross-file | OnceCell/MaybeUninit static-singleton publishes (KERNEL_LAYOUT, NODE_DATA banks, deferred-free POOL, vmemmap stats): single early-boot writer under the init order, shared readers after |
| INV-IOURING-REGION-1 | `io_uring/mod.rs` | the ring region family: alloc/free of the shared rings + page pins; views ride INV-IOURING-RING-1 |
| INV-SYSV-UAPI-2 | `ipc/sysv_*.rs` | residual uaccess staging rows (sops copy edges + shm page ops) on the capsule boundary |
| INV-KTASK-1 | cross-file | (*task)/task-ref rows where the source is a typed &Task/&mut Task or a pinned handle (pid_hash/current callers) — the cargo-cult audit applies, adopt rows ride INV-TASKREF-1 |

## Round-D contract addendum (flip-window drift)

| INV id | owner file | contract (headline) |
|---|---|---|
| INV-AE-ZP | `arch/aarch64/mm/page_fault.rs` | Exclusively owned fresh page inside the linear map (INV-AE-ZP). |
| INV-MM-10 | `mm/mod.rs` | Contract (INV-MM-10): `root_ppn` must be a live page-table root and |
| INV-MM-11 | `mm/edges.rs` | INV-MM-11: the kernel-layout OnceCell pair (init-guarded static). |
| INV-MM-12 | `mm/pglist.rs` | Early boot only, before other CPUs are online (INV-MM-12 init arm |
| INV-MM-13 | `mm/edges.rs` | INV-MM-13: the small-object allocator's in-page layout. Every address |
| INV-MM-5 | `mm/pcp.rs` | Sync proof + raw-row edges live in mm::edges (INV-MM-5). |
| INV-MM-6 | `mm/edges.rs` | kernel buffer (INV-MM-6 pinned-alias arm: the pin keeps the frame |
| INV-MM-7 | `mm/page_alloc.rs` | Fresh allocation, exclusively owned (INV-MM-7 page-slice arm). |
| INV-MM-8 | `mm/deferred_free.rs` | INV-MM-8: the lock is held. |
| INV-MM-9 | `mm/vmemmap.rs` | mutation concurrent with vmemmap reads) — INV-MM-9. |
| INV-RE-ZP | `arch/riscv64/mm/page_fault.rs` | The page is fresh and exclusively owned (INV-RE-ZP: alloc_user_phys_page |
| INV-XE-PIO-1 | `arch/x86_64/cpu.rs` | Port I/O (INV-XE-PIO-1) |
| INV-XE-ZP | `arch/x86_64/mm/unsafe_edges.rs` | frame exclusively — INV-XE-ZP in mmu_init). |

## Round-D contract addendum (milestone-1 drift)

| INV id | owner file | contract (headline) |
|---|---|---|
| INV-FS-FILEINODE-1 | `fs/unsafe_edges.rs` | INV-FS-FILEINODE-1: `File::inode` is an `UnsafeCell<Option<Arc<Inode>>>` |
| INV-FS-FILEINODE-2 | `fs/unsafe_edges.rs` | INV-FS-FILEINODE-2: the install twin of [`file_inode`] — writes the |
| INV-FS-FILEPRIV-2 | `fs/unsafe_edges.rs` | INV-FS-FILEPRIV-2: the take-and-reclaim twin of file_privdata_ref — |

**Round-5 conversion receipts (what this register is the residue of):**
blkdev fn-pointer ABI de-signed (registration is the audited edge,
INV-BLKDEV-2/3); OnceSlot (INV-SLOT-1/2/3) owns every publish-once
singleton that was `static mut` (virtio disks, evdev, net devices,
softirq vectors, TCP managers, ksoftirqd, PLIC domain); MmioRegion owns
every register window (gicv3, plic — including the asm-lw/sw style
leftovers, hpet, pci config, virtio-gpu config, framebuffer pixels,
ACPI tables); the net header edges (INH-BUF-3/4) own every protocol
parse/build; `File::private_data_ptr` + `net::file_arc` (INV-NETARC-1)
own the file-slot Arc family; the uaccess_safe API owns every
copy_in/copy_out; dfx/sbi_debug.rs deleted (dead hunt module, zero
consumers).

### 5.x e2fsck pre-existing findings (adjudicated 2026-11-18, fio-delalloc lane)

Byte-identical e2fsck findings on clean-poweroff AND hard-kill images
of main vs the lane branch — pre-existing, not introduced by any
current change; all auto-fixable, no structural corruption observed:
- extent-node checksum mismatch (metadata_csum family);
- stale BLOCK_UNINIT in group descriptors;
- block/inode free-count drift.
Open: root-cause each (candidate surfaces: the metadata_csum
compute-on-write path, the group-descriptor init/update path, and
delalloc-vs-free-count accounting), then this register entry closes
with per-finding root cause + fix. Severity: low (fsck -a heals; no
observed data loss in any verify=md5 battery), but the family is
registered per the data-corruption doctrine.

## 6. Process (how this grows)
- Every merged round that lands a safety property, a perf number, or a
  bug-class elimination appends its evidence here (AGENTS.md rule,
  2026-11-03) — same change, not a follow-up.
- The arch lane re-mines lane histories each round for §2 taxonomy
  rows and §5 gap closures.
- No entry without an artifact pointer; numbers from same-rig A/B.
- Round-3 (2026-11-03): §2.1 taxonomy v1 landed (33 adjudicated
  memory-corruption rows, residency split 23/10, corrected headline
  claim); §5 gaps register v1; §3 pairing sentences completed.
- Observability wave 3 (2026-11-04, dfx-trace3 merge): event catalog
  37 → 51 (ext4:/jbd2: reference families + rux:epoll); disabled-site
  cost discipline held (39 kernel sites one-load, ASM-verified,
  addresses in the lane record); enabled cost opt-in at 13-35
  ns/record; events-off census A/B identical (TERM-DESCHED 8/8, 0
  panics both sides). Real bug fixed in the same change: the round-2
  alias CONSUMER (boot arming loop in DfxSwitch::set) was silently
  dropped by a merge while its table survived — dfx= hunt boots had
  armed nothing until restored. Lesson: table+consumer pairs
  reconcile as one unit; keeping the table and losing the call site
  is a silent observability outage, not a clean merge.
  Source: dfx-trace3 TASK.md round-3 record (run/tr3-base-check.log,
  census A/B logs in the lane worktree).
- Trace per-CPU sequencing round (2026-11-06, oh-tracepc): GLOBAL_SEQ
  (one atomic for every record on every CPU) replaced by per-ring
  counters + read-time timestamp merge — the reference's
  ring_buffer.c/__find_next_entry contract, verified on 4-CPU real
  data (500-record merged window globally ts-sorted). The reference's
  trace_event= boot parameter landed with it (deterministic boot-time
  arming for any lane). Evidence: §3 bullet above; oh-tracepc TASK.md
  (functional + gate record).
- OH bring-up campaign round (2026-11-10..11, oh-crash lane): the
  corruption class struck again and was again contained by the
  taxonomy's discipline — every row below had its fix diff inspected
  for residency before it landed here.
  - munmap same-mm race Face B (x86_64, 427453d5): the >4MB
    deferred-zap window left (VMA gone AND PTEs live); a racing
    same-mm mmap's fresh pages were zapped+freed and the refault
    zero-filled — the classic stray-clear signature, caught as
    mallocng heap corruption in OH services (#GP storm at
    ld-musl+0xba256). Residency: the zap walk is unsafe interior
    (raw PTE surgery). Fixed by the per-piece cursor loop
    (surgery+zap under one guard).
  - munmap Face A (all arches, same commit): chunk search restarted
    from addr_us and ate fresh VMAs in processed holes. Same
    residency class; cursor added everywhere.
  - mremap move non-atomicity (45fa58be): the [mmap(new), copy] gap
    let a sibling clear the move source; copy installed nothing and
    the destination fault-filled zeros — the last zero-producer of
    the hunt. Fixed with MmStruct::mm_surgery, a per-mm whole-syscall
    Rwsem (mmap_lock(write) parity — the reference's answer to
    exactly this family; the 91st then converted the spin form to
    Rwsem after it produced the pristine-boot meltdown).
  - The instrumentation itself is the receipt: REMOTE-BT (live remote
    stack over IRQ_WORK IPI), GP-PTE frame forensics, UNWATCH-COVER
    named the unmapping pid/range at #GP time. Same-rig A/B: armed
    60s hiperf records 3/3 boots zero GPs (was ~60% corrupting).
  - sys_sync metadata durability (fs-integrity lane, in flight as of
    this round): sync(2) returns success while the on-disk inode
    never learns the new size — after a hard reset a 32MB file reads
    back size 0 (md5-of-empty) with its data blocks verifiably ON the
    device (2.6M raw-grep hits of an 8MB pattern in the crashed
    image). Classified (b)-leaning-(a): no wrong-memory access, but
    a durability-contract violation that destroys data as surely.
    The hunt chain (fi3/fi4/fi5/fi7/fi8 boots, FI-* instruments,
    crash-window A/B rigs) is on branch fs-integrity; the fix and
    its zero-loss acceptance are the lane's deliverable.
  - Panic-path zombie face (22789bd2): the dump-then-stop ordering
    let a hung panic report wedge CPUs one by one after
    sysrq-c — smp_send_stop moved before the dumps. Class (c): loud
    by design, now also terminal by design.
  - binder dual BR_DEAD_REPLY (63dbeae4): a dying service proc
    delivered the SAME pending sync transaction's death twice (the
    cross-proc txn_stack walk + the dying side's own drain), which
    desynced libipc's completion bookkeeping into a guard-storm
    (80 BR_FAILED_REPLY hits) and aborted foundation. The reference
    cannot dual-deliver (single-slot return_error); four-piece parity
    fix. Class (b): protocol semantics, in-bounds.
  - futex COW-rekey lost wakes (190301611, futex-lostwake lane): the
    futex key hashed EVERY word — private and shared — by the physical
    frame. An anon word's frame is a COW transient (fork marks the
    parent PTE RO; the next store swaps the frame), so any waiter
    parked across a fork+write cycle became unreachable: the waker
    hashed the fresh frame and scanned an empty bucket, the waiter
    slept in the old frame's bucket forever — 8/8 parkers lost as a
    group with a live re-waking waker and ZERO scheduler forensics
    (lostwake.c fpns surface, 5/5 pre-fix). Same-mechanism evidence:
    run/lostwake-prefix-d1.log wake-miss lines show waiter phys
    0x7ffc7xxx pinned at park vs waker phys changing every kill cycle
    (0x7ff29xxx → 0x2c05cxxx → 0x7ff23xxx), same mm, same uaddr. The
    class also ate PRIVATE-flag futexes (musl ctid/join words under
    fork churn — a candidate slice of the OH storm's stranded-thread
    third). Fix is reference get_futex_key parity: anon words key
    (mm, uaddr) — Linux's PageAnon/FUT_OFF_MMSHARED rule — and only
    MAP_SHARED words key the stable frame; the private hot path also
    got cheaper (no page-table walk per key). Class (b): protocol
    semantics, in-bounds; bug-class elimination (frame-transient keys).
    Gate: fpns wedge futex=0 across 5 debug + 2 release legs
    (run/lostwake-gate-d*.log, run/lostwake-fix2-r*.log), make test
    green, pbench P5 rows at/below baseline bands (p5a_pipe 1.84 µs
    vs 2.1-2.3 band, tcg smp2 rig).
- Merge-day round (2026-11-14, twelve first-parent merges,
  94e1338b7..8f4a4a259): every fix classified against the §2 taxonomy
  before it landed here; two instrument families were convicted by
  their own measurements in the same round (honesty notes inline).
  - Signal-fault semantics parity (arena-mmap, merge 94e1338b7,
    commits 4c96c783/8bb0f731/065e7dd6): SIGSEGV/SIGBUS siginfo now
    carries the real fault address and class on all three arches
    (was: info-less send falling back to the SI_KERNEL placeholder,
    whose si_pid lands at the sigfault._addr offset — observed
    si_addr=0x1 from pid 1, si_code=128; class (b), signal-ABI
    parity). Safety property: an SA_SIGINFO handler can compute the
    faulting page — the FFRT 0x7ff1 fault-loop family (~10 Hz under
    OH load, the mmi_service 148.9 s death) is gone: zero loop
    occurrences across 3 OH boots, mmi received its two historical
    fault faces once each with correct si_addr, installed the page,
    and survived (SIGDEATH 0). With the vDSO DT_STRTAB/DT_SYMTAB
    swap fixed (musl resolves __vdso_clock_gettime,
    found=0x3fbec01800 under AT_SYSINFO_EHDR) the arena
    demand-paging pattern runs reference-identical end to end: 19/19
    probe checks (userspace probes archive :: test/arena.c; host
    ground truth 19/19, serial 19/19). Unaligned MAP_FIXED /
    MAP_FIXED_NOREPLACE now returns EINVAL (was silent truncation
    through VirtAddr masking). riscv64 make test 1328/1328. Artifacts:
    arena-mmap lane run/ARENA-FINDINGS.md + run/arena-rux-serial.log.
  - Program break per-mm on x86_64 (uboot-campaign, merge 28b880495,
    commit d47c73a3f): the §2.1 boundary row's fix ported to main
    with its own A/B on the unified KVM SMP8 8G rig — 24 boots:
    shell-SIGSEGV boots 3/12 -> 0/12, campaign success 11/12 ->
    12/12, guest-true shell-up median 6 s and desktop frame 9.1 s
    unchanged (zero timing cost; one uncontended per-mm brk_lock
    acquire per call). make test 1329/1329. The boundary row above
    was updated by the same commit. Artifacts: uboot-campaign lane
    run/CAMPAIGN.md + run/boots/ (per-boot serial/result/png sets).
  - epoll fds implement real ep_poll semantics (hilog-flood, merge
    7415622ea, commits 41281d207/c1d9ff6c9/deea2dd6): EPOLL_OPS files
    carried no poll fn, so the regular-file fallback reported every
    nested epoll fd POLLIN|POLLRDNORM forever — every
    FFRT/libinput-based OH service loop spun 10-60k rounds/s logging
    empty passes (the hilog flood fabric). Class (b) poll parity;
    Linux ep_poll reports POLLIN iff a wait would deliver now.
    Measured (same rig, same instruments, pre -> post): writev
    attempted 63-102k/s -> 1.7-3.7k/s (25-50x down), EAGAIN flow
    control frozen at 72.5k from t=60 (zero new for 4 min),
    clock_gettime volume 157k/s -> ~15k/s, appspawn fork 130-272 ms
    -> 85-90 ms; guest CPU 579% of 800% at baseline vs the reference
    kernel's 17.5% on the same images (post-fix CPU is
    boot-dependent — the fabric syscall burn is gone, per the lane's
    honest note). Hang-class elimination: the permanently-readable-
    nested-epoll spin family. Two in-tree tests pinning the old
    no-poll shape were updated to the parity shape. Artifacts:
    hilog-flood lane run/HILOG-FINDINGS.md + run/oh-b*.log census
    dumps.
  - Ubuntu 24.04 systemd to graphical.target (ub2404, merge
    6770963ea, commits 3019e35e1/2449a4d89): unix setsockopt errno
    family (SO_TIMESTAMP/SO_PASSSEC/SO_TIMESTAMPNS(+_NEW,
    TIMESTAMPING) accepted; ENOPROTOOPT not EAFNOSUPPORT — journald
    treats the old errno as fatal at boot #1); tmpfs fallocate
    (journald v255 fallocates its seqnum sidecar on /run before
    MAP_SHARED mmap — ENOSYS was fatal; this is the fix that made
    journald start); securityfs/ramfs/mqueue/debugfs/tracefs mount
    arms (dev-mqueue + sys-kernel-{debug,tracing,security} mounts
    succeed kernel-side). systemd 255 as PID 1 now reaches
    multi-user.target AND graphical.target (~1 min 40 s userspace)
    with journald, logind, dbus, udisks2 and network-online live.
    Class (b) throughout. Artifacts: ub2404 lane run/UB2404-STATUS.md
    + run/serial-121527.log.
  - Fault-path default death is a GROUP death (huks-wedge, merge
    5fb35cba7, commit 584c83e7a): Linux force_sig_fault ->
    do_group_exit parity at 15 fault sites x 3 arches (x86_64 8,
    riscv64 3, aarch64 4; was thread-only do_exit(-SIGSEGV) — a
    faulting worker left the daemon alive holding orphaned userspace
    locks). Safety property (signal semantics parity) AND hang-class
    elimination, live-verified on hw7: the identical huks_service
    boundary SEGV (936-byte copy straddling a 28 KB FFRT
    worker-stack guard, 0x478 bytes left) that wedged hw5 (four
    frozen musl __lock words; 60-370 s park chains through
    softbus/accountmgr/foundation/mmi) now dies as a group
    (grpexit=TRUE), init reaps it (SIGCHLD, status 11), the service
    respawns and is reaped again on its next fault — and TXN-HANG
    rows for the dead tgid are ZERO (no orphaned locks, no parked
    loopers). The orphaned-mutex wedge bootstrap (Edge A) is
    eliminated; the no-fault silent-stop class (Edge B) remains
    open. Artifacts: huks-wedge lane run/HUKS-FINDINGS.md +
    run/oh-hw5w1/hw7w1-serial.log.
  - R127 wait-queue hardening + wake-path exoneration (wake-drop,
    merge f4c57e7c6, commits 69f5d128e/857418948/765979874/b80f76a55/
    fecbd8ccc): wait entries keyed by (task, registration pid) with
    a wake-time staleness screen that evicts entries naming freed or
    recycled Task pages — closing the one silent remover the old
    kernel had (remove-by-pointer on a recycled page could strip a
    dead reader's leaked entry and wake a wrong task; corruption-
    class consequence made unreachable); WQLEAK names any future
    exit-without-unwind at exit time (live wq_regs counter,
    re-zeroed on page reuse). The class did not fire in the verdict
    boots (stE=0, WQLEAK=0) — banked as defense-in-depth. Exoneration
    with receipts: 8 verdicted wakes across 4 injected boots — 4
    DELIVERED (state transition INTERRUPTIBLE->RUNNING, GRQ linkage
    observed, target read within microseconds), 4 REFUSED (target
    already running, the legitimate W1 token return), ~880 EMPTY
    pushes (no waiter). The input-chain death is OH userspace (samgr
    kills dhardware mid-boot; audio_server's node-reader never
    re-polls the input fds). Artifacts: wake-drop lane
    run/WAKE-DROP-FINDINGS.md + run/serial-boot-r8..r11.log.
  - Reaper machinery exonerated (reaper-waitid, merge 537f9e6ed,
    commit adc67c975): ~1700 s of probed OH uptime across 5 boots —
    waitid is NEVER used (0 events, 0 polls of any kind); wait4
    (WNOHANG from appspawn, blocking from init's rc scripts) is the
    only channel; 788/788 leader exits reaped, zero zombies older
    than 10 s (ZLINGER=0), worst linger 1.6 s, appspawn reaps land
    in the same 0.1 s tick as the exit. The systemui incarnation
    cycle is a timing-sensitive userspace race (exit_group(-2) mid
    IPC handshake on fd 3, FFRT-arena address family, with
    clock_gettime -1 and writev EAGAIN in the tail) — the kernel
    reap/wait machinery is fully behaved. Negative result with
    receipts, kept per the honesty rule. Artifacts: reaper-waitid
    lane run/REAPER-FINDINGS.md + run/serial*.log, table-boot*.txt.
  - R87 secondary-bringup window closed (riscv-smp8-panic, merge
    f5416e8a4, commits 23c649335/1915f975c/5d2427802): secondaries
    enabled the timer interrupt BEFORE sched::init_secondary()
    published PER_CPU[hart] — during the memory-scaling BSP init
    tail, ticks scheduled on zeroed per-CPU slots and the ensuing
    slot-ownership fight produced mixed-context resumes (tp from one
    task, sp on another's stack, pc on a third's — row 17's family,
    the (a)-consequence class, caught loudly as KERNPANIC illegal
    instruction). Linux-parity fix: no interrupts on a secondary
    until per-CPU state is published (timer after init_secondary;
    the boot-complete wait spins with sie=0). smp2/8G boots with zero
    detector lines (previously 3 at jiffies 1-2). Post-fix matrix
    (minimal-rootfs ls/proc gate, 16 smp/mem cells): 13/16 clean;
    the previously-failing 5/1G, 7/1G, 8/1G, 8/2G cells are now
    clean; the residual ~1/3 timing race on smp8-class cells (the
    fair.rs orphan-sweep ownership fight) is handed to the sched lane
    with named entry points. trap.S MAX_CPUS clamps now derive from
    config (the stale literal 4 made harts 4-7 take CPU0's interrupt
    stack); ksoftirqd bring-up is create->bind->enqueue (Linux
    parity). make test green (one tcp RTT test needed a
    determinism fix — the pre-fix suite had been riding accidental
    secondary ticks). Artifacts: riscv-smp8-panic lane
    run/PANIC-FINDINGS.md + run/mx3-*.log matrix.
  - Honesty note — the R74/R83/R85 "ksp smear" never existed: the
    ksp tripwire printed the qword as TWO decimal numbers with no
    separator; read as one number and split at the "natural" 9/9
    digits, legal stack addresses decode to the hunted signature
    (429496725431981568 re-split at 10/8 is 0xffffffd601e80000 =
    idle[1]'s kernel stack top; the "hi32=0x19999995 magic" was an
    artifact of the mis-split). Hardware watchpoints on the words
    AND their identity/direct-map aliases (hunt13/14/15) never saw a
    garbage store while the tripwire still printed "garbage" in the
    same boots. §2.1's trap.S ti_user_sp/ti_kernel_sp rows
    (c1539f6e/8b8bdd16) are untouched — different bugs, convicted by
    their fix diffs. The R85 ksp repair gates in trap.S stay
    inert-but-harmless (they repair values that were never broken);
    r83hunt.rs's 0x19999995 fingerprint scan can never match —
    cleanup recommended, deliberately not in this round. Instruments
    get convicted too (PTGUARD/FREEGUARD precedent).
  - vDSO DT_VERDEF chain + kernel exculpated at the frozen word
    (rwlock-livelock, merge 95b5e61fb, commits
    a668e77ff/ac33690d2/1d0ed59ab): Go runtimes dereference
    DT_VERDEF unconditionally — snapd died at runtime.vdsoFindVersion
    +0x33 (cr2=0x2, nil section pointer) on a verdef-less vDSO. The
    vDSO now publishes DT_VERDEF/DT_VERDEFNUM/DT_VERSYM with the
    LINUX_2.6 chain (mirroring arch/x86/entry/vdso); glibc is
    indifferent, Go requires it; verified by boots I/J/K (snapd runs
    past its clock reads). The Ubuntu 24.04 mid-boot freeze decoded
    to a glibc pthread_mutex (GLib gthreadpool's
    spawn_thread_queue->mutex) left locked with no owner — and the
    kernel is exculpated AT THE WORD: across boots F/G/J/K/L/M the
    word goes silent forever after formation (zero futex ops on it),
    the one pre-freeze WAKE(val=1, ret=1) was DELIVERED (the woken
    waiter's WAIT returned ret=0 immediately), no kernel code writes
    user futex words on the WAIT/WAKE paths, and no runnable task
    was stranded (tgid dumps: all parked). Verdict (a) of the
    a/b/c ladder: the unlock that would free the waiter is never
    issued by userspace. The terminal shape is word=2 (glibc waiters
    bit — every future unlock MUST futex_wake, and none ever does);
    word=1 stalls can self-heal and are invisible to the census
    heuristic (registered as a follow-up). Artifacts: rwlock-livelock
    lane run/LIVELOCK-FINDINGS.md + run/serial-F..M.log.
  - Honesty note — the fuxwatch instrument was wedging its own
    subject (huks-wedge): the futex write-watch left abandoned watch
    pages W-cleared, spraying SEGV_ACCERR into innocent userspace —
    hw1's "holder vanished" face was the instrument's fault (a
    distributeddata mutex-RELEASE store took the abandoned page's
    fault; the mutex froze for the rest of the boot), not a
    userspace bug. Fixed by fuxwatch_retire_page before every slot
    move + clean shutdown at budget trip + unconditional W-restore
    in the fault hook; hw5 (fixed kernel): zero
    SEGV-on-watched-page events across 420 s. Every pre-hw5 boot
    that armed fuxwatch on a later-abandoned page carries
    instrument-induced SEGVs in its timeline — hunt priors
    re-weighted accordingly. Artifacts: huks-wedge lane
    run/HUKS-FINDINGS.md §3.
  - Tier-1 volume baseline re-banked (gate-infra, merge d8476534e):
    total syscall volume moved from the superseded 126.0M
    tok109-depth family to 15.36M on the tok-r4fix vehicle (release
    f5416e8a4: 15,359,337 @t=120s; debug 95b5e61fb sysrep1:
    15,253,824 @t=720s — 0.7% apart, build-profile-independent);
    dated section and vehicle-protection rules in
    docs/development/perf-gate-baseline.md. Docs-only change.
  - Dump line-atomicity + hilogcensus/spinwatch tracepoint migration
    (obs-hygiene, merge 8f4a4a259, commits 3f87a9ee6/a77685745):
    hunt dumps were per-byte raw UART writes that spliced with the
    /dev/kmsg flood — 115/6783 task lines destroyed (1.7%) on the
    before boot. Per-line staging under printk's console-emit lock
    with PER-CPU stages: 1506/1506 well-formed (r2), 881/883 (r3 —
    both residual splices came from the deliberately-lockless
    preempt-underflow crash printer, not the funnel), ENQ hunt lines
    240/240 whole (was char-mangled). Two in-round defects found by
    the smoke boots themselves and fixed: the shared stage
    byte-mixed under concurrent dumpers (per-CPU stages), and the
    emit-lock wait ran IRQs-off inside the irqsave guard and tripped
    the RCU detector once per boot (the flush now copies the line to
    the stack, drops the guard, flushes with the caller's interrupt
    state; Full budget 50 ms irqs-on for dumps, Brief 100 µs for
    GRQ-held/IRQ-context hunt prints). hilogcensus/spinwatch moved
    to unified tracepoints (events 57-60: rux:hilog_census,
    hilog_kmsg, spinwatch, spinwatch_fd) with the old dfx= tokens as
    boot-time aliases; set_event arming now takes effect live (the
    cached tri-state froze the verdict until reboot). Known residual
    (documented, follow-up lane): brief-budget fallbacks can append
    line-granular onto a long kmsg record's tail (14/238 ENQ refs in
    r2 — whole line visible, no char mixing); the deferred-ring
    design that kills the class is specified in the lane record.
    Artifacts: obs-hygiene lane run/OBS-HYGIENE.md +
    oh-before/r2/r3-serial.log.
  - Rig and gate repairs (same day): run-oh.sh / run-x86-ub.sh
    unified at KVM SMP8 8G (8b21a8440, 2f2c236ee; doc sweep
    27ee22415; the stale ">=3G hits the q35 PCI hole" wall did not
    reproduce — every 8G boot probes all virtio devices clean, the
    above-4G BARs ioremap through the modern path); pbench.c path
    fix after the 2026-11-11 probe re-org (1342fb78f — Tier-2 gate
    runs had been dying at probe build, rc=2); pa-boot.sh census
    token fix (untracked run/ script — note only; with the token
    fixed the census reads return to band, TERM 8 / REFUSED 31 on
    the merged 6770963ea kernel).
- falloc-wedge (2026-11-16, branch falloc-wedge, six commits
  5f58ca02f..3d9ac97c2): the fallocate05/06 family closed end-to-end.
  Bug classes eliminated, all logic bugs in safe code (no unsafe
  implicated): (1) acknowledged-data loss from the fallocate epilogue's
  whole-inode page-cache invalidation dropping still-dirty
  delayed-allocation pages (punchprobe3: sample@0 1 -> 0 across a
  plain mode-0 fallocate, no flush involved, root ext4 AND loop-stacked
  ext2) — replaced by never-invalidate-on-allocate + range-bounded
  span invalidation owned by the punch itself; (2) PUNCH_HOLE that
  deallocated nothing (zero-in-place arms) and clobbered misaligned
  edge bytes — reference-shaped pre-sync + extent split + indirect
  interior free + zeroed edges; (3) the delayed-allocation
  dirty-balloon wedge (243k dirty pages skipping eviction, zone at
  zero, reclaim re-entering the loop io lock, fdreap RCU stall) —
  writer-side writeback watermark + system-wide recovery (D-20), eager
  ENOSPC on extending writes at zero free blocks, dying-task reclaim
  unwind (fatal_signal_pending shape); (4) the loop io_lock spinlock
  monopolist window (holder sleeps through journal/I-O/reclaim with
  preemption off — INV-LOCK-8 rule 3) — SleepMutex. Numbers:
  fallocate05 3/3 + fallocate06 3/3 PASS fresh boots (RC=0, 16/24
  TPASS, 0 TFAIL; run/shell-f56-fin{1,2,3}.log and predecessor
  iso runs run/shell-f05-iso{1,2,3}.log / shell-ver-f06.log), mm
  storm 111 runs zero forensics events (run/res-storm1.txt), triple
  builds rc=0, riscv make test 1328/1328 (run/maketest-final.log).
  WB-WATERMARK rows on the fill show the mark un-tripping (free
  137k vs mark 121k, flushed 15.8k + shrunk 29.6k pages in one
  215-jiffy round). Full record: run/FALLOC-WEDGE.md.

- Batched direct I/O + journal write-through (fio-2x lane,
  5606622b8 + 73f0ee509, 2026-11-17): fio 3.36 static, q35 KVM
  smp8/8G, same 4 GiB ext4 data disk both arms (snapshot=on, identical
  bytes per boot), 3 interleaved reps, medians — 1M direct read
  40.8 → 4711 MiB/s (ref 9600; 226x-behind → 2.0x), 1M direct write
  93.9 → 1583 (ref 4019; 57x → 2.5x), 4k randwrite+fsync 260.6 →
  2727 IOPS (ref 15.8k; 7.7x → 5.8x). The pbench p6_write_fsync gate
  row improves vs same-window main base: 8783 vs 14891 µs (0.59x,
  interleaved KVM debug boards, run/pbench-ab-mkdrmdir.log). Safety
  pairing: the write fast arm's DMA borrows the caller's buffer
  (`WriteBatch::submit_ref`) — the device-owned-buffer window is a
  borrowck-enforced lifetime (drain before return), removing the
  hand-rolled pin/unpin race class, not narrowing it. Honest note:
  the same round found a class-(b) LOGIC bug in SAFE code — the
  ee_len==0x8000 max-written extent decoded as length-0/unwritten at
  every inline decode site, so >=128 MiB contiguous files silently
  read back as ZEROS (in-bounds, no memory corruption; caught by
  in-guest md5sum vs host digest, not by the type system — safe code
  removed the C pointer classes, not logic bugs). Fixed by
  centralizing the on-disk discipline in `Ext4Extent::length` /
  `is_unwritten`, one accessor for all sites; every pre-fix
  measurement on such files is void (the lane record lists which).
  Artifacts: run/FIO-2X.md, run/ab-final3-*.txt,
  run/md5-rand1g.log.
- getdents full-dir sweep (getdents lane, 2026-11-17; pbench
  dual-kernel rig, q35 KVM smp8/2G, 1000-entry ext4 dir, 32 KiB
  buffer, per-sample fresh-fd sweep to EOF, n=1000): 1374.3 ->
  37.0 µs vs reference Linux 7.0.0-38 at 72.2 µs (19.0x behind ->
  1.95x AHEAD; interleaved 3+3+2 boots, medians 1374.3/1378.4/1375.9
  vs 37.21/37.23/36.80, ref 72.23/72.78). Safety pairing: the whole
  getdents64 path for ext4 no longer materializes the directory at
  all — the unbounded-allocation bug class (4 MiB whole-dir Vec
  ALLOCTHROW panic at the le5 V0 boot, the heap-budget guards the
  launcher-errno lane added) is structurally gone from the steady
  path: ext4_readdir_fill packs linux_dirent64 records block-at-a-time
  into the caller's buffer, holding only one pinned BufferHead at a
  time (released on every exit path, including the buffer-full
  break). Honest note: found and fixed a first-draft BufferHead
  refcount leak on the buffer-full exit during lane self-review (no
  measurement showed it; the code path only triggers on small
  buffers) — the functional probe's 512-byte walks now cover it.
  Artifacts: run/GETDENTS.md, run/pb-gdab-*.log, run/pb-gdref-*.log.
- oc-rc round (2026-11-17): §3 close(2) entry above; rust-native
  register §M carries the design + same-rig numbers; the ext4
  capability-matrix pin failed on the deliberately removed close slot
  and was updated in the same change (the shape test working as
  designed — the removal is documented at both the ops table and the
  pin).
- rt-r6 round (2026-11-18): R6 PI chains. Safety properties landed
  with measured evidence: (1) the PI chain walk holds AT MOST ONE PI
  bucket lock at a time (D-27) — the reference's pi_lock/wait_lock
  lock-order hazard class is structurally absent; verified by
  pi_chain 1000-round chain-walk stress with zero wedges and the
  INV-C3 bounded-walk model proof. (2) The glibc robust-PI death
  contract (LOCK_PI returns 0 with FUTEX_OWNER_DIED in the word)
  eliminates glibc's futex-fatal abort on owner death — pi_glibc's
  in-process pthread_exit and cross-process SIGKILL scenarios both
  recover via pthread_mutex_consistent (3/3). (3) The cycle-detection
  fix (owner-side walk) turns a silent graph deadlock (X owns A, Y
  blocked on A, X blocks on B owned by Y — previously queued
  silently) into EDEADLK at block time; caught by the INV model's
  cycle scenario before any boot. (4) Kernel-keyed PI states carry a
  key_is_kernel guard on every user-word access — a kernel rt-mutex
  key's uaddr is a kernel static; writing through it would be kernel
  memory corruption (compile-time-impossible class eliminated by the
  runtime guard, exercised by the rt-mode conversions surviving the
  full battery). Bug-class taxonomy: the EOWNERDEAD contract bug and
  the cycle blindness lived in SAFE code (no unsafe introduced); the
  walk's unsafe surface is the same raw-pointer discipline as the
  existing engine (queued-waiter task pointers under the bucket, the
  documented contract). Honest gaps: multi-lock PI owners can
  chain-restore to an intermediate boosted config (never wrong-low,
  §5 candidate: per-task effective-priority tree in the reference's
  shape); the sticky-boost downgrade divergence (D-26 note). Artifacts:
  run/RT-R6.md (§3-§5), run/c*.log, run/g*.log.

  **Region-based batch allocation for order-0 bursts (bufw-parity,
  2026-11-18).** The page-cache bulk path's frame source (a 1 MiB
  buffered write asks for 256 pages in 64-bursts) paid four locked
  RMWs on shared lines per page inside the zone lock; the batch shape
  now claims each counter once per batch, drains the order-0 list
  directly, full-shatters one higher-order block when the list empties
  mid-burst, and serves the CPU's pcp row first — with the per-page
  safety invariants KEPT (MM-H2 descriptor init stays inside the zone
  lock; the SEED-ALLOC-BAD-POP pop-state forensic runs per page;
  INV-PCP-1/2/3 hold via the same three-state transitions, batched).
  Same-window interleaved A/B (q35 KVM smp8/8G, medians of 3): 1M
  buffered write avg-clat 78.4 vs reference 93.4 µs (1.19x ahead, from
  0.94x), BW 11.7 GiB/s vs 9600 MiB/s; the op's allocation term
  55k → 14k cycles (TSC phase probe). Kernel-vs-kernel pbench boards:
  all comparable rows flat or better (p6_append −3.6%, p6_unlink
  −3.5%, rest ≤ ±5.3%). fio verify=md5 buffered 4k+1M, unaligned-head
  4k+1M, write→fsync→read-back all err=0; make test 1335/1335;
  triple-arch rc=0. [lane worktree bufw-parity run/BUFW-PARITY.md]

  **Journal log-area lifecycle closed (journal-life, 2026-11-19).** The
  ext4-persist residual — journaled fs silently stops persisting after
  ~83 files under churn while create+fsync return success — was a
  two-layer data-loss class: (1) j_last was computed s_first + s_maxlen
  instead of the reference's s_maxlen, claiming one block BEYOND the
  journal inode as usable log; write-through commits keep tail == head,
  so the first commit whose span crossed the phantom block hit a jmap
  hole and aborted the journal permanently; (2) jbd2 returned POSITIVE
  errno across the syscall boundary (Err(30) → sys_mkdirat returned
  +30), so the dead journal surfaced as garbage non-error returns while
  nothing persisted — the API-contract break. Both fixed in the
  reference shape; running out of log now completes write-through-only
  with a WARN instead of aborting (__jbd2_log_wait_for_space is a no-op
  in this design: the log is empty between commits). Bug-class
  taxonomy: SAFE-code bugs (arithmetic + sign convention), no unsafe
  touched. Evidence: hard-kill battery 81/300 → 300/300 (x3) and
  900/900 on the 3x battery, content-OK all survivors, e2fsck in the
  accepted kill-window class, journal-less control unchanged;
  same-rig pbench A/B vs main all fs rows within ±2% (p2 −0.9%,
  write_fsync +0.7%, mkdrmdir +1.6%, unlink −4.4%); riscv make test and
  triple-arch builds green. [lane worktree journal-life
  run/JOURNAL-LIFE.md]

  **The exit-path stack-free safety closure (oh-launch round 10,
  2026-11-19).** Three stacked races could free a kernel stack its
  owner still executed on — the recycled-frame scribbler behind the
  string-byte execution hijacks (rip='s.boot.s'), the 0xb9 PTE face
  and the R83 ti_kernel_sp family: (1) the R86 deadline-heal reused
  the pick-side liveness check whose 50-jiffy age discount reads a
  monopolist/KVM-stalled switch-out as stale, then force-released the
  ownership qword under a still-switching owner; (2) the asm release
  store precedes the register restore, so the switcher's final
  loads/push/ret still ran on its own stack with on_cpu already
  false — a host deschedule there let the free win the race; (3) THE
  stale-rsp0 engine, caught in the act (fr3: STACKFREE-LIVE-RSP0 at
  1.472 s, panic 1 ms later): an aborted switch skips the rsp0
  install and a switch to idle silently keeps the previous value
  (the idle task's static boot-stack top fails the heap-bound
  screen), leaving a dying task's top installed while its stack was
  freed, recycled, and torn by the next trap frame pushed through
  it. The safety shape, all three: positive knowledge before a free
  (any-age SWITCHING_OUT marker, no live rsp0 naming the top),
  recovery paths that DEFER or WITHHOLD instead of proceeding
  (heal-fail re-parks the member for the next sweep; a stale-rsp0
  stack is leaked, never re-carved; bounded waits, never a spinning
  reaper), and two more blind printers unblinded (the rsp0 detector
  was pr_debug; both rsp0 keep-legs printed via putchar_no_lock —
  the fifth and sixth of the campaign). Evidence: the armed battery
  boots fr1/fr2/fr3 struck at 1.2-1.5 s on every prior kernel (the
  #GP-on-ret family); fr4 with the closure is the FIRST armed boot
  through the window — all three defenses fired in production (the
  same top=0xffff888079280000/pid=316 stack that killed fr3 was
  WITHHELD on fr4; FDM-DEFER member=319; FTS-SLOT-LEAK pid=316), 1187
  R56 aborts churned with zero early panic. Remaining honest gap:
  the 5-15 s degradation layer (stranded PICKED picks under the
  abort storm, panic-dumper re-entry halting a CPU, timer stall into
  a GRQ deadlock at 15.5 s) — the historical 6-22 s window family,
  now the outermost. make test 1555/1555 fresh rootfs; triple-arch
  rc=0. [lane worktree oh-launch run/OH-LAUNCH.md round 10]
  **Orphaned-lock-word class eliminated by construction (grq-source-fix,
  2026-11-19).** The round-6 GRQ_HELD per-cpu tracker made every GRQ
  release two steps (tracker-clear, then word-store); a fault landing
  in the gap stranded a word no tracker claimed — the gl3/gl4 shape
  (seven waiters, no holder) that was being papered over by a
  self-invented heal (force-release of an UNCLAIMED word; deleted —
  the reference has no counterpart, and acting on absence of evidence
  is the lying-slot-heal mistake shape). Source fix: the owner lives
  IN the lock word (`0` free, `cpu+1` held-by-cpu; acquire = one
  cmpxchg, release = one ordered Release store of 0 — spin_unlock
  stays the reference's single ordered store). GRQ_HELD, the
  grq_word_orphaned heal, and the TERM-GRQ-ORPHAN-WORD branch are
  gone; `grq_held_here`, the crime-scene dump's holder roles, and the
  terminal release's ownership proof are all DERIVED from the word —
  one authority that cannot disagree with itself. Detectors kept as
  debug_asserts (release-profile-qualified): holder_cpu's
  no-valid-owner assert plus the reference CONFIG_DEBUG_SPINLOCK
  ownership check in unlock(). Evidence: make test 1555/1555 with
  both detectors compiled in, zero fires; triple-arch builds rc=0;
  gl-class OH battery (q35 KVM smp8 8G, userdata-fresh3, release
  kernel, 3 boots + 1 debug): 0 orphaned words, 0 GRQ wedges, 0
  assertion fires, and the word-proven release exercised live on a
  real fault-inside-section event (gsf1: crime scene named cpu1/
  pid597 as holder from the word, TERM-GRQ-FORCE released it, six
  waiters proceeded). Protocol cost: release path drops one store
  (the tracker), acquire adds one per-cpu register read for the
  owner encoding. [lane worktree grq-lock-1st run/GRQ-LOCK-1ST.md
  §9]


  **The crash-path park and terminal-release closures (oh-launch round
  11, 2026-11-19).** Two more safety properties landed on the exit and
  crash paths: (1) the terminal deschedule loop's pre-schedule
  ownership release (the sc191 v2 shape) made {DEAD, !on_cpu} true
  while the dying task still executed its own schedule chain — the
  exit-path frees could not distinguish that from a completed
  switch-out and freed the stack under the running task (the
  rip=0x1/rip=heap/#GP-on-ret family at exit-storm time, multiplied by
  the abort storm's retry rounds); Task.terminal_switch_done — set
  only at the real-switch retire sites with a current() != prev
  discriminator so aborts never set it, re-armed each loop round — is
  now required by every stack-free predicate. Positive knowledge
  before a free, again. (2) A crashed CPU's park loop ran with
  whatever IF the fault arrived under; an interrupt-enabled park woke
  on the next timer tick and ran scheduler_tick on top of the broken
  dumper context, which acquired the runqueue and wedged inside it —
  fr7's crime scene is the first GRQ holder ever named (cpu4/pid356
  inside scheduler_tick, word=0x01 genuinely held, the park-time
  release at zero fires because the acquire came from the post-park
  interrupt). Every crash-path recursion park now disables interrupts
  before the eternal halt (the reference's panic_smp_self_stop shape):
  a dead CPU never takes interrupts again. Evidence: armed-battery
  boots — the panic count by 28 s fell from 4 (fr6) to 1 (fr7) with
  the window closed; the fr7 wedge mechanism convicted and closed
  same-round. Honest gaps: crash-path parks still release only the
  GRQ — a CPU faulting while holding any other lock strands it (fr9:
  the slab allocator lock in kmalloc, and a second static
  simultaneously); the small-int pt_regs writer (rip=1/rsp=0/badaddr=3
  pointer fields) remains at large and seeds every strand. make test
  1555/1555 fresh rootfs; triple-arch rc=0. [lane worktree oh-launch
  run/OH-LAUNCH.md round 11]

  **CR4.SMEP armed (oh-launch round 12, 2026-11-19).** The last
  scribbler face's amplifier closed: without SMEP the kernel EXECUTES
  user-mapped and zero pages, so a kernel rip landing on a small-int
  jump target (a return address or fn pointer overwritten with 1/0/3/7
  — PICK_LIVE, a bool, an enum tag) did not fault at the fetch — it
  executed mostly-zero bytes and only faulted later on a DATA access at
  a small address (the captured rip=0x1 rsp=0x0 badaddr=0x3 /
  badaddr=-0x30 shapes — the pt_regs was never corrupted; execution
  really was wandering the zero page). SMEP is now armed
  (CPUID.7.0:EBX[7]-gated, per-CPU through fpu_init's read-modify-write,
  BSP+APs), matching the reference kernel's default-deny: the same jump
  now faults AT THE TARGET — a clean #PF with badaddr=rip naming the
  hijack address, no zero-page cascade, no follow-on dumper re-entry
  crashing CPUs. The kernel-EXEC-fault routing in mm/exception.rs
  already documented these semantics; arming the bit makes the code
  match its own comment. make test 1555/1555; triple-arch rc=0. [lane
  worktree oh-launch run/OH-LAUNCH.md round 12]

  **The schedule-path state-write closure (oh-launch round 13,
  2026-11-19).** The last unconditional task-state writer on the
  schedule path is gone: the nanosleep-park rescue in __schedule's prev
  preparation flipped prev to RUNNING whenever a stale timed-sleep
  timer record read expired — with no sleeping-state check and no
  dead-check. The terminal deschedule path calls schedule() with
  exactly those stale records, so every retry round resurrected the
  parked-dying task DEAD->RUNNING (fr11's TERM-DESCHED state=0x1 rows,
  the pid-312 strand); every relink screen then legitimately treated
  the corpse as a live RUNNING task. The rescue now requires
  prev.state().is_sleeping() and clears the stale records on the
  refusing leg. Also latched: the user-segv forensic dump now carries
  the R73 re-entrancy guard the KERNPANIC dump has had since sc195 (a
  fault inside the forensics parked CPUs silently — fr13's mid-trace
  death with zero evidence). Evidence: fr13's TERM-DESCHED rows flipped
  from state=0x1 to properly-DEAD; fr14 became the campaign's FIRST
  full-300 s surviving armed boot (3 panics survived, zero deadlocks).
  The remaining failure is now pure liveness — the harvester steals
  dying CPUs' terminal picks (evidence chain and suggested fix shape
  handed to the pick-protocol lane in run/COORD-NOTE-R11.md). make test
  1555/1555 fresh rootfs; triple-arch rc=0. [lane worktree oh-launch
  run/OH-LAUNCH.md round 13]

## Unsafe-consolidation round (2026-11-27): the whole kernel's unsafe in 19 audited files

The mainline unsafe collection completed. Every subsystem's unsafe
operations now live in exactly one audited collection file
(`<subsystem>/unsafe.rs`, 18 files plus the root `kernel/src/unsafe.rs`),
each file-level `#![forbid(unsafe_code)]` everywhere else, and a
machine gate holds the boundary.

- **Boundary, compiler-enforced**: 401 files carry
  `#![forbid(unsafe_code)]`; the machine gate
  (`scripts/gate_unsafe_mainline.py`) scans the whole repo — rc=0 on
  the landed state (unsafe only in the audited files and `tests/`).
  A future unsafe outside the audited files cannot build; it never
  reaches review.
- **Numbers**: unsafe keyword 1,022 lines / 375,622 kernel lines =
  **0.27%** (pre-campaign reference point: 6,396 ledgered unsafe
  regions); SAFETY-comment coverage 65.5%; every surviving unsafe
  block names its INV contract inline (e.g. INV-ARCH-*, INV-FS-*,
  INV-SCHED-* families) — the audited file header carries the
  subsystem's contract list.
- **Nothing traded away**: the consolidation moved code, it did not
  weaken checks — volatile/bounds discipline stays inside the
  audited blocks; the typed primitives (`safety::ptr`, `MmioRegion`,
  `UserPtr`, uaccess edges) keep their INV contracts (§2.0), now as
  the safe API layer ON TOP of the audited collections.
- **Six fixes banked with the line**: x86 `reboot(POWER_OFF)` real
  power-off (ACPI S5); sc69-sc73 leak-count triple fix (HZ
  calibration / verdict adjudication / boundary zeroing); riscv64
  trap call-chain capture (25.9% of samples carry kernel frames);
  apic.rs consolidation-damage repair (8f9d6f359); riscv64 heap to
  the LAYOUT-8 window end 0x82200000 (918a0571e, window widened
  28→32 MB at 7375290e2); 1000 Hz sampling ready (carrier zeroed).
- **Gates**: triple-arch build rc=0 (x86_64 KVM, riscv64, aarch64).
  [docs lane, 2026-11-27]

## Unsafe per-statement narrowing round (2026-11-28): every unsafe region compiler-proven necessary

The collection round's block-granular unsafe was narrowed to
per-statement granularity, and safe functions were repatriated from the
arch floor file to their home subsystem files.

- **What landed**: per-statement narrowing of the audited unsafe files,
  guided by compiler E0133 errors — a statement stays inside `unsafe`
  only if the compiler requires it, so every region is a
  compiler-verified necessity (zero behavior change; block boundaries
  have no codegen effect); 73 safe functions returned from
  `arch/unsafe.rs` to their home subsystem files.
- **Structure**: unsafe exists only in the 18 audited per-subsystem
  `unsafe.rs` files plus `tests/`; every other file (~401) carries
  file-level `#![forbid(unsafe_code)]`; the arch floor file
  (`arch/unsafe.rs`) holds 2,181 unsafe lines of its 25,343.
- **Numbers**: dual-series meter on `kernel/src` 397,552 physical
  lines (tests/ excluded) — block series 1,329 blocks / 3,661 lines
  (0.92%), `unsafe fn`/`unsafe impl` series 165 items / 275 lines
  (0.07%), total **3,936 lines = 0.99%** (reference origin/main
  11cc4e2bb). Campaign arc: 22,881 lines = 5.76% post-collection
  (2026-11-27) → 3,936 = 0.99% (2026-11-28).
- **Nothing traded away**: the narrowing moved statements across block
  boundaries, it did not weaken checks — every INV contract stays with
  its region, and the audited-file header still carries the
  subsystem's contract list.
- **Gates**: triple-arch build rc=0; in-kernel suite 1,597/1,597;
  unsafe gate rc=0. [docs lane, 2026-11-28]

## TCP send-buffer bound round (2026-11-28): unbounded kernel-memory growth from a userspace write loop eliminated (bw_tcp bigalloc)

Bug-class closure: a stream-socket writer that outran the wire could
grow a kernel-side buffer until the heap refused — kernel memory
consumption driven purely by a userspace loop's speed.

- **What landed**: the TCP send buffer now carries an SO_SNDBUF
  high-water bound (`TcpSocket.sndbuf_m`, default 212992 = Linux
  `net.core.wmem_default`; SO_SNDBUF mirrors over it via
  `tcp_set_sndbuf`). `send_reliable` accepts only into free space;
  a full buffer maps to EAGAIN and blocking writers park in
  `socket_wait_round(Send)` until ACKs drain space (predicate:
  `tcp_send_ready` = buffer below the cap — the reference's
  `sk_stream_writable` shape). `socket_send_flush` no longer surfaces
  buffer-full EAGAIN as a short write on a blocking socket.
- **The bug it closes**: lmbench bw_tcp's server loop
  (`while (write(...) == m)`) queued 64 KiB per write at CPU speed
  while the peer's 64 KiB receive window throttled only the drain —
  the unbounded `send_buffer` reached 268 MB, the VecDeque doubling
  requested 512 MiB (`size=0x20000000`) from the 128 MiB kernel heap,
  and the deterministic `bigalloc: FAILED` signature killed the
  transfer on every boot (2 boots + 4 retries recorded on
  36e91a197). Evidence chain: frame walk at the FAILED arm
  symbolized to `TcpSocket::send_reliable` via
  `RawVecInner::finish_grow`; per-MiB marker trace of
  `send_buffer.len()` climbing to the 256 MB doubling edge; post-fix
  boots show zero bigalloc prints with the backpressure loop pacing
  full 64 KiB writes (1-9 wait rounds per write).
- **Reference shape**: this restores Linux's own semantics
  (`sk_stream_wait_memory` / `wmem_default`) — not a divergence.
- **Nothing traded away**: the receive side stays window-bounded
  (in-order queue ≤ advertised window + in-flight; OOO queue already
  rcv_wnd-capped), the per-call 256 KiB chunk cap stays, and every
  growth on the send path remains try_reserve'd before the lock
  (R35 discipline).
- **Gates**: triple-arch build rc=0; in-kernel suite 1793/1793
  (riscv64, private rootfs); unsafe gate rc=0. [bigalloc lane,
  2026-11-28]

## TCP loss-recovery round (2026-11-29): NewReno recovery retransmit completes the bw_tcp unblock

With the send buffer bounded, bw_tcp's transfer phase ran for the first
time and exposed the next pre-existing defect: after any loopback
segment loss, recovery crawled at ONE segment per RTO (~1 s) — a
128 KiB window took over a minute to drain and the benchmp calibration
never finished. Sampler evidence (per-second per-slot state): retransmit
queue decaying 1460 bytes per second with cwnd pinned at 2 MSS while
in-flight held ~10 unacked segments.

- **What landed** (kernel/src/net/tcp.rs):
  1. Fast-recovery retransmit walker — each dup-ACK during
     `FastRecovery` re-sends the NEXT unacked segment via a strictly
     advancing `TcpCongestion.recovery_cursor` (one segment at most once
     per episode: one-in-one-out, the review-finding-3 amplification
     stays fixed); partial ACKs re-send the current front. This is the
     standard NewReno recovery retransmit the dup-ACK path lacked —
     dup-ACKs used to only inflate cwnd while holes waited for the RTO.
  2. RTO rescue burst — `retransmit_timer_expired` re-sends the WHOLE
     unacked queue (capped at 64 descriptors, front's bounded-retry
     close semantics unchanged) instead of only the front. After an RTO,
     cwnd=1 MSS makes usable_window 0, so nothing NEW can go out; with
     front-only resends, a multi-segment loss recovered one segment per
     second. The batch gets one bounded FALLIBLE capacity raise
     (try_reserve — R35 discipline: OOM is a clean deferral to the next
     RTO/ACK, never a panic under the lock) paid only on retransmit
     ticks that actually have a queue.
- **Measured effect** (same rig, snapshot of the permanent lmbench
  image, -m 2G -smp 2 KVM): bw_tcp now completes lmbench's benchmp
  calibration and produces a bandwidth number — the row was
  deterministic-no-number since the metric was first recorded (2 boots +
  4 retries on 36e91a197 plus every earlier attempt). Readings:
  4.72 MB/s under heavy host load (6-7 foreign QEMUs, ~2% burst loss on
  the loopback path), 189.81 MB/s in a quieter window; lat_tcp 9.75 µs
  under load ~6 vs the 8.04 µs official quiet-rig row (historical band
  8.04-10.35 µs) — no fast-path regression evidence.
- **Known open (NOT this lane)**: under host load the loopback path
  still drops ~1 segment per full-window burst (post-recovery samples:
  ooo≈44 per episode), and the scheduler's GRQ-strand family (documented
  P0 on unmodified trees) wedged 2 of 6 bw_tcp boots. Both are
  load-coupled pre-existing behaviors, recorded honestly.
- **Gates**: triple-arch build rc=0; in-kernel suite 1792/1792
  (riscv64, private rootfs, rc=0); unsafe gate rc=0. [bigalloc lane,
  2026-11-29]

## NMI hard-lockup watchdog round (2026-12-01): the one observer IF cannot stop, with the NMI-context unsafe surface in the arch floor (nmi-watch lane, debug-alignment GAP 1+2)

- **Safety property landed**: a CPU spinning with IRQs off — the class
  every same-CPU observer (tick, softlockup check, cond_resched) is
  blind on, and where the REMOTE-BT IRQ_WORK IPI always timed out — is
  now interrupted by a non-maskable interrupt and its live register
  image + kernel chain printed from NMI context. The vector-2 entry
  (stub_nmi) runs its handler on the INTERRUPTED stack (no IST), so a
  nested NMI pushes below the outer frames: the reference's
  asm_exc_nmi iret-cookie machinery is not needed, and no NMI path can
  clobber a live frame. NMI context takes NO locks, allocates NOTHING,
  and never touches the printk ring — the splat goes through the
  lockless raw console and the audited diagnostic edges.
- **Unsafe confinement**: exactly two new unsafe-carrying items, both
  in the arch floor with INV notes — INV-ARCH-TRAP-77 (the
  `x86_nmi_entry` no_mangle thunk + the raw frame-pointer adoption:
  the frame is the stub's own pushed PtRegs, machine-lifetime for the
  handler body) and INV-ARCH-IPI-25 (the full-PtRegs REMOTE-BT capture
  slots: static-mut written by the owning CPU, published under the
  BT_DONE Release/Acquire pair the atomic slots already used). The
  detector body (debug/hardlockup.rs) is #![forbid(unsafe_code)] and
  reads only through forensics_edges. gate_unsafe_mainline rc=0.
- **Bug-class elimination**: "wedge with zero evidence" — the OH boot
  wedge (CPU spinning IF=0, every instrument TIMEOUT or observer-blind)
  is now named: the acceptance drill prints
  `BUG: hard lockup - CPU#1 stuck for 15s!` with EFLAGS 0x46 (IF=0),
  RIP inside the spinning function, full GPR rows, and the
  interrupted-context chain, rate-limited once per episode
  (run/nmi-drill.log). The soft-lockup report gained the same register
  parity wherever the stuck CPU still services any interrupt
  (run/nmi-softdrill.log: REMOTE-BT succeeds and prints the captured
  full PtRegs + symbolized chain naming the spin site).
- **Honest gaps recorded**: riscv64/aarch64 have no architectural NMI —
  the detector is x86_64-only, nmi_watchdog reads 0 there, and the gap
  is documented in design-divergences.md D-36 (no silent fake). The
  cross-NMI source also cannot see a machine-wide simultaneous wedge or
  a single-CPU machine (no local PMU) — D-35's Known cost.
- **Performance**: the steady-state overhead is one NMI per CPU per
  watchdog_thresh/2 (0.2/s per target at the default threshold), a
  handler body of ~a dozen relaxed atomic accesses, and N sender
  threads sleeping 1.8 s with a per-target CAS rate gate. The sender's
  sleep is census-shaped (1.8 s < the 2 s strand threshold) so the
  wakewatch baseline does not move. Detector default follows the
  reference default (on); nmi_watchdog=0 / the sysctl disarm it for
  A/B. No tier-band boot evidence was taken this round (the drill
  boots are wedge boots); the standing gates carry the regression
  burden via the suite and the next scheduled Tier-1 boot.
- **Gates**: PLATFORM=x86_64 make build rc=0 (debug+default);
  riscv64 default build rc=0; PLATFORM=aarch64 make build rc=0; make
  test green on the private rootfs; scripts/gate_unsafe_mainline.py
  rc=0. [nmi-watch lane, 2026-12-01]

## Layout-contract round (2026-12-02): the repr(Rust) field-reorder
## hazard audited tree-wide — one live root cause, two latent biased
## casts, and the offset-based recoveries verified immune

A bug CLASS eliminated (user directive after the fsfuzz fleet caught
F3): code that recovers a container pointer from an embedded-field
pointer silently assumes the field sits at offset 0; the default
repr(Rust) reorders fields, so the assumption is a coin flip that any
field addition can flip — with zero compile-time signal.

- **Live root cause (F3, convicted)**: EpollWakeNode's `list` field was
  NOT at offset 0 in the shipped binary (convicted by a compile-time
  offset_of! assert failing the build on the first attempt). Every
  list_entry container_of in the epoll wake-shard protocol operated on
  biased pointers: unlinks wrote the wrong allocation's fields, walks
  read garbage links — the 0x0100000000000014 neighbor fault in
  epoll_wake_unregister_all under fsfuzz (2 panics per 4-minute
  window; 0 after the repr(C) fix). Fix: repr(C) on both intrusive
  containers (EpollWakeNode, EpollEntry) + permanent compile-time
  offset pins (326a3495d).
- **Latent (fixed same round)**: the riscv64 and aarch64
  smp_call_function drains recovered CallSingleData with an offset-0
  cast while `list` is the struct's THIRD field — working today only
  because repr(Rust) happens to place `list` first; a field addition
  would have broken every cross-CPU call with no signal. Both drains
  converted to the computed-offset recovery (offset_of! + sub) the x86
  drain already used (f0611d0f3).
- **Audited immune (offset-based recovery — reorder-safe by
  construction, `offset_of!` reflects the actual layout)**:
  sched::task_of_rt_list / task_of_node / node_key (GRQ timeline),
  Task::from_sibling_node (process tree), the tasklet drain
  (TaskletStruct), ListHead::entry via OffsetHelper (offset_of! macro),
  the x86_64 CSD drain.
- **Audited not-applicable**: jbd2's i_list / t_inode_list (declared,
  never recovered); transmute sites (safety_cast size-asserted
  same-type round-trips, usize/fn-pointer round-trips — no layout
  order involved); SysV IPC / signal-frame UAPI structs (repr(C) with
  field-by-field population); no unions in the tree.
- **The guard is structural now**: any future container_of site must
  either use the offset_of!-arithmetic idiom or carry repr(C) with a
  compile-time offset pin; the two epoll pins demonstrate the pattern
  and fail the build on reorder.

## Dual-slot identity elimination round (2026-12-02): the P0 silent-child-hang structure removed — one identity storage per CPU (dualslot-elim lane, debug-alignment GAP 4)

- **Bug-class elimination**: the x86_64 CPU identity lived in TWO
  storages (the arch slot `PER_CPU[cpu].current_task` + the sched slot
  `PerCpuState.current`) whose writer families had to be kept paired by
  discipline — an unpaired heal writer desynced them and the CPU ran
  the idle loop under a dead worker's identity (the P0
  silent-child-hang family; resume-hunt convicted it and PAIRED all
  writers). This round removes the structure: the arch slot storage is
  retired (reserved padding at the asm-pinned offset 0x18 — trap.S
  hardcodes PC_MAGIC_HI=0x34/PC_TSS_RSP0=0x08/PC_SYSCALL_SCRATCH=0x10,
  none of which move), the raw setters are DELETED from the API
  surface, the arch accessors are derived reads of the ONE slot
  (INV-SCE-11 rewritten in sched/unsafe.rs), and every sanctioned
  writer is the scheduler's own (pick publish, abort republish, heal
  writers, boot/bring-up idle publishes). The desync class is
  unrepresentable: there is no second storage whose writer could be
  forgotten. Full consumer map + design: design-divergences.md D-38.
- **Safety property landed**: identity consumers (fdtable/pid/ppid/
  exec charging — the EBADF/hang faces) and scheduler bookkeeping now
  observe the same storage, so a heal takes effect on every consumer
  at the moment it lands; the R55/R65/R56d tp-vs-slot guards are
  compile-time inert on x86_64 (tp == prev by construction) and stay
  live on the tp-register arches where tp is a genuinely independent
  hardware truth.
- **Probe hardening (same change)**: the CURRENT-LIE syscall-entry
  probe survives as the identity-vs-rsp0-stack-owner check (two
  storages, different writers: the pick path vs x86_update_rsp0) and
  gained a torn-read guard — a preempted probe used to report the very
  context switch that interrupted it (measured: 9 firings across 8
  baseline boots, all of that artifact class plus one real transient;
  0 artifact firings after the guard).
- **Same-rig A/B evidence** (wedge workload lat_syscall write, the
  sink-write/fork family that produced the 4/6 CURRENT-LIE boots
  pre-fix): baseline 96dbf9936 N=8 — CURRENT-LIE 5/8 boots, KERNPANIC
  1/8 (pfault), ROFLAGS 1/8, hangs 0/8. dualslot-elim N=12 —
  CURRENT-LIE 1/12 (one real slot-vs-rsp0 transient of the
  pick-published-never-switched residual class, present on baseline
  too (camp-base/boot5) and healed in-boot; ZERO arch-vs-sched desyncs
  — structurally dead), KERNPANIC 0/12, hangs 0/12, ROFLAGS 2/12 (the
  childhang lane's known open slots-Box aliasing face — fingerprint
  identical: the runner's pfd[0] File with flags 0x800 and a CORRECT
  immediate recheck, i.e. not an identity desync; baseline 1/8 shows
  the same face), LMBENCH-TIMEOUT 2/12 (bench inner budget overrun
  with full completion; baseline 0/8 — within the boot-to-boot noise
  the resume-hunt campaign's own logs show on mainline), and all
  resume-hunt instruments clean: RESUME-DELIVERY-LOST 0,
  PENDING-RESUME-STUCK 0, stuck ti_resume_arm words 0, BENCHWATCH
  exec-charging healthy (dexec ~0.97 s/s for the running worker).
  Logs: run/camp-mine/, run/camp-base/.
- **Four debug-acceptance drills re-run green on the final tree** (each
  consumes identity paths): hardlockup (NMI splat names the IF=0 hog),
  softlockup (BUG soft lockup + REMOTE-BT), grq (GRQ-CRIME-SCENE +
  holder naming), dlspin ABBA (DEADLOCK names
  holder=1 task=309(dlspin-holder)) — run/drill-*.log.
- **Performance (same-rig A/B, perf-gate tiers 1+2, KVM, DEBUG
  profile, OH quiet boot 780 s + pbench battery, run back-to-back on
  the same host)**: the identity read swaps one GS-relative atomic
  load for one direct load of a pinned-.bss field (same cost class);
  the switch chain LOST one store (the mid-switch arch-slot write) and
  the abort path lost one. Measured (run/perf-gate.log mine vs
  run/perf-gate-base.log baseline@96dbf9936..origin/main): p1_null
  0.982 vs 1.042 µs, p1_clock 1.052 vs 1.112 µs, p2_ctxsw 415.99 vs
  422.91 µs, p6_append 483.7 vs 473.6 µs, p6_mkdrmdir 753.8 vs 738.8
  µs, p6_unlink 93.4 vs 89.7 µs, p6_write_fsync 7783 vs 7045 µs —
  parity within noise on every row, no regression. The FAIL-vs-anchor
  rows (p1/p2/p6 vs the SP-7 re-bank anchors) fail IDENTICALLY on
  baseline — the anchors predate the current mainline+pbench pairing
  (the gate's own rerun-once note; a same-rig A/B is the honest
  comparator until the pending Tier-1 re-bank lands). Tier-1 census:
  TERM-DESCHED 4 vs 5, WAKE-REFUSED 7 vs 32 — both below the stale
  8/32 bands; the REFUSED counter's documented boot-luck swing on
  UNMODIFIED mainline spans 32..162 (perf-gate-baseline.md 2026-11-19
  re-anchor note), so 7-vs-32 is inside that swing and in the benign
  direction (fewer benign double-wake refusals); tick-dump parse rows
  fail identically on both (the documented serial-garble parse
  breakage).
- **Merged-tree confirmation** (origin/main merged at ed88cac6e,
  10 upstream commits): triple-arch builds rc=0; make test 1911/1911
  on the private rootfs (run/make-test-merged.log); wedge campaign
  N=6 — 0 CURRENT-LIE, 0 panics, 0 hangs (run/camp-merged/); the two
  W-EBADF faces seen (1 ROFLAGS + 1 LOOKUP) carry the identical
  slots-Box aliasing fingerprint (runner pfd[0] fid, correct recheck).
- **Gates**: PLATFORM=x86_64 make build rc=0; riscv64 build rc=0;
  PLATFORM=aarch64 make build rc=0; make test 1910/1910 pre-merge and
  1911/1911 merged on the private rootfs (run/make-test-final.log,
  run/make-test-merged.log); scripts/gate_unsafe_mainline.py rc=0;
  the four debug-acceptance drills green (pre-merge x4, dlspin+grq
  re-run green on the merged tree).
  [dualslot-elim lane, 2026-12-02]

## Idle-stack round (2026-12-02): the first memory-corruption-class
## bug produced by safe code — taxonomy amended

The §2.1 taxonomy held that every memory-corruption-class bug lived in
audited `unsafe` and none in safe code. This round breaks that claim
and the taxonomy is amended rather than the bug reclassified.

- **Bug**: the idle tasks ran on the static 64 KB `AP_BOOT_STACKS[cpu]`
  while every other task had a 128 KB heap stack. A kernel thread
  spawn reached in idle context (the periodic task dump's lazy censusd
  creation) called `Task::new_task_at`, whose body built the 15 KB
  `Task` by value twice on the caller's stack (0x7e78 bytes of frame in
  the DEBUG profile); 37 KB deep already, the frame grew through the
  slot floor into the neighbouring cpu's slot and zeroed its idle
  frames. The victim ret'd to 0 on its next switch to idle
  ("Attempted to kill the idle task", rip=0, 8 boots, CPU and depth
  varying per boot).
- **Conviction**: a hardware write watchpoint on each boot-stack slot's
  top word (`hbpwatch`, the `register_wide_hw_breakpoint` shape) caught
  the writer: `cpu=2 pid=0`, `rip=memcpy+0x23`,
  `new_task_at ← alloc_task_slot ← kernel_thread_create`, `rsp` already
  0x1288 bytes below the writer's own slot floor.
- **Why safe code produced it**: no `unsafe` in the producer path. A
  stack overflow is memory corruption of a neighbour; the type system
  proves the *writes* in-bounds of the object being written (the stack
  temporary) and says nothing about which stack the frame lives on or
  how big that stack is. Safe Rust bounds frames, not stacks.
- **Fix, reference shape**: (1) idle tasks continue on their own
  kernel stacks — `initial_stack = idle->thread.sp`, `fork_idle()` an
  ordinary `copy_process`; (2) constructors place into the slot and
  write through the placed reference — the `dup_task_struct` shape,
  one by-value temporary instead of two; (3) `kernel_thread_create`
  carries the `might_sleep` check and censusd is created at
  `debug::init` in process context.
- **Verification**: two DEBUG boots of the Ubuntu 24.04 image ran past
  the deterministic panic point (~497 KB of serial) to 1.29 MB with 0
  idle-jump panics, 0 watchpoint hits, 0 `MIGHT-SLEEP-ATOMIC` splats;
  the task dump shows every idle task on a `0xffff8880…` stack.
- **Honest residue**: one 15 KB by-value temporary per task creation
  remains in unoptimized builds (the safe struct-literal constructor
  cannot write in place at opt-level 0 without the field ladder that
  had the drift history); the reference has none. Kernel thread
  creation still runs on the caller's stack instead of a kthreadd's.

## Self-heal removal round + entry discipline (2026-12-03/04)

Round on branch rcu-tree (merged into main through 293c468d2): the
scheduler/allocator/timer self-heal machinery that the reference has no
counterpart for was deleted, the invariants moved to their use sites as
BUG conditions, and the x86_64 NMI entry bug that produced the 12-03
write-through family was fixed by porting the reference entry mechanics.

Deleted mechanisms (each with its commit on rcu-tree):
- scheduler: periodic orphan-rescan/relink, orphan watch, pending-resume
  probe + watchdog, GrqPendingReport channel, timed-sleep rescue path
  callers, pick-lie repair paths reachable from the wakeup path;
- small_alloc: magazine-depth heal (alloc/free now BUG on the impossible
  state instead of draining the magazine);
- HPET: read-failure heal (heal_report/LAST_GOOD/backward clamp;
  validated paired reads, BUG on mismatch);
- kprobes: repair_sweep (a disabled entry steps passthrough instead of
  being repaired);
- process exit: release_task with children still linked is a BUG with
  per-child state dump (the reference has no check here - children are
  re-parented in exit_notify/forget_original_parent before release).

Bug fixes found while the hiding places were removed:
- riscv64 intermittent BUG: the trap entry left sscratch stale after the
  first entry, so the next user->kernel entry read a kernel address as
  the task pointer (2298cc53f, d559004c9); the irq-exit preemption path
  called schedule() on its first invocation in a context that had never
  fully entered (1251a6d19).
- a take-path misjudgment introduced by this round itself (release qword
  read as an ownership mark) was caught by the OH boot in 85s and fixed
  (4bb815195): the audit fired because the condition existed, not because
  the audit was wrong.

x86_64 entry discipline (2b1cc7404, 293c468d2):
- NMI entry ported from the reference asm_exc_nmi: IST stack (TSS IST2),
  first_nmi/repeat_nmi nesting machinery, paranoid_entry/exit (both the
  FSGSBASE and the rdmsr forms), user-origin frame on the task stack,
  ARCH_SET_GS >= TASK_SIZE -> -EPERM. Before this commit the vector-2
  stub trusted CS and then read %gs for a magic check - an NMI landing
  in the pre-swapgs window faulted on the user base and the recursion
  wrote through 385MB of memory (the root cause behind the "double
  allocation" / "RCU grace period" / "epoll sleep" families).
- Evidence: x86 release build rc=0; x86 suite all green (2062/2062
  baseline, this tree: all passed); OH boots with the NMI watchdog ON:
  5 boots, zero panics, zero double faults (pre-fix trees crashed within
  minutes on the same image, P1 24s / c12 64s); riscv64 suite x10
  2214/2214 (tip prefix 0c8e30b44, the two later commits touch
  x86-only modules); aarch64 suite 1990/1993 with the 3 pre-existing
  bpf: kprobe failures; riscv64+aarch64 builds rc=0 at the tip.

Honest gaps:
- the performance gate (syscost census / pbench / IF=0) was NOT run for
  this round; the deleted paths were all cold diagnostics, the entry
  changes are off the syscall hot path, but the gate has not produced
  numbers - report stands as not-run;
- #DB/#MC still lack their reference IST stacks (only the paranoid GS
  handling is ported); tracked with the stack-infrastructure lane;
- the %gs magic authenticity check in the ordinary entry paths
  (TRAP_STUB/stub_spurious/syscall_entry) is still present; the
  reference has no such self-heal - removal is a separate, separately
  verified commit;
- the NMI IST stack is a plain 16KB .bss array (reference: 8KB in
  cpu_entry_area with guard pages); protection belongs to the
  stack-infrastructure lane.

## Stack-size alignment round (2026-12-05): the task stack at the reference THREAD_SIZE

The task kernel stack went from 128 KiB to the reference THREAD_SIZE
(16 KiB; `Kernel.toml` `kernel_stack_size`), the IST exception stacks
from 16 KiB to the reference EXCEPTION_STKSZ (8 KiB x 4), and every
chain that overflowed the new size was fixed at the source. The earlier
80 KiB / 128 KiB values had only hidden the hogs; the user directive of
2026-12-04 makes a frame that does not fit a defect, never a reason to
grow the stack.

Frames removed from task paths (release build, frame bytes before ->
after):
- `alloc_task_slot` 14,912 -> 64: `Task` (14,848 bytes) was returned by
  value and copied through the caller's frame; it is now written field
  by field at its final address (`Task::init_at`, the field list shared
  with the struct literal by a macro so a missing field cannot compile);
- `do_execve` 16,384-class -> 1,088: the ELF image was read through a
  16 KiB stack chunk; it is read straight into the heap buffer;
- `fill_page_cache_batch` 12,072 -> 328, `ext4_dio_read_batched`
  10,520 -> 600, `sync_dirty_blocks_batched` 6,920 -> 312,
  `ext4_flush_dirty_inode` 9,864 -> 968: batch bookkeeping arrays
  (`[IoCompletion; 128]`, `WriteBatch`'s 32 inline slots) moved to the
  heap;
- `send_signal_from_user_tkill` 24,840 -> under 1 KiB: the
  abort-reason dump with its `[(u64, u64, usize); 1024]` table was
  inlined into `tkill` even with the event unarmed;
- `sys_mount` 9,032 -> 872 and twenty other syscall sites: `[u8;
  PATH_MAX]` path buffers replaced by `syscall::file::path_buf()`;
  argv/envp staging (8 KiB x 2), clone3, openat2, inotify, key
  descriptions, coredump and swap (4 KiB each) likewise;
- the epoll nesting check took a 4 KiB member array per recursion level
  (six levels): the array is reserved outside the lock and filled
  inside it.

Two memory-corruption bugs the smaller stack exposed:
- the vmap stack release freed separately allocated frames as one buddy
  block (`free_stack`: `free_pages(first_frame_pa, log2(pages))` over a
  body built one `alloc_page` per page). Every stack release handed the
  buddy frames that belonged to other owners - 31 per release at 128 KiB
  stacks, 3 at 16 KiB - live page tables among them, and leaked the
  stack's own. Observed before the fix: `RAW-FREE-OF-LIVE-TABLE`; three
  CPUs in #DF at once with `cr2 == rsp-8` on valid stack addresses (one
  PTE page of the stack arena gone); `SEED-ALLOC-BAD-POP ... refcount=1`
  followed by "#PF RSVD-bit set in paging structures". Released frame
  by frame now, the way the reference's `vfree` does.
- `sys_brk` held an irq-saving spinlock (`brk_lock`) across the sleeping
  mm-surgery rwsem; a contended writer parked inside the section and
  resumed on another CPU: "spinlock released by non-holder:
  HOLDER-MIGRATED". The rwsem is the whole-call serialization (the
  reference's mmap_lock role); the spinlock is gone.

Guard: `scripts/gate_stack_frames.py` reads the release kernel's
disassembly, measures every function's stack reservation (8 bytes per
push plus every `sub $imm,%rsp`), and fails on a function at or above
1 KiB that is not in `scripts/stack_frames_baseline.txt` or whose frame
grew. Static; no boot needed.

Evidence (x86_64 release, KVM, SMP4, OH image):
- 16 KiB stack without the hog fixes: the boot overflowed at its second
  exec. With them: exec 16 services, pid 540+, zero stack overflow in
  every boot since (11 boots counted in this round).
- after the release-shape fix: 7 consecutive boots with no page-table
  ledger report, no #DF, no stack overflow; the boot reaches
  render_service and its first DRM ioctl in 2-4 s of guest time
  (earlier boots needed most of 130 s to reach a corrupted pid 540+).
- remaining frames at or above 2.5 KiB in the release build, not on the
  boot path: `ext4_file_write_src` 5,176; `timer_softirq_handler` 4,328;
  `do_clone` 3,208; `handle_debug` 3,000; `capture_frame` 2,928;
  `do_execve_elf` 2,824; `handle_mm_fault` 2,696; the standard
  library's stable-sort driver 4,152 at each of its instantiations.

Adopted in the same round: the dev profile now compiles optimized
(`[profile.dev]` opt-level 2 — the reference builds everything -O2; its
debug kernels are -O2 + debug info). At opt-level 0 the dev kernel could
not run the 16 KiB stack at all (95 functions at 4 KiB or more, the
syscall dispatch frame alone 21,656 bytes); at opt-level 2 the dev
frames sit at the release class (task-path max 4,856 vs release 5,176),
every profile runs the same 16 KiB stack, and the suite exercises the
configuration the release kernel runs. The earlier A/B (the 108th
experiment) already showed the optimized dev profile boots better:
4/4 OH ladders, median 21.82 s, vs 1/4 for opt-level 0. Costs, on the
record: gdb debugging pays optimized codegen (variables optimized out,
stepping jumps), and the perf-gate bands need re-measuring at the next
gate run (stated as not-run this round).

Honest gaps:
- riscv64 and aarch64 task stacks have no guard page: an overflow
  there is silent.
- the OH boot on the 16 KiB kernel still stops around pid 600 after the
  two fixes above, by two remaining causes under investigation: a
  return address of the stack-reaper thread found written into the
  HPET timekeeper's static page (the kernel BUGs on the pair mismatch),
  and an exit of the virtual machine with no further serial output.
- suites at commit time: riscv64 unit suite green (all passed, failed 0,
  the real opt2 rebuild); the x86 suite needs a longer wrapper budget on
  the 16 KiB kernel (900 s timed out mid-suite with every group up to
  its stop point passing; rerunning with 1800 s), aarch64 rerun queued
  behind it; both verdicts report when they land.
- the performance gate (syscost census / pbench / IF=0) was NOT run for
  this round: report stands as not-run. Adopting the optimized dev
  profile shifts every band; re-measure and re-bank at the next gate
  run.

## Two-owner containment round (2026-12-05): the allocator stops
## handing out live frames (P0-U4 PCP refusal + P0-U6 pop refusals)

Three safety properties landed in one round, all of the same shape —
a frame/block that is provably not free never circulates again:

- P0-U4 (page_alloc::free_pages): the PCP order-0 fast path refused
  raw frees of live-stamped page-table frames. Before the guard the
  fastest free path bypassed the zone-side RAW-FREE-OF-LIVE-TABLE
  watchpoint entirely (every mm-teardown free is order 0), so a live
  table frame re-entered circulation with its ledger bit stale — the
  PTLEDGER DOUBLE-ALLOC engine behind the x86_64 Ubuntu crash-loop.
  Refusal = report (capped) + deep capture + poison + leak.
- P0-U6 pop side (mm/zone.rs): a popped block carrying a live
  refcount is refused at all three handout points (alloc_from_order,
  the order-0 bulk drain, the shatter source). The old detectors
  printed and handed the frame out anyway — the handout WAS the
  two-owner collision. Now: taint + capped report + leak; the
  allocation falls through to the next higher order instead of
  failing while good blocks sit above the refused one.
- P0-U6 free side (mm/zone.rs): frees carrying refcount > 1 are
  refused (MULTIREF_FREE_COUNT + taint, silent under the zone lock).
  refcount == 1 frees stay exempt — multiple legitimate caller
  disciplines (page-table frames, compaction, vmap stacks) arrive at
  exactly 1 by design; the put-first unification to the reference's
  __free_pages decrement semantics is the recorded open root work.

Verification: SMP2 KVM Ubuntu 24.04 boot with all three guards armed
— zero PTLEDGER lines, zero refusal lines, zero taints, systemd
services stage reached (nss-lookup.target); riscv64 unit suite green
on the same tree. The guards' cost: two atomic loads per pop on the
bulk/shatter/alloc paths (the descriptor read the detectors already
did), no new locks, no new allocation.

Known open boot-stage failure, NOT from this round: the vmap-stack
reaper #DF on the 16 KiB task stacks (landed 4b2c253c9 the same
morning) — the reference-shaped call_rcu delay fix is under
verification in its own line; the boots above stop at the same stage
with or without this round's guards.

## Primitive INV index (literal ids — machine-greppable)

Every id below is spelled literally for the unsafe_gate artifact
verifier (compressed "X-1/2/3" prose elsewhere in this file does not
match a literal grep). One line per id; the owning module's header
comment carries the full contract text.

- INV-CBYTES-1 (byte image) — safety/bytes.rs: a `T: Copy` value's byte image is exactly its object representation.
- INV-CBYTES-2 (bounds/alignment) — safety/bytes.rs: sub-object accessors re-derive offsets from the same `T`, checked in-bounds and aligned.
- INV-CBYTES-3 (liveness) — safety/bytes.rs: every accessor takes a reference, so the underlying value is live for the call.
- INV-RING-1 (capacity) — safety/ring.rs: N is a power of two; the mask derives from N, an index can never leave the array.
- INV-RING-2 (SPSC with a CAS consumer) — safety/ring.rs: one producer (the IRQ handler) advances tail; consumers CAS head; put never blocks.
- INV-RING-3 (static liveness) — safety/ring.rs: the ring is a machine-lifetime static of MaybeUninit<T: Copy> cells; volatile cross-hart slot access.
- INV-RING-4 (peek/depth) — safety/ring.rs: depth_hint is a Relaxed hint; the CAS in get is the sole authority.
- INV-WINDOW-1 (bounds) — safety/frame.rs: the KernelStackWindow covers only the stack's own backing pages.
- INV-WINDOW-2 (alignment) — safety/frame.rs: word reads require aligned addresses inside the window.
- INV-WINDOW-3 (stale memory) — safety/frame.rs: reads are volatile — the bytes may be stale or concurrently written task stack.
- INV-FOR-1 (stale adoption) — dfx/forensics_edges.rs: task came from a diagnostic slot; read-only view of a possibly-freed task, pid stable for the struct's lifetime.
- INV-FOR-2 (raw word) — dfx/forensics_edges.rs: addr names memory the producer believes mapped; single volatile read of mapped-or-guarded memory.
- INV-FOR-3 (location key) — dfx/forensics_edges.rs: key was stored from a real event; the value is a rodata-backed Location.

## Atomic-context discipline round (2026-12-05): the softirq spin in
## the task-free path removed, the sweep method established

The corruptor hunt's strike forensics (rcu_softirq GPFs on the
tasklet vector) led to an atomic-context audit of every operation
reachable from softirq/callback context. First violation found and
fixed:

- free_kernel_stack runs on the exit path AND from
  delayed_put_task_struct (the RCU softirq). Its stale-TSS.rsp0
  resolution spun up to 3 jiffies; from the softirq that starves the
  whole vec=9 delivery (SOFTIRQ-STUCK) and every grace period riding
  on it. From atomic context the recycle question is now answered
  WITHOUT waiting: one check, still-stale → withhold (leak beats
  spin, the budget arm's own contract). The bounded wait remains
  legal for task-context callers. (b7de9efac)
- Verified in the same pass: do_exit drops mm/fdtable/signal/fs
  BEFORE the rcu deferral, so the field drops in the rcu callback
  are no-ops on the normal flow (the reference's put_task_struct
  discipline — resources go in the exit path, the callback frees
  storage).
- Arena stacks already defer to the reaper kthread (process context)
  with the discipline documented at the defer site.

Sweep method (the standing audit): enumerate atomic contexts (hardirq
handlers, timer softirq callbacks, tasklet/vec-9 handlers, call_rcu
callbacks), walk each call graph, and flag: bounded spin waits
(get_jiffies + loop), lock acquisitions against interrupted holders,
free cascades into VFS/task locks. Phase 1 results: io_completion
wait_deliveries callers are both task context (legal); the virtio
timeout sweep is task context (legal); the remaining work unit is
the timer-callback table and the full call_rcu callback enumeration.

## Atomic-context sweep, phase 2 (2026-12-05): the timer delivery path
## and the allocator audited clean

Continuing the sweep method from the previous entry:

- The timer wheel's delivery path (deliver_fired, softirq context,
  SoftirqCtx-token gated): the action dispatch is wake / signal /
  timerfd-notify only; delivery runs OUTSIDE the timer locks (R12-3,
  the in-lock wake_up_process TIMERS→GRQ nesting already removed);
  the signal path's allocations route through the small_alloc
  allocator, whose class locks are ALL lock_irqsave (six call sites,
  no plain lock() on any softirq-reachable path) — softirq-safe.
- The call_rcu callback inventory audited: delayed_put_task_struct
  (the spin fix above; the field drops are no-ops by exit-path
  construction), kstack_rcu_release (lock_irqsave + reaper wake,
  release in the reaper's process context), wakeme_after_rcu
  (completion store + wake — the reference shape).
- io_completion wait_deliveries and the virtio timeout sweep: both
  callers are task context (legal).

Standing remainder: the hardirq driver handlers (the virtio
completion paths — historically audited, bug-dense), the net softirq
family, and the per-face verification runs (the leakhunt boots name
the preempt_disable leak site; the strike boots keep feeding the
show_regs capture).

## Atomic-context sweep, phase 3 (2026-12-05): the softirq vector
## table audited end to end

All eight softirq vectors' handlers walked:

- Hi/Tasklet: the tasklet machinery + the rcu core (the free_kernel_stack
  spin here was the one violation, fixed; the rcu_do_batch list
  discipline is reference-shaped; the callback inventory audited).
- Timer (net/tcp_timer): one lock, irqsave; no allocations, no frees.
- NetRx (ethernet_poll): arp_pending_gc takes ARP_PENDING under
  lock_irqsave and frees OUTSIDE the lock; the poll loops are
  budgeted per source with the re-arm pattern (NetRx re-raise from
  softirq wakes ksoftirqd instead of extending the window).
- Block (block_bh): virtqueue and MMIO-pending locks all irqsave.
- Hrtimer: the wheel sweep → deliver_fired (audited in phase 2).
- Sched/IrqPoll: default None (no registrants).
- The virtio completion paths — the historically bug-dense area —
  are THREADED interrupts (irqthread kthread, the reference's
  irq_thread_fn shape): the hardirq marks pending and wakes; the
  service runs in process context. No hardirq-context completion
  work exists.

Remaining sweep item: the RT-2X hardirq timer fast path (what the
tick delivers directly in hardirq vs what defers to the wheel
softirq) — the one delivery channel not yet walked.

## Atomic-context sweep, phase 4 (2026-12-05): the RT-2X hardirq
## timer fast path — the last delivery channel — audited clean

expire_hres_inline (the hrtimer_interrupt shape: precise-sleep wakes
delivered at the TOP of the timer IRQ) collects under
TIMER_TABLE.lock_irqsave and delivers outside the locks via the same
deliver_fired audited in phase 2 — wake_up_process (atomic-context
ttwu, the reference's hrtimer wake shape), send_signal (allocations
through the irqsave-safe allocator; signal locks irqsave), timerfd
notify. It uses its own per-CPU token row (the nanosleep-loss fix:
hardirq and softirq passes never share the in-flight buffer). No
sleeping, no spinning, no frees.

Sweep complete across every delivery channel: the hardirq tick fast
path, all eight softirq vectors, the threaded IRQ kthreads, and the
call_rcu callbacks. One violation found and fixed (the
free_kernel_stack softirq spin); everything else verified clean by
the same method.

## The APIC error vector landed (2026-12-05): the ESR self-report
## works and fired on its first boot

The reference facility gap is closed: LVT ERR armed on every cpu
(xAPIC 0x370 / x2APIC 0x83F → vector 0xE6), the handler is the
reference's sysvec_error_interrupt shape (ESR tickle per the 3AP
erratum, read, the 8-reason decode, rate-capped print). It fired on
its FIRST boot: "APIC error on CPU1: 14 : Send accept error :
Redirectable IPI" — 27+ reports, starting at the smp bringup moment
(cpu1 online) and repeating: cpu1's sends are hitting a destination
that does not accept. Attribution open (PV-IPI path / bringup latch
residue / a destination that died): the report channel now exists —
every accepted-vs-refused IPI event is visible on the console, and
the INIT-face hypothesis (IPIs aimed at a cpu parked in
INIT/SIPI-wait) is directly testable: refused sends ARE the face's
witness.

## First live catch (2026-12-05, same boot): an early-boot send
## refusal, witnessed by the ESR as it happened

The verification boot stalled EARLY (7.5 KB, pre-mount) with the ESR
channel firing: cpu1's error latch = Send accept error (bit 2) +
Redirectable IPI (bit 4), 27 reports at the cap — while cpu0 sat in
smp_call_function (+0xc8: the send/wait path) and cpu1 in the IPI arm
body. The witness works: an IPI send was refused by its destination
cpu at a live moment, exactly the class the INIT-face hypothesis
predicted (a target cpu not accepting delivery), and the ESR names
it on the console at the moment it happens. Attribution (which send
site, which target, and whether the target was in an INIT/SIPI-wait
window at that instant) is the next capture round — the standing
instruments (show_regs full frame on faults, the ESR channel, the
leakhunt flag) are all in place.

## Per-CPU access atomicity round (2026-12-06): the current task and the
## preempt count of the executing CPU are read with one instruction (x86_64)

**Bug.** On x86_64 an access to a per-CPU array took two instructions:
`mov %gs:0` to read the CPU number, then a load or store into the static
array indexed by that value. In preemptible context (interrupts enabled,
preempt count zero) an interrupt between the two instructions could
schedule the task out, and with the global run queue it mostly came back
on another CPU: 37592 of 55520 switch-ins in one traced boot (67.7%) were
on a different CPU than the switch-out. The second instruction then used
the old CPU's index on the new CPU and read or wrote the old CPU's slot.

**Where it lived.** The CPU-number read is one audited `asm!`; the indexed
access that follows is ordinary safe code. Safe Rust bounds the index
against the array; it says nothing about which CPU the index belonged
to. This is the second memory-corruption-class bug produced by safe code
(the first is the idle-stack round above), and it is recorded as such.

**Observed as** (Ubuntu 24.04 x86_64 boots; every boot with the scheduler
tracepoints armed panicked within 7-50 s):

- a task acting as another task: udev-worker 381 resumed on cpu3 holding
  cpu1's index and took gdm3, running on cpu1, as itself — it wrote its
  own sleep state onto gdm3;
- an epoll waiter spinning for minutes because each wait round acted on
  whichever task ran on the other CPU;
- `SCHEDULE-ATOMIC pc=0x0 in_softirq=false in_irq=false`: the check that
  raised it read a nonzero preempt count and the panic's own arguments
  read zero — two CPUs' words in one expression;
- `preempt_count_repair()` zeroing another CPU's live count, which makes
  that CPU preemptable inside its own spinlock sections.

**Direct evidence.** A breakpoint on the slot load, conditioned on
"index just loaded != 3 × the executing CPU", stopped on vcpu7 for
(udev-worker) 396 with rax=12 (CPU 4's index): PER_CPU[4].current was
(udev-worker) 391 and PER_CPU[7].current was 396. The trace rings of the
same boot: `8580907600 ns cpu4 sched_switch (udev-worker)[396] ==>
(udev-worker)[391] st=0x0` (preempted on cpu4) and `8580941200 ns cpu7
sched_switch gdm3[526] ==> (udev-worker)[396]` (running on cpu7). The
first instruction executed on cpu4, the second on cpu7.

**Fix, reference shape.** The reference reaches both words with one
instruction (`this_cpu_read_stable(pcpu_hot.current_task)`,
`raw_cpu_read_4` / `raw_cpu_add_4` on `pcpu_hot.preempt_count`).

- INV-ARCH-SMP-27 (`arch/unsafe.rs`, `arch_floor::x86_64::smp`): the
  scheduler's per-CPU slot (`PerCpuState { current, idle, stop }`) lives
  in the per-CPU area the GS base points at (`PerCpu::sched`, +0x48), and
  the executing CPU reads its `current` with one `mov %gs:0x48` load. It
  is still the single storage of INV-SCE-11: other CPUs and the bring-up
  path index the same storage by CPU number (`per_cpu_slot(cpu)`).
- INV-ARCH-SMP-28 (same module): the preempt count lives at `PerCpu`
  +0x18; the executing CPU reads, adds and stores it with single `%gs:`
  instructions; the underflow guard keeps the reference's DEBUG_PREEMPT
  behaviour (read, refuse and report when val > count, else one
  `lock addl`).
- Checked in the disassembly: `sched::current()` is one `mov %gs:0x48`
  load followed by the idle filter (5924 inlined sites in one build); the
  `schedule()` entry check is one `mov %gs:0x18`.

Commits: 5eef0a134 (trace: the `sched_enqueue` / `sched_dequeue` events
the evidence was read from), 0a4edb48d (current task), 62fd124da (preempt
count).

**Verification.** Builds rc=0 on riscv64, x86_64 and aarch64. Suites:
x86_64 2091/2091, riscv64 2278/2278, zero panics in either. Ubuntu 24.04
x86_64 (8 CPUs, KVM) reaches `graphical.target` with zero panics on
every boot of the fixed source — 4 boots. Two had the scheduler
tracepoints armed on the command line and a manual gdm restart: 24
minutes, and 31 minutes on a tree that additionally carried an
unmerged tmpfs mount-option change from another lane. Two used the
plain command line and were watched for 20 minutes each (target reached
about 2.5 minutes after boot). Before the fix, with the tracepoints
armed, every boot panicked within 7-50 s.

**Honest residue.**

1. 106 other per-CPU arrays are still addressed by a CPU number that was
   read in a separate instruction (trace ring reserve/commit, the RCU
   per-CPU state, the softirq pending words, timers, the allocator's
   per-CPU caches, `CURRENT_PT_REGS`). Each is correct only where the
   caller already runs with preemption or interrupts disabled. They are
   to be audited one at a time, in the order of what they corrupt when
   read on the wrong CPU.
2. riscv64 and aarch64 keep the index-addressed preempt count (two steps
   through `tp` -> `ti_cpu`) and need the same treatment.
3. The `asm!` blocks carry no `nomem` option on purpose: the value
   changes with every context switch and the compiler must treat each
   read as a memory read. The performance effect of that choice is
   measured in the gate run of this round (scheduling is a guarded
   domain); until that run is recorded here it is an open item.

## The per-CPU access atomicity round, part 2 — every other per-CPU array (percpu-audit, 2026-12-06)

Part 1 fixed `current` and the preempt count (INV-ARCH-SMP-27/28).
Part 2 covers the rest of the family with an AGGREGATED interface —
`kernel/src/percpu/` (INV-PCPU-1..4, docs/architecture/percpu.md) —
instead of per-site locking: the scoped CPU pin (`percpu::pin()` /
`pin_irqsave()`, the reference's local_lock / get_cpu as a guard) and
single-instruction `CpuWord` tokens (the reference's this_cpu_*).

**What was audited.** Full inventory regenerated from source: 106
static arrays shaped `[T; MAX_CPUS]` (plus the fixed-8/16 rows indexed
by CPU number) in 26 files; 265 `cpu_id()` call sites in 75 files;
every site classified by execution context (hardirq / softirq /
IRQs-off lock held / explicit preempt_disable / preemptible task
context) and by what a stale CPU number would corrupt (state
corruption vs unprotected race vs misattributed statistic).

**What was fixed** (all in the 9 commits of the percpu-audit branch):
- Form-2 words moved into the per-CPU area: NEED_RESCHED (+0x60),
  SOFTIRQ_PENDING (+0x64), RCU_DYNTICKS (+0x68) — one `%gs:`
  instruction per this-CPU access each, offsets `offset_of!`-asserted,
  the 0x80 stride intact (INV-PCPU-4).
- sched.rs: the `__schedule` slot read (the task-scheduling-as-another-
  task family) — pinned from entry, guard dropped at the GRQ acquire
  so no bracket spans the switch; pick publish via the pinned number;
  defer_exit_notify (the SIGCHLD-loss family); grq_held_here;
  terminal_release_grq_if_held; resched_cpu's IPI-skip test; the idle
  loop's still-idle recheck.
- softirq: SOFTIRQ_PENDING raise/snapshot via the form-2 word;
  __do_softirq books SOFTIRQ_OFFSET BEFORE its first CPU read (the
  recursion guard, window record and t0 stamp were all reachable
  pre-booking from ksoftirqd); the exit clears IN_PROGRESS and samples
  the pending mask before releasing the booking; wakeup_ksoftirqd
  pinned (the drain-nobody family); tasklet schedule edges pinned
  (the callback-never-runs family).
- rcu: RCU_DYNTICKS form-2 (rcu_is_watching from NMI needs no pin);
  ct_idle_enter/exit pin the NMI_NESTING row.
- arch IPI: x86 flush_tlb_others/_mm/tlb_remote_targets +
  smp_call_function; riscv64/aarch64 flush_tlb_others + their
  smp_call_function floors + the x86 timeout arm (the stale-TLB and
  wrong-target-callback classes).
- nohz: idle_enter/exit/rearm + the dependency self-tests.
- spinlock: the raw lock()/try_lock() winning CAS now disables
  preemption before reading the CPU number and keeps it through the
  CAS — the bracket IS the RT-plan R1 section (the HOLDER-MIGRATED
  producer closed).
- exec: the mm shootdown-mask record at the switch-bypass load site.

**Kept with cited verdicts** (gate allowlist, scripts/
percpu_gate.py): the tick/hardirq-side readers (HARDIRQ_OFFSET booked
before the C entry), the GRQ-held diagnostics, the irq-off allocator
windows (pcp.rs / small_alloc.rs — module-header contracts), the
trap-entry CURRENT_PT_REGS save/restore, and the STAT families
(syscost probes, tick accounting counters, hardlockup/softlockup and
perf census counters, trace-ring cpu label, printk/panic stamps) where
a stale CPU number only misattributes a statistic. Current gate state:
63 detected two-step-shape sites, all covered by 118 verdict rows;
`--baseline` proves the allowlist only shrinks.

**Verification.** Builds rc=0 on x86_64, riscv64, aarch64 (fresh
`rm build/.config` per arch, final tree). Suites on the final tree:
x86_64 2132/2132, riscv64 2319/2319 (2314 + the 5 new percpu_pins
tests), zero panics in either. Ubuntu 24.04 x86_64 KVM (-smp 8,
snapshot + file.locking=off): the fixed kernel reached
graphical.target with 0 KERNPANIC on two boots (plus one pre-fix-run
boot of the same tree earlier in the day, also 0 panics); the
baseline (origin/main 59d14090d) kernel reached graphical.target with
0 KERNPANIC on its comparison boot. Unit tests: pin identity/nesting/
count balance, irqsave restore, elem row indexing, the form-2
NEED_RESCHED round-trip, and the lost-update proof (4 kthreads x 4000
NON-atomic RMW through the pin, sum exact — exact only if the pin
excludes every other task for the whole read-modify-write).

**Performance (merge gate, scheduling + allocator + fs are guarded
domains).** pbench P1-P7 battery, med-of-2 per row, same host (load
avg 1.3-2.7), same rig (`--accel kvm`, q35, -smp 2, the pbench_boot
driver), fixed kernel vs origin/main 59d14090d kernel. Every row
within the ±20% band or improved: p1_null 0.050 -> 0.050 us,
p1_clock 0.070 -> 0.070, p2_ctxsw 0.160 -> 0.145 (-9.4%), p3b_fault_cow
0.616 -> 0.641 (+4.1%), p4_fork_exit 47.117 -> 47.283 (+0.4%),
p4_fork_exec 80.159 -> 80.876 (+0.9%), p5a_pipe 0.230 -> 0.230,
p5f_stream_dwait 0.331 -> 0.351 (+6.2%), p6_stat 0.271 -> 0.271,
p6_openclose 0.651 -> 0.656, p6_getdents 36.944 -> 36.192 (-2.0%),
p6_read_cached 0.947 -> 0.977 (+3.2%), p6_write_fsync 6350.258 ->
6271.627 (-1.2%), p6_append 0.736 -> 0.741, p6_mkdrmdir 63.487 ->
50.570 (-20.3%, improved — the band's "or improved" arm), p6_unlink
14.752 -> 14.838 (+0.6%), p7_sleep1ms 3.541 -> 3.564. The full run
logs are kept in the worktree's run/ (work/pbench-pb-{base,mine}{1,2}
serial logs). The net effect: the form-2 words REPLACE a two-step
access with one instruction on the machine's hottest flags, and the
pins add two `%gs` preempt-count ops only on the paths that previously
carried the unsound window.

**Observation, not attributed to this change**: transient
"hard lockup - CPU#N stuck for 0s (nmi-watchdog: 2 samples, ticks
frozen)" reports and one "tsc-clock ... escaping to HPET" line appear
on boots of BOTH kernels under a loaded host (5+ other sessions' QEMU
instances); the reports are 2-sample border cases whose RIPs sit in
wait loops (schedule/rcu_gp_wait/__switch_to/timer_arm_oneshot), and
the boots continue to graphical.target with zero panics. Rerun on a
quiet host before treating as a regression (the known-flaky rule).

**Leftovers (explicit, for the next lanes):**
1. riscv64/aarch64 still reach the preempt count through
   tp -> thread_info ti_cpu -> PREEMPT_WORDS[ti_cpu] (three steps;
   the ti_cpu load is stable per task, the array index is not — the
   count can split across CPUs exactly as the x86 count did before
   INV-ARCH-SMP-28). The fix is to move the count into task storage
   (an ti-relative field reached with one tp-relative load, the
   reference's pre-percpu thread_info preempt_count shape), which
   touches the Task layout the scribble machinery offsets into and
   the switch path's count discipline — its own lane, not rushed at
   the end of this one.
2. The STAT counter families stay on the gate allowlist (syscost
   probe rings, TICK_USER/KERN/IDLE, perf CTXSW/PFAULT/STASH,
   sched WW_*/SLOT_WRITER/PICK_GEN*/ENQ_REFUSAL/SCHED_CALLS/
   IDLE_SP_FLOOR/PREV, hardlockup/softlockup probes, procfs
   CPU_TIME, trace-ring cpu label, bpf IN_FIRE/KP_IN_FIRE reentry
   guards, printk/panic cpu stamps). Each is one row with its verdict
   in scripts/percpu_gate.py; the list may only shrink.
3. The trace ring's per-CPU reserve/commit keeps its STAT verdict
   (concurrent pushes are slot-exact via head.fetch_add; a stale cpu
   only mislabels the record's cpu field).

## Unreachable-statement round (2026-12-06): the writev(2) gather
## commit restored, nine days of silently dropped log records
## (irqstack lane)

**The defect (safe code, logic class).** `fs::file::gather_append_user`,
the helper that gathers one writev(2) vector into the single record a
datagram socket sends, never committed the length of its Vec. The
2026-11-27 removal of the function's `unsafe` block closed the
`if !copied_ok` arm one brace too late, which left the length commit
inside that arm behind its unconditional `return false`. The compiler
drops a statement behind a return without a diagnostic (the
`unreachable_code` lint covers only an expression after a `!`-typed
operand), so the commit disappeared from the binary.

**Consequence.** Every append left the gathered Vec empty; `sys_writev`
took its empty-vector exit and returned 0; nothing was sent. libhilog
writes each log record as one writev(header, tag, content) on a
connected datagram socket and treats a non-negative result as success,
so the OH guest lost every log line from 2026-11-27 on, with no error
anywhere.

**Evidence.**
- Guest probe on the OH image, kernel 44aeca85b: on one connected
  SOCK_DGRAM socket, `writev(iov[3])` returned 0 with errno 0 and
  `write("plain\n")` returned 6.
- One writev single-stepped in the running guest through the gdbstub
  (the kgdb stand-in): the three user copies landed at buffer offset 0,
  0 and 0, the Vec length word read 0 before and after, the function
  returned 0 in 2064 instructions.
- Host reproduction of the function as written (40 lines, two nightly
  compilers, 1.100.0 of 2026-08-20 and 1.101.0 of 2026-10-05): no
  store to the Vec length; with the corrected brace layout the store is
  emitted.
- System-wide syscall trace of the OH guest (0.3 s, uptime 467 s):
  zero unix-domain log sends; the hilogd reader thread parked in
  `recvfrom(…, 2, MSG_PEEK)` from boot on with its receive queue never
  allocated.

**The fix.** The commit is reachable again and the helper takes the
copy-in as a closure (`gather_append_with`), so the commit, the offset
of each append behind the earlier ones, and the nothing-appended fault
contract run in the kernel test context, which has no user mappings.
`gather_append_user` is a three-line wrapper over the user copy.

**Pinned by.** `kernel/src/tests/gather_append.rs` (14 asserts): first
append commits, three appends concatenate in order to one 18-byte
record, a failed append leaves the Vec unchanged, an append after a
fault lands at the committed length, a zero-length append adds nothing.

**Tree sweep for the class.** A lexical scan for a statement that
follows an unconditional return, continue or break in the same block
lists 33 sites under `kernel/src`; 1 was functional (this one), the
rest are deliberate `0 // unreachable` tails after `do_exit`, an
unconditional `return` inside a `#[cfg]` pair, and multi-line `panic!`
arguments.

**Honest gap.** The scan is a worktree script, not a gate: nothing in
`make verify` rejects a statement behind an unconditional return, and
the compiler stays silent about it. The review checklist carries the
rule (coding standards, section 2, item 13) until a gate is added.
## Lost-wake round (2026-12-06): a preemption never deactivates the interrupted task (the heap-exhaustion root cause)

Ubuntu 24.04 and OH boots died after minutes of `ALLOCTHROW heap
free=0K`. Every exiting task leaked its 14,848-byte Task (four pages;
forked children one more page for the child's signal structure), so the
heap tracked the process-churn rate (about 0.8 MB/s under the greeter's
restart storm).

**Root cause.** The freed-task counter froze because no RCU grace
period started again: `rcu_sched` sat in `gp_wait()` with
`RCU_GP_FLAG_INIT` set, its wait entry un-woken, and no wake coming.
`__schedule()` decided "is prev going to sleep" from `prev.state`
alone, and Rux had ONE schedule entry for both the voluntary and the
preemption case. The reference deactivates prev only for a voluntary
`schedule()`:

    prev_state = READ_ONCE(prev->__state);
    if (!(sched_mode & SM_MASK_PREEMPT) && prev_state)
            deactivate_task(rq, prev, DEQUEUE_SLEEP | DEQUEUE_NOCLOCK);

`prepare_to_wait()` writes the sleeping state and queues the wait entry
BEFORE the caller evaluates its condition; `rcu_gp_cleanup()` sets INIT
itself and loops straight into that wait. An interrupt held off by the
wait queue's irqsave section is delivered at that section's `sti`, so
the exposure is every interrupt that arrives while the section runs.
Its IRQ-exit preemption entered the scheduler, found a "sleeping" prev,
unlinked it — and the parked kthread's condition was already true, so
no later wake was ever addressed to it (a new request answers "already
requested" and skips `rcu_gp_kthread_wake()`).

**Direct evidence (gdbstub, no new probes).**
- Four boots under the same load (100 forks every 13 s) parked
  `rcu_sched`: kernel 59d14090d at 384 s, kernel 8f7263739 at 1127 s
  and 2077 s, with `gp_flags=1 gp_state=1`, 39,694 / 38,632 / 15,978
  callbacks queued and the freed-task counter frozen.
- In the parked `rcu_sched` the wait queue held one entry
  (`exclusive=1 woken=0`) and the saved interrupt frame's RIP was the
  first instruction after the `sti` of `prepare_to_wait`'s guard drop,
  with `gp_wait+0x99` (the call site of the condition closure) not yet
  executed.
- One `kill -TERM` to the interruptibly parked kthread resumed it: in
  15 s the queues drained from 41,432 callbacks to 98 and the freed-task
  counter went from 12,722 to 54,571 (41,849 Tasks released).

**Fix.** `schedule()` is two entries now — the voluntary one (same
semantics) and `schedule_preempt()` for `cond_resched()` and the IRQ-exit
preemption hooks on x86_64 and riscv64 — and `__schedule()` takes the
mode: a preemption never deactivates prev, so a waiter stays runnable
across its prepare-to-wait window and reaches its own condition check
(a condition that is false simply re-parks through the loop). A
stopped, traced, zombie or dead prev keeps the deactivating arm under
preemption too, so a stop or an exit is never turned back into a
runnable task.

**Verification.** `tests/wait_preempt.rs` pins the shape
deterministically: a kthread does `prepare_to_wait`, forces a
preemption, then checks an already-true condition, 200 times. Unfixed
tree: parked after 0 rounds, a manual `wake_up_one()` returned 1; fixed
tree: 200 rounds. x86_64 suite 2133 PASS / 0 FAIL. riscv64 suite 2320
PASS / 0 FAIL. aarch64 build rc=0. Stress, same rig and load as the
evidence above (100 forks every 13 s, gdbstub poll every 15 s): three
of three unfixed boots parked in the INIT wait (384 s, 1127 s, 2077 s);
four fixed boots never parked there — two ran clean to 1820 s (grace
periods advancing, queues empty, freed-task counter tracking the fork
count) and two stopped at 469 s and 1080 s in a DIFFERENT shape,
recorded as leftover 3.

**Leftovers.**
1. The "decided not to sleep" paths (about 60 sites, the R8-5 idiom)
   still call `dequeue_task(&*current)`, whose Normal-policy arm clears
   the single CFS running-task slot when it names the caller; the
   unlink-only `dequeue_if_enqueued()` is the matching helper (three
   sites already use it). Cosmetic for accounting, mechanical to convert.
2. `gp_wait()` waits interruptibly (the reference's
   `swait_event_idle_exclusive` is not interruptible); with Rux's
   hung-task detector having no TASK_IDLE state, the interruptible wait
   is the one that is not reported as a hang, so it stays.
3. CLOSED (the RCU round below) — the second park, not caused by this
   change and not fixed by it: a grace period in progress that only the kthread's
   forced-quiescent-state pass can finish (two boots: `qsmask=0x10`, one
   cpu still owing a quiescent state with its own `core_needs_qs=0`),
   and the kthread parked in the FQS timed wait with no wake timer
   armed. `gp_wait()` arms a wake timer from the 1024-slot pool at
   entry (`add_timer_wakeup` returns 0 when the pool is full and the
   wait silently becomes untimed) and re-arms it only after a wake, so a
   timer that fires before the park is lost the same way. Both make a
   bounded wait unbounded. Both are fixed: the predicate
   (af8429984) and the arm-after-sleep ordering with the pool-full
   fallback (91d4848b5).

## Stress-fleet round (2026-12-06): three bugs the exec, timer and socket-pair storms found

The stress fleet runs one QEMU x86_64 + KVM boot per class (`-smp 2 -m 2G`,
`init=/test/stress-ng/rsrun`, the class's command injected through
debugfs, the verdict read from the serial log: CLEAN / FAILRC / WEDGE /
TIMEOUT). Forty-six classes ran against `main` 25fa8d4f3; three kernel
bugs surfaced in the first ten rounds. Each is fixed at its source and
has a before/after count on the same rig.

**1. exec reached the new image's entry through the OLD page tables
(4b02fe42a).** The page-table root was switched first and the mm slot
later, with interrupts on and an `Arc::new` in between. `context_switch`
loads the root from `task->mm`, so a preemption in that gap re-loaded
the old root on the way back and the task finished exec on the old
tables. The other order is not safe either: swapping the slot first ran
the old Arc's drop before the root switch, and its teardown freed frames
this CPU was still translating through.

*Fix.* `Task::swap_address_space` installs the new mm and hands the
displaced Arc back; exec runs it and `exec_switch_address_space` inside
one irq-off section (the reference's `exec_mmap()`) and drops the old
Arc after the section.

*Evidence.* Exec storm (4 workers fork + exec /bin/true). Unfixed: 3
children dead at `_start` in 3950 execs of one boot, all
`USEGV comm='true' rip=0x4010bd cr2=0x0` - the entry address decoded
through the parent's image, whose bytes there are `00 00`. Fixed: 0 in
908,159 execs across 7 boots.

**2. The pending-signal queue lock was taken without irqs saved
(8fafbfcb4).** `SigQueue` was a plain `Spinlock<VecDeque<SigInfo>>`, and
the queue is also used from hardirq context: a high-resolution timer
that expires inside the clock interrupt (`timer::expire_hres_inline`)
delivers its SIGEV_SIGNAL there. A task holding the lock in
`SigPending::add` was interrupted by its own CPU's timer interrupt, the
handler re-entered `enqueue` and spun on the lock the interrupted code
still holds, at IF=0.

*Fix.* Every access takes `lock_irqsave` (the reference's siglock and
`it_lock` discipline). Enqueue grows the deque outside the section
(`SigQueue::lock_with_room`): the push at capacity reallocated under
the irqsave section, against the 115th discipline.

*Evidence.* Timer storm (4 workers arming interval timers, 60 s).
Unfixed: 8 boots = 2 CLEAN / 2 TIMEOUT / 4 WEDGE, every wedged boot
ending in `DEADLOCK: spinlock stuck ... locked=0x02` with the request
address in `<rux::signal::SigPending>::add +0x54`. Fixed: 8 of 8 CLEAN
on 25fa8d4f3 + the fix, and 8 of 8 CLEAN on 47a6735d7 + the three fixes.

**3. A blocking AF_UNIX stream send returned a prefix of the request
(01315c95e).** `unix_send`'s enqueue gate cut the payload to the
receiving queue's remaining room for blocking senders too. The
reference's `unix_stream_sendmsg()` queues whole skbs (sized by the send
buffer) and blocks for room until the whole request is queued; a partial
count is the non-blocking sender's answer only.

*Fix.* The prefix applies to the non-blocking path alone.

*Evidence.* Socket-pair storm (4 workers, 4 KB writes through
`socketpair(AF_UNIX, SOCK_STREAM)`). Unfixed: `RS-ERR short write
worker=N n=1072` in 8 of 8 boots. Fixed: none in 12 boots (6 on
25fa8d4f3 + the three fixes, 6 on 47a6735d7 + the three fixes).

**Verification** (the merged tree, 47a6735d7 + the three fixes). x86_64
suite 2155 PASS / 0 FAIL. riscv64 suite 2337 PASS / 0 FAIL. aarch64
build rc=0. The same kernel ran the targeted storms above and the
fleet's classes for two rounds.

**Leftovers.**
1. OPEN - the exec storm exhausts the kernel heap. On the merged tree
   3 of 4 boots refuse `fork` with `clone-gate: ENOMEM` after
   132,039-224,198 execs (the gate is 8 MiB of free heap). The heap
   census (`trace_event=memwatch`, read out with sysrq `m` every 4 s)
   shows what grows: 25,168 order-2 blocks (16 KiB - the Task), 25,161
   single pages (the forked child's signal structure) and 7,487
   order-4 blocks, i.e. tasks that exited and were not released. It is
   a backlog, not a straight leak: in one boot the heap went 495 MB
   (4 s) -> 57 MB (8 s) -> 826 MB (12 s) -> 966 MB, exhausted - the
   backlog is released in one batch when a grace period completes, and
   the storm fills the heap between two of them. After the exhaustion
   every counter stayed frozen for 60 s, and the log carries

       rcu: INFO: rcu_sched self-detected stall on CPU (jiffies since
       grace-period start 2103)
       rcu: cpu=1 gp_seq=0x65 this_cpu_gp_seq=0x65 core_needs_qs=0
       cpu_no_qs=0 dynticks=0xb04f000 preempt=0x10000 pid=0()

   twice more at 4207 and 6303 jiffies with the same `gp_seq`: one
   grace period (0x65) did not complete for 63 s while the printing
   CPU owed nothing - the other CPU did. CLOSED by the RCU round
   below (af8429984): the line is the predicate's signature - the cpu
   has the new grace-period number and `core_needs_qs=0`.
2. OPEN, probably closed by 161c24b62 - the writer/reader mutual wait
   (both ends asleep in `write` / `read` on one pipe or socket pair,
   only SIGKILL unwedged them; 2 of 8 boots before that fix). Its shape
   is the lost-wake round's: the reader's wake lands before the writer
   queues its wait entry, and a preemption parks the writer between
   `prepare_to_wait` and its condition check. On 47a6735d7 + the three
   fixes the socket-pair storm is 6 of 6 CLEAN; a multi-boot run of the
   dedicated detector is still owed.
3. Not diagnosed yet, deterministic FAILRC classes: px-brksegv-churn
   (`BRKSEQ-GROW-FAIL`), px-execaudit, px-gwp-churn, px-futex-lost,
   px-subreap-churn, px-unixstress, px-forkbench, px-oomchurn,
   px-vma-storm.

## RCU round (2026-12-07): the second park — the grace-period number predicate and the timed wait (the heap-exhaustion family, part 2)

The lost-wake round left one park open (its leftover 3), and the
stress fleet met the same shape (its leftover 1): with preemption no
longer parking `rcu_sched` in the INIT wait, four boots under the fork
load still stopped twice, at 469 s and 1080 s — a grace period in
progress that never ended, the freed-task counter frozen at 16,904 and
38,182 while the two clean boots of the same four reached 141,628 and
138,625 at the same uptime, and 43,623 / 43,607 callbacks queued
against a ceiling of 81 in the clean boots.

**Root cause 1 — `rcu_seq_new_gp()`.** The reference compares the
rounded-up old grace-period number with the new one as it is:

    ULONG_CMP_LT((old + RCU_SEQ_STATE_MASK) & ~RCU_SEQ_STATE_MASK, new)

The port compared `old & ~MASK` with `new & ~MASK`. A cpu that had
noted the completed value of grace period N (a multiple of four) and
then saw N+1 start (that value plus one) got the same number on both
sides: `__note_gp_changes()` skipped the start part, `core_needs_qs`
stayed clear, and from then on every quiescent-state report of that
cpu was refused. The stall lines of the two parked boots say exactly
that — the cpu HAS the new number and does not know it owes a report:

    rcu: cpu=4 gp_seq=0x1325 this_cpu_gp_seq=0x1325 core_needs_qs=0 cpu_no_qs=0 ...
    rcu: cpu=1 gp_seq=0x284d this_cpu_gp_seq=0x284d core_needs_qs=0 cpu_no_qs=0 ...

with `qsmask` reduced to that one cpu. The stress fleet's line is the
same shape (`gp_seq=0x65 this_cpu_gp_seq=0x65 core_needs_qs=0`).

**Root cause 2 — `gp_wait()`'s wake timer.** It was armed before the
sleeping state was written: once at entry and again after each wake,
both while the kthread was still running. A timer that fired in that
stretch (an already-due re-arm is collected by the next sweep on any
cpu) had its wake dropped as a state mismatch, nothing re-armed it, and
the bounded wait parked with no wake source. In the two parked boots
gdbstub found `rcu_sched` asleep with `gp_state=WAIT_FQS`,
`gp_activity` 22 jiffies after `gp_start`, `gp_flags=0`, and no timer
of its own in `/proc/timer_list`. A full wake-timer pool turned the
timed wait into an untimed one silently as well.

**Fix.**
- `rcu_seq_new_gp()` is the reference expression (af8429984).
- `gp_wait()` arms the wake timer inside the loop, after
  `prepare_to_wait()` has queued the entry — the `schedule_timeout()`
  ordering: a timer that fires at once still wakes the kthread, because
  it is already asleep as far as the wake path is concerned. A timer
  from an earlier round of the same wait is kept (the deadline is
  absolute). When the pool is full the wait is polled to the deadline
  (91d4848b5).

**Direct evidence.**
- Seven predicate rows on the numbers the kthread writes (in progress
  4k+1, completed 4k+4, next started 4k+5); "N completed -> N+1
  started" is the row the old form got wrong (7 PASS, 7 PASS).
- A grace period ends by reports again: in the suite `synchronize_rcu`
  49 -> 5 jiffies and `call_rcu` 18 -> 5 on x86_64, 200 -> 89 and
  180 -> 90 on riscv64 (main 47a6735d7 vs this tree). Before, the
  grace period ended only through the forced scan's timeouts.

**A test the fix exposed.** `tests/timer_wheel_drives.rs` compared the
pending-timer count across three snapshots taken with preemption
enabled. While a grace period could not end, the kthread's wake timer
neither came nor went during the suite; with grace periods ending again
it ran between two snapshots in 2 of 24 boots (the difference: one
entry, `wake_pid 312`, three jiffies out). The three reads are one
non-preemptible, interrupts-off window now (`pin_irqsave()`), verdicts
printed after it (fd04b8a50): 30 suite boots after, 30.

**Verification.** x86_64 suite 30 boots, 2162 PASS / 0 FAIL each; riscv64 suite 2349 PASS / 0 FAIL;
aarch64 build rc=0; x86_64 build rc=0.

**Leftovers.**
1. CLOSED — the stress re-run with this kernel (the x86_64 build of
   4646fcb6c): four Ubuntu 24.04 boots under the fork load (two loops
   per guest, 100 forks then 3 s each), gdbstub poll every 15 s, all
   four clean to 1800 s (13 -> 1808 s, 590 -> 1797 s, 588 -> 1794 s and
   586 -> 1792 s of uptime): freed-task counter 757 -> 114,032,
   25,442 -> 106,774, 23,984 -> 105,318 and 21,038 -> 102,330; callback
   backlog at most 57 / 49 / 57 / 57; the kthread's activity timestamp
   at most 277 / 206 / 134 / 193 jiffies behind, recovering every time.
   Before the fix two of four boots parked at 469 s and 1080 s with
   43,623 / 43,607 callbacks queued. Guest heap used stayed flat
   (101.6 MB at 1825 s in the first boot, 75.6 MB at 1837 s in the
   fourth).
2. CLOSED by the abandoned-chain round (2026-12-07, below) — found by
   this round's suite re-runs and not part of it, a
   test image was damaged by the suite's own file writes. One lineage of
   six suite boots on the musl test image, same kernel binary in all
   six: boots 4-6 printed 238 / 185 / 323 `VW-POLLSTALL` lines against
   0 / 15 / 47 before. For a synchronous write the device's used index
   stayed where it was while the submission ordinal advanced by one per
   retry (`used=76 walker=76 shadow=80 ... 97`, `unkicked=0`): chains
   published, the device consuming them only at a later retry. Each of
   the three boots then failed a synchronous inode-table-block write in
   the fs_io truncate path (`R108-FREE-SKIPPED ... map not durable`),
   and the image ended with three blocks holding content that is not
   theirs: block 1 (the group descriptors) the fs_io payload
   `(i*7+3)`, block 129 (the block bitmap) a group-descriptor block,
   block 2 a zeroed page. The next boot panicked at mount on the wild
   inode-table number (the sector multiplication in bio.rs; a release
   build reads a wild block instead). Kernel 47a6735d7 and this tree
   both panic on that image and both boot from an undamaged copy, so
   the image carries the damage and a kernel wrote it. The step from the
   stalled chain submissions to the misplaced blocks is that round's
   root cause.
   The image is kept at `rux-images/scratch/damaged-gdt-20261206.img`
   (outside every repository). Still open, carried as that round's
   leftover 3: the mount path's
   group-descriptor validation (the reference's
   `ext4_check_descriptors()`), which refuses such an image instead of
   reading through it.


## Stub-device readiness round (2026-12-06): /dev/bbox reported
## readable forever and hiview's event server spun
## (irqstack lane)

**The defect (safe code, ABI class).** `/dev/bbox`, `/dev/tun`,
`/dev/fuse`, `/dev/xpm`, `/dev/dec` and `/dev/sched_rtg_ctrl` are
node-only stubs: they exist so the image's boot path finds the node
(init's chmod) and nobody had seen a component read them. They were
registered with the `/dev/null` operations, whose poll mask is always
readable (a `/dev/null` read returns at once, so "ready" is true). The
reference driver of `/dev/bbox` (`hievent_poll` in
`drivers/staging/hievent/hievent_driver.c`) reports POLLIN only while
its event ring holds a record and never POLLOUT; an empty ring reports
0.

**Consequence.** hiview's event server (`event_server.cpp`,
`BBoxDevice`) opens `/dev/bbox` nonblocking, adds it to its epoll set
next to the two `hisysevent` sockets and reads only what poll reports.
Every epoll_wait returned the node, the read returned EOF, one
"the data length=0 is invalid" warning was logged and the next wait
returned at once. One thread of hiview ran 160k rounds a second for the
whole boot (one round every 6 µs in the trace sample), the three
hilogd server threads received the warnings at the same rate, and the
hilog buffer kept only the last few seconds of every type the warnings
went to: the early boot logs were unreadable, which sent two earlier
investigations down wrong paths.

**Evidence.**
- In-tree epoll tracepoints in the guest (`rux:epoll_wait_scan`,
  `rux:epoll_delivery`), 10 ms at uptime 517 s, kernel 95b011fb0:
  341 scans of epfd 36, each with 3 interests and 1 ready, each
  delivering fd 35 with events 0x1; `/proc/332/fd/35` resolves to
  `/dev/bbox`.
- Same guest, uptime 59 s: the `sysevent_source` thread's utime+stime
  read 11472 ticks, the hilogd server thread's 6176; uptime 141 s:
  `/proc/stat` summed 10.73 idle seconds over 4 CPUs.
- Guest probe on a socketpair's peer and on a regular file (to rule the
  unix and epoll layers out): `epoll_pwait` on a regular-file
  descriptor returns EINVAL; one datagram is delivered once.

**The fix.** The stubs get their own operations table (`STUBDEV_OPS`):
read EOF and write swallowed as before, poll 0. `/dev/null` keeps its
always-ready mask.

**After.** Same image, uptime 46 s: the `sysevent_source` thread read
83 ticks of CPU; uptime 92.9 s: `/proc/stat` summed 328.5 idle seconds
over 371.6. The hilog buffer starts at boot second 3 (SystemUI's first
line) instead of second 43 to 51.

**Pinned by.** `kernel/src/tests/stub_devices.rs` (31 asserts):
`/dev/null` polls readable and writable; each of the six stubs opens on
the stub table, polls 0 for POLLIN|POLLOUT and again 0 for POLLIN,
reads EOF and swallows a write.

**Honest gap.** The six nodes are still stubs. The reference device
queues kernel fault events and blocks a reader until one arrives; a
write must carry two iovecs (a check code, then the text). A stub read
returns EOF where the reference would wait, and a stub write accepts
what the reference would reject.

## Datagram peer-close round (2026-12-07): a closed datagram peer
## looked like end-of-file forever
## (irqstack lane)

**The defect (safe code, ABI class).** `unix_close` and `unix_shutdown`
set the peer's EOF latch for every socket kind, and `unix_send` answered
EPIPE toward a peer that was gone, whatever the sender's kind. The
reference changes the peer's shutdown state only for SOCK_STREAM and
SOCK_SEQPACKET (`unix_release_sock`, `unix_shutdown`). A datagram socket
has no connection for its peer to see the end of. Its peer learns of the
close from its next send: `unix_dgram_sendmsg` answers ECONNREFUSED for a
peer holding SOCK_DEAD, drops the link, and `unix_dgram_disconnected`
discards the datagrams the sender had not read; a further send without
an address is ENOTCONN. The same `unix_dgram_disconnected` runs when a
connect() moves a socket to another peer, and there a peer that is open
and was connected back to it is told with one ECONNRESET.

**Consequence.** After one end of a datagram pair (or of a connected
datagram pair) closed, the surviving end's read returned 0 and its poll
reported POLLIN on every call, for the rest of its life. A
level-triggered poller that treats a short read as "try again" spins on
it; one that treats 0 as end-of-file tears down a socket that is still
usable.

**Evidence.** Guest probe on the OH image (x86_64, KVM), one datagram
socketpair, one end closed. Before (kernel 95b011fb0): on the survivor
`epoll_wait(..., 0)` returned 1 and `read(64)` returned 0, again and
again. After (kernel a499821af plus this change), through the real
system calls:

- nothing queued, survivor nonblocking: `epoll_wait` 0 before and after
  the close (50 ms timeout); `read` -1 EAGAIN; `send` -1 ECONNREFUSED;
  the next `send` -1 ENOTCONN; `read` still EAGAIN;
- unread datagrams on the survivor: one reads normally after the close;
  the refused send discards the other: `read` -1 EAGAIN, `epoll_wait` 0;
- unread data on the closing side: the survivor reports no event, no
  error (`epoll_wait` 0, `read` EAGAIN);
- a blocking reader in a child process stays blocked: still blocked two
  seconds after the peer closed (ended by its alarm, signal 14);
- a client connected to a named datagram socket whose server closed:
  `epoll_wait` 0, `read` EAGAIN, `send` ECONNREFUSED;
- control, stream pair: `epoll_wait` reports IN and HUP, `read` returns
  0.

**The fix.** `unix_close` and `unix_shutdown` propagate EOF to the peer
for connection-mode sockets only. In `unix_send`, a socketpair datagram
socket whose peer closed or was freed gets the reference's dead-peer
branch (`dgram_link_broken`): link dropped, state closed, own queue
purged, ECONNREFUSED, and ENOTCONN afterwards. A datagram connect() to a
different peer runs `dgram_disconnected`, which also replaces a
socketpair link by the name.

**Pinned by.** `kernel/src/tests/unix_dgram_peer_close.rs` (69 asserts):
nothing queued on the closing side, object freed and object still
referenced (not readable, recv EAGAIN, no POLLIN/POLLERR/POLLHUP, still
POLLOUT, ECONNREFUSED, then ENOTCONN); unread data on the closing side
(no error for the survivor); unread datagrams on the survivor (still
readable, discarded by the refused send); a named socket's client and
server are not told of each other's close, a queued request stays
readable; SHUT_WR and SHUT_RDWR on a datagram socket leave the peer
alone; connect() to the same peer keeps the queue, to another peer
discards it, and a reconnecting socketpair end with unread data gets its
old peer one ECONNRESET and no EOF, with nothing unread no signal; stream
and seqpacket control rows (EOF and POLLHUP, ECONNRESET once with unread
data on the closing side, EPIPE on a further send).

**After.** Suite 2262/2262 on x86_64. Performance gate and the riscv64
and aarch64 regression boots were not run for this change. The per-send
hot path is unchanged for name-connected datagram sockets and for
connection-mode sockets; a socketpair datagram send pays one more atomic
load (the peer's closed_m).


## Abandoned-chain round (2026-12-07): a synchronous block request gave
## its DMA memory back while the device still held its chain

This is the RCU round's leftover 2: the step it could not establish,
from stalled chain submissions to misplaced blocks.

**The defect (DMA-memory ownership; two sites, both in the virtio-blk
driver's synchronous path).**
1. The late-completion drain of `read_block_once`, `write_block_once`
   and `flush_block_once` runs after the wait has given up. It took "the
   used index differs from its expected value" for "completed late". An
   index still behind the expected value satisfies that comparison too,
   and that is the normal state after a timeout with an earlier chain
   outstanding. The 64-byte header/response block went back to the
   per-CPU pool while the chain still named it, and the true-timeout leg
   (tombstone flagged, block leaked) was not taken.
2. `blkdev::Request` owns a private copy of the data (`blkdev_write`) or
   the landing area (`blkdev_read`). After the fifth retry the request
   failed with EIO and was dropped, which freed that buffer while up to
   five of its chains still named it.

**Consequence.** The retries of one request share one header block — each
failed attempt freed it and the next attempt took it back — and so do the
requests after it. The header's sector is rewritten while the stale
chains wait at the device, and each stale chain then writes the request's
data, or whatever the freed buffer holds by then, to the sector named at
that moment.

**Reproduction.** `scripts/test/virtio_blk_stall_repro.py`: the
unit-test kernel on a copy of the test image, behind a virtio-blk device
whose writes are throttled to 4096 B/s (the QEMU `throttle` block
driver). The synchronous writes outwait their budget; once the suite
reaches its verdict, the script checks the copy's superblock, group
descriptors, block bitmap and first inode-table block. The
block-by-block comparison below was made offline on the kept copies.

| kernel | boots damaged | what the copy holds afterwards |
| --- | --- | --- |
| main 47a6735d7 (suite build), neither fix | 5 of 5 | first boot: ten blocks with foreign content, six of them one data block whole (block 1675 of the image, a text file). Other four: superblock (block 0), group descriptors (1), block bitmap (129), inode-table block 222 and root directory block 643 replaced whole, all five holding one buffer's content (the 0xaa fill of freed memory in three boots, an inode-table block in one); one boot also block 2302 and two inode-table blocks zeroed |
| buffer kept, drain unfixed | 1 of 1 | blocks 0, 1, 131, 222, 643 one inode-table block's content; 129 and 130 zeroed |
| both fixed | 0 of 9 | nine or ten blocks change, by 1 to 107 bytes each: superblock, group descriptors, block bitmap, inode bitmap, inode-table blocks 131, 177, 212 and 222 to 224, directory block 643, data block 2302 |

The damaged and the intact boots meet the same stalls: 64
`VW-POLLSTALL` lines in each of the first three boots of either kind.
Four intact boots fail early the same way (2161 PASS / 4 FAIL); five run
the whole suite at about one write per second, one to five minutes
(2193 PASS / 2 FAIL in three, 2264 / 0 in two): 92 to 316
`VW-POLLSTALL` lines, 6 to 18 reports of the sleeping path's 10 s
deadline, and up to 55 chains waiting at the device.

**The fix.**
- The drain waits for the chain's own response byte (`queue::resp_done`,
  the test the wait itself uses). A chain that has not answered is a
  true timeout: the tombstone is flagged and the header block leaked, as
  R21-N2 already prescribed (15df8ae5b).
- The request function (`pci_virtio_handle_request`, the MMIO
  `handle_request`) reads a per-disk count of abandoned synchronous
  chains before and after the request; the count is bumped where the
  tombstone is flagged. A moved count marks the Request and its `Drop`
  implementation forgets the buffer. A request keeps its buffer whether
  it finally failed or a later retry succeeded — the abandoned chain is
  at the device either way. A concurrent abandonment on the same disk
  marks an unrelated request too: a leak, never an early free (8c0e0ca21).

**Cost.** One 4 KiB buffer and one 64-byte block leaked per abandoned
chain, and only per chain that already failed its I/O with EIO. On a
healthy boot the count does not move and nothing is kept.

**Pinned by.** `kernel/src/tests/blkdev_request.rs`: 64 dropped
one-block requests release their buffers when unmarked (+0 KiB of heap)
and keep them when marked (+256 KiB).

**Verification.** On main f2becef1b plus the two fixes (230615c88): x86_64
suite 3 boots, 2264 PASS / 0 FAIL each; riscv64 suite 2451 PASS / 0 FAIL;
aarch64 build rc=0; x86_64 build rc=0; the throttled boot 2 of 2 intact,
the suite passing in both (2264 / 0). The same two fixes on 8b4649569,
where the table was made: x86_64 suite 6 boots 2195 / 0, riscv64 suite
2382 / 0, both builds rc=0. The suite boots and the riscv64 suite use
the image read-write without a snapshot; after six suite boots and nine
throttled boots on the fixed kernel the suite's image still mounts and
its group descriptors still read 129 / 130 / 131.

**Leftovers.**
1. OPEN — the retry storm. A timed-out attempt publishes a duplicate
   chain, up to five per request. Under a device that drains slower than
   the attempts arrive the duplicates lengthen the device's own queue
   (55 chains in one boot above), and every retry is one more abandoned
   chain to leak a header block and a buffer for. A caller with
   preemption disabled polls to the 10 s deadline; a pid-0 context (the
   boot task, the idle task, the unit-test kernel) polls without one:
   5,000,000 laps only, well under a second under KVM (the comment sizes
   the budget for TCG), so a host I/O hiccup of that length is enough to
   start the storm there. The reference publishes one request and waits
   for its completion (`blk_execute_rq()`), with no retry. Direction: on
   a timeout keep waiting for the chain already published instead of
   publishing another.
2. OPEN — borrowed buffers, the same class. `WriteBatch::submit_ref`
   (buffer-head data of `sync_dirty_blocks_batched`, the direct-I/O
   staging of `ext4/file.rs`) and the pinned user pages of
   `GupWriteChains` go back to their owners when `IoCompletion::wait`
   returns at its 10 s deadline while the chains may still be in flight.
   The owners here are pages that normally stay allocated, so the
   exposure needs a page to be released while its chain is still at the
   device. The five slow boots reached the sleeping path's 10 s deadline
   and their images stayed intact; that shows no misplaced block, not
   that every borrowed page stayed allocated.
3. CLOSED (fa83a9166) — the mount runs the reference's
   `ext4_check_descriptors()` over the table as it is read, with the
   reference's messages, and fails with EUCLEAN. Booted on a copy of the
   2026-12-06 image, the kernel prints `ext4_check_descriptors: Block
   bitmap for group 0 not in group (block 17938377051875641859)!` and
   `ext4: group descriptors corrupted!` and goes on without the
   filesystem; the copy is byte-identical afterwards (before, the boot
   died in the inode table lookup's sector arithmetic). The same rules
   were run offline over every ext4 image of this host — the musl test
   images, Ubuntu 24.04 and the Ubuntu GUI image, the aarch64 rootfs,
   the LTP, lmbench, Geekbench and fsfuzz images, the seven OpenHarmony
   images: all pass, the damaged test image is refused. That run caught
   the port's first form, which advanced a group's first block by the
   group number under FLEX_BG too and would have refused every Ubuntu
   and OpenHarmony image at mount. `tests/ext4_group_desc.rs`: 30
   asserts, on the test image's geometry and the Ubuntu image's.
4. OPEN — why the device fell behind on 2026-12-06 is not established
   (host I/O latency or a lost kick).
5. Note — the suite's `make test` writes its rootfs image directly, with
   no snapshot. The throttled reproduction always boots a copy. One
   suite boot of this round met a slow host (222 `VW-POLLSTALL` lines)
   and the image stayed intact — after it and the three suite boots
   that followed, ten blocks changed, by 205 bytes at the most. The
   same boot showed the suite's verdict travelling over the serial
   console only: the console reported `UART TX stalled, dropped
   9574 bytes` at the last test, which is the suite's whole tail (9547
   bytes in a healthy boot, the verdict included), and the wrapper
   waited out its 600 s for want of a verdict. Nothing hung — 40 later
   boots of the same kernel on a file-backed serial port all reached
   the verdict in 4 to 10 s.

**Kept images** (outside every repository, `rux-images/scratch/`):
`damaged-gdt-20261206.img` (the natural occurrence),
`damaged-throttle-20261207.img` (the first throttled boot),
`stall-old-{1,2,3}.img.stall-repro-copy` and
`stall-{fix,final,reb}-*.img.stall-repro-copy` (the compared copies),
with their serial logs.

## Two uncommitted fixes landed (2026-12-07): the ext4 extent walk past the root, and the x86_64 ptrace register set and single step

An inventory of the lanes' uncommitted and unmerged work on 2026-12-07
found two finished fixes that had not reached main: one sat uncommitted
in a worktree with a release build, the other uncommitted with no
verifying run behind it. Both are landed here; what they closed follows.

### The ext4 extent walk past the root

**The defect (safe code, logic class).** `find_block_in_external_extent`
read one extent-tree block inside a block scope and returned a bare
`u64`: from a leaf, the physical block that maps the logical block;
from an index block, the child block to read next. The caller took
every non-zero answer for a child and read that block as a tree node,
so the walk was right only for an inode whose extent tree is its root.

**Consequence.** For every inode with a tree deeper than its root the
walk read a data block as a tree block, failed the magic check and
answered EIO. The file data path uses the second walker (`..._ex`,
whose recursion sits inside the index arm), so file reads were
served; the directory block mapping in `namei.rs` goes through
`ext4_ext_get_block` and did not work for a directory whose extent
tree is deeper than its root: unlink and rename failed in `/usr/bin`
and `/var/lib/dpkg/info` on the desktop image. The EIO read as a
damaged image.

**The fix.** One node's answer is a typed step — `ExtentNodeStep`:
`Mapped`, `Child` or `Hole` — produced by `extent_node_step`, which
checks the on-disk count fields against the block's entry capacity;
`walk_extent_blocks` follows the steps from the first block below the
root for at most `EXT4_MAX_EXTENT_DEPTH` levels. Each step pins one
block and releases it before the child is read; the old shape nested
one buffer per level.

**Pinned by.** `kernel/src/tests/ext4_extent_walk.rs` (22 asserts) on
synthetic tree blocks: index then leaf, two index levels, a walk that
starts at a leaf, a logical block below an index's first entry, an
unreadable block, an index cycle, forged headers (entries past
eh_max, eh_max past the block capacity), 1 KiB against 4 KiB capacity.

### The x86_64 ptrace register set and single step

**The defect (unsafe copies sized by the ABI; ABI siginfo).** The
register-set accessors took 256 bytes — the riscv64 `user_regs_struct`
— as the size of the trap frame's general-purpose part on every
architecture, and PEEKUSR / POKEUSR accepted offsets below 256. The
x86_64 frame is 21 words (168 bytes) and the set a tracer reads is
`struct user_regs_struct` (27 words). `PTRACE_SINGLESTEP` used the
software step of the architectures without a trap flag, displacing the
instruction at the tracee's rip with the EBREAK encoding. The SIGTRAP
of a trap-flag step carried `si_code = SI_KERNEL`, which is what an
int3 reports (`TRAP_TRACE` with `si_addr = rip` in the reference's
`send_sigtrap`). And the trap paths for SIGSEGV, SIGBUS, SIGFPE and
SIGILL ran the default action themselves for a traced task without a
handler.

**Consequence.** A tracer got stack bytes for the last five words of
the set and never saw fs_base or gs_base; PTRACE_SETREGS, SETREGSET and
POKEUSR at 216..255 stored up to 88 bytes past the frame into the
tracee's kernel stack, under the tracer's control (taxonomy row 35). A
step request overwrote the tracee's text and reported no stop. With the
right step stop in place, gdb 15 still took it for a software
breakpoint: it rewound the pc by one, wrote that back and resumed the
tracee one byte inside the instruction that had just run. A faulting
traced task died before its tracer saw a stop.

**Evidence.** LTP ptrace01-11 on the x86_64 LTP image (KVM): before,
ptrace06 hung and was killed; after, 64/64 pass. gdb 15 on the Ubuntu
24.04 image, `/bin/ls` under `starti`. Before the siginfo fix `si`
went 0x...540 -> 0x...542 (the first instruction is 3 bytes) -> +1 ->
the call target minus one -> no further movement. After: 0x...540 ->
0x...543 -> `_dl_start` -> +4 -> +5 -> +12 along instruction
boundaries; a breakpoint is planted, hit and stepped over; a register
write reads back; the inferior runs to a normal exit.

**The fix.** The set is built from the frame and the task's fs and gs
base and written back through a checked copy of the frame's size (a
foreign code or stack selector is refused, the direction flag is
cleared). PEEKUSR answers 0 for the rest of `struct user` and EIO past
its end. SINGLESTEP sets X86_EFLAGS_TF; CONT and DETACH clear a flag it
set. The step stop's siginfo is `TRAP_TRACE` with the rip. A traced
task's synchronous fault is queued and the trap path returns, so the
return to userspace takes the signal-delivery stop first
(`fault_signal_reports_to_tracer_first`).

**Pinned by.** No in-kernel unit test: the path needs a tracer and a
tracee. LTP ptrace01-11 and the gdb session above are the regression
check (ptrace04 is i386-only in LTP, ptrace07 needs NT_X86_XSTATE,
ptrace08-10 are CVE regressions outside ptrace and were broken before).

**After.** Merged tree: suite 2286/2286 on x86_64 and 2473/2473 on
riscv64, aarch64 build rc=0, the riscv64 boot regression clean. The
performance gate was not run for this round. The extent walk is a path
that answered EIO before, so it has no baseline. The ptrace and signal
changes sit on the ptrace request path and on the no-handler arm of the
fault traps; exec reads one atomic (the tracer pid) per exec.


## Tick-conversion overflow round (2026-12-07): every POSIX timer
## fired at once after half an hour of uptime

**The defect (safe code, arithmetic class).** `sys_timer_settime` turned
its target into ticks of the nominal 10 MHz clock with a 64-bit product,
`target_ns.saturating_mul(TIMER_CLOCK_FREQ_HZ)`, and `nanosleep_impl`
did the same with the sleep's length. The product saturates once the
nanosecond count passes `u64::MAX / 10_000_000` = 1,844,674,407,370:
from there every longer interval became 18,446,744,075 ticks, which is
1844.674 s. A kernel's own tests run in the first seconds after boot,
so nothing in the suite ever reached the point.

**Consequence.** On a system up longer than 1844.674 s:

- every relative POSIX timer (`timer_settime` without TIMER_ABSTIME)
  was armed in the past and fired at once;
- an absolute target beyond 1844.674 s after boot was pulled back to it
  and fired at once too, and `timer_gettime` reported the time left
  until that point — one number for every such target;
- a relative `nanosleep`, and an absolute `clock_nanosleep` past that
  point, ended after 1844.674 s whatever was asked.

`setitimer`, short `nanosleep`s, timerfd and the timer wheel were not
affected. coreutils `timeout` arms a POSIX timer, and glibc's
`timer_create` is the kernel's, so both were hit.

**Evidence** (Ubuntu 24.04 image, x86_64, KVM, 8 CPUs; "before" is main
fa83a9166, "after" is this change).

- Before, one boot, `timeout 2 sleep 1` once a minute: exit 0 at the 21
  checks from uptime 89.9 s to 1799.25 s, exit 124 at all 19 checks
  from 1884.68 s to 3422.65 s.
- Before, the same boot between uptime 1940 s and 2020 s: `timeout 5
  sleep 1` 0.001 to 0.003 s, exit 124, 4 of 4; `timeout 1 sleep 3`
  0.001 s, exit 124, 4 of 4 (1.0 s expected); a relative POSIX timer of
  0.5 s raised SIGALRM after 0.000 to 0.011 s, 4 of 4; `timer_gettime`
  on an absolute CLOCK_MONOTONIC timer answered 0.000 s left for
  targets 600, 1000, 2000 and 3600 s ahead. Controls in the same run:
  `sleep 1` 1.001 s, `setitimer` 0.500 s 4 of 4.
- Before, uptime 799.6 s (the point not yet reached): the absolute
  targets 3600 s and 2000 s ahead both reported 1045.61 s left, the
  time to 1844.674 s; 1000 s ahead reported 200.94 s.
- Before, uptime 2548.8 s: `clock_nanosleep(CLOCK_MONOTONIC, 1900 s)`
  was armed 1844.07 s ahead, an absolute target 1900 s ahead 1844.37 s
  ahead (`/proc/timer_list`).
- Before, another boot, 9.85 h up: `timeout 5 sleep 1` exited 124 after
  1 to 2 ms, 4 of 4; a relative POSIX timer of 0.5 s fired after 0 to
  11 ms on all 8 CPUs, 16 of 16.
- After, uptime 39.4 s: the absolute targets 3600, 2000 and 1000 s
  report 3560.58, 1960.58 and 960.58 s left. After, the same
  once-a-minute `timeout 2 sleep 1`: exit 0 at all 25 checks, uptime
  90.30 s to 2055.62 s, the last 3 of them past the point.

**Why it first looked like a clock fault.** The first reading blamed
the clock read (`read_time()` falls back to a cached value about 40
times a second on this host). Raw probes of the clock on all 8 CPUs
showed every value fresh, and the time left to the one deadline every
timer shared, 33625171 ms, matched the uptime to the second.

**The fix.** `timer::ns_to_ticks` and `timer::ns_to_ticks_ceil` form the
product in 128 bits. The quotient of a 64-bit nanosecond count by 100
fits in 64 bits, so there is nothing to clamp. `sys_timer_settime` and
`nanosleep_impl` call them.

**Pinned by.** `kernel/src/tests/time_units.rs` (19 asserts): the
ordinary values; the last count a 64-bit product holds
(1_844_674_407_370 ns) and the counts just past it; the hour and the
ten hours that used to collapse onto 1844.674 s; a hundred years; both
ends of the domain.

**Cost** (same host, same accel, an old-kernel and a fixed-kernel guest
up at the same time, two rounds each, min / p50 / p99 over the nominal
delay). `nanosleep` of 20 µs, 20000 calls: 38.6–42.8 / 50.2–52.6 /
82.5–85.5 µs before, 38.3 / 49.0 / 75.2 µs after. A 1 ms POSIX timer,
`timer_settime` to SIGALRM, 2000 rounds: 7.95–7.97 / 9.04 ms before
and after. `timer_settime` (absolute), `timer_gettime` and disarm,
5000 rounds: 1.1–1.5 µs before, 1.4 µs after. No measurable difference.

**After.** x86_64 suite 3 boots, 2335 PASS / 0 FAIL each (2316 before
this change); riscv64 suite 2522 / 0 (2503); riscv64 boot regression 6
of 6 checks, no panic; aarch64 build rc=0; x86_64 build rc=0. The
aarch64 build runs the aarch64 cross gcc for two assembly files; an
`apt-get install` on the host that day (19:06) removed the aarch64 and
the riscv64 cross gcc packages (a conflict with `gcc-multilib`), so
this build ran with the Linaro 7.5 cross compiler of the reference
tree's prebuilts on PATH. The riscv64 kernel build and suite need no
cross gcc.

**Leftovers.**
1. CLOSED — the same product the other way round: the lockup detectors'
   `now_ns()` multiplied the tick count by 1e9 in 64 bits and stopped at
   1844.674 s (part 2 below).
2. CLOSED — during the cost runs the fixed guest hit the park check's
   `NSLPARK-DEAD-TIMER` panic in a 20 µs `nanosleep` loop, just after
   uptime 2055 s. The same panic is in two console logs of 2026-12-06
   taken with kernels that do not contain this change, during `snapd`
   and service start; the panic site is the scheduler's, not touched
   here (own entry below).

## Tick-conversion overflow round, part 2 (2026-12-07): the lockup
## detectors' clocks stood still after half an hour of uptime

**The defect (safe code, arithmetic class).** The twin of the round
above, ticks to nanoseconds. `debug::softlockup::now_ns`,
`debug::hardlockup::now_ns` and `debug::hung_task::now_ns` turned the
tick count into nanoseconds with a 64-bit
`ticks.saturating_mul(1_000_000_000)`, which saturates once the tick
count passes `u64::MAX / 1_000_000_000` — 18,446,744,073 ticks,
1844.674 s at 10 MHz. From there every timestamp the three functions
returned was 1,844,674,407,370.

**Consequence.** From 1844.674 s after boot:

- the soft lockup detector's "now minus the CPU's last tick" was 0 for
  every CPU that had ticked since, so it could report no soft lockup;
- the hard lockup detector's "now minus the last tick progress" was 0
  and its NMI send throttle never expired again, so it neither sent
  nor reported;
- the hung task detector's "now minus the task's blocked-since" stopped
  growing;
- `softlockup::cpu_irq_frozen_ms`, which the scheduler reads on every
  boot, answered 0 for a CPU whose timer interrupts had frozen after
  that point, and a constant for one frozen before it.

The three detectors are compiled in and off by default
(`enable_debug_softlockup`, `enable_debug_hung_task`); the scheduler's
reading is live on every boot.

**Evidence.** Kernel fa83a9166 on the Ubuntu 24.04 image, 8 CPUs,
uptime 4346 s, read through the monitor with no probe:
`softlockup::TOUCH_TS[0..8]` and `IRQ_COUNT_SEEN_AT_NS[0..8]` all held
1,844,674,407,370; `hardlockup::PROGRESS_TS[0..8]` held values from
1,842,610,056,100 to 1,844,410,125,000, none later than the freeze.

**The fix.** `timer::ticks_to_ns` forms the product in 128 bits and
clamps to `u64::MAX` (584 years). The three `now_ns` call it. The swap
write latency census (`mm/swap.rs`) had the same 64-bit product on an
elapsed tick count and calls it too.

**Pinned by.** `kernel/src/tests/time_units.rs`,
`test_ticks_to_nanoseconds` (17 asserts): the last tick count a 64-bit
product holds and the count past it; an hour, ten hours and a hundred
years; a window from 1900 s to 2000 s of uptime; the clamp at the top
of the domain.

**After.** The final tree, same image and machine shape (8 CPUs, KVM),
read through the monitor at three points of one boot — uptime 2085 s,
2278 s and 2340 s:

| array | readings (s)                                  |
|-------|-----------------------------------------------|
| `softlockup::TOUCH_TS[0..8]` | 2121.6–2121.8, 2278.2–2278.6, 2340.0–2340.2 |
| `softlockup::IRQ_COUNT_SEEN_AT_NS[0..8]` | with `TOUCH_TS` |
| `hardlockup::PROGRESS_TS[0..8]` | 2116.6–2118.4, 2273.4–2275.2, 2338.2–2340.0 |

All past the old freeze point and moving. Rate: in a 61.58 s host
window `TOUCH_TS` advanced 61.62 s (mean over the 8 CPUs, spread
61.34–61.88). Agreement with the system clock: a `/proc/uptime` read
bracketed by two monitor reads gave 2278.60 s against `TOUCH_TS`
2278.58 s at the opening bracket. `PROGRESS_TS` is written in steps
(a reading is 0.1–3.2 s behind `TOUCH_TS`); the writer of that step was
not checked.

Unit tests: x86_64 suite 2361/2361, three runs; riscv64 suite
2539/2539 on the rerun (the first final-tree run stalled in the
wake-timer-state test group — leftover 3 of the next section).

## Park-check round (2026-12-07): the scheduler's check for a lost
## wake panicked on a wake that was on its way

**The defect (safe code, logic class: a detector that read one fact as
another).** `__schedule` refuses to let a timed sleeper park when the
one-shot wake timer it is armed with is no longer in the wheel. That
was taken for "the timer fired and its wake never reached this task"
(the NO-HEAL round of 2026-12-04 turned the old repair into this
panic). The sweep removes a due entry under the timer lock and wakes
the sleeper only after releasing it, so for a short time a fired timer
is out of the wheel and its wake in flight. The check could not tell
the two apart.

**Why only the benign case was left.** The shadow the check reads is
set by `nanosleep_impl` alone, and that function looks at its timer one
last time before it calls `schedule()` (the `pending()` gate, in since
2026-11-18) and re-arms whenever the entry is gone. So by the time the
scheduler looks, an entry that left the wheel was taken by a fire after
that last look — and the task has been marked INTERRUPTIBLE since
before that look, so the wake lands as after any other wake that races
a park (the state transition under the GRQ lock; the reference counts
on the same thing in `hrtimer_wakeup` against `__schedule`). A wake
that is refused while its target is still sleeping panics where it
happens (`W2-ENQ-REFUSED-SLEEPING` in `Task::wake_up_impl`).

**Consequence.** A kernel panic for a sleep that would have completed.
It needs the timer to fire inside the window between the sleeper's last
look and the scheduler's, so the sleeper has to be held up for the
length of its sleep in between — as when the host deschedules the
vCPU. Three boots in this host's console logs: two of 2026-12-06 with
kernels that contain none of this round's changes, during `snapd` and
service start, and one of 2026-12-07 in a 20 µs `nanosleep` loop (one
panic in at most 40,000 sleeps under two loaded guests; none in 2.4
million in a quiet one).

**The fix.** The sweep publishes the id of each wake timer it takes
into the fire-side map `FWHOW_ID`, in the critical section that removes
the entry. `timer::wake_timer_state` answers under the same lock:
`Pending`, `Fired` (taken by a fire) or `Gone` (no fire took it). The
park check panics on `Gone` only; on `Fired` the task parks as the
reference does, and the in-flight wake makes it runnable once the GRQ
lock is released.

**Pinned by.** `kernel/src/tests/wake_timer_state.rs` (9 asserts),
through the live wheel: an armed timer is `Pending`; one its owner
deleted is `Gone`; one the sweep took is `Fired` and no longer
pending; an id that was never armed is `Gone`.

**After.** The final tree on the Ubuntu 24.04 image (8 CPUs, KVM): 16
rounds of 200,000 `nanosleep` calls of 20 µs, 3.2 million sleeps on one
boot, with the 1844.674 s point between rounds 14 and 15 (23:28:12 and
23:30:14) — no NSLPARK-DEAD-TIMER and no other panic. The unfixed kernel
showed one such panic in at most 40,000 sleeps under load (2026-12-07);
at that rate about 80 were due in 3.2 million. The same boot passed the
timer checks of the overflow round at 1938 s of uptime. Unit tests:
x86_64 suite 2361/2361, three runs before the test's registration was
narrowed and one after; riscv64 suite 2539/2539 on that rerun.

**Leftovers.**
1. Note — `FWHOW_ID` is a direct map keyed by the id's low 14 bits. A
   different wake timer with the same low bits that fires between this
   timer's fire and the park check would make the check read `Gone`
   and panic falsely; that takes 16,384 arms inside a window of
   microseconds, and the failure is loud.
2. Note — the first form of the test starved the suite in three boots:
   the unit-test kernel's runner is a pid-0 context that is not on the
   run queue, so a voluntary `schedule()` in it with another task
   runnable switches away and comes back only when that task stops
   being runnable, and the test's thread spun on `yield_cpu()` (the
   console stopped at the group's title line; under the gdb stub the
   thread was on one CPU, seven were idle, and a dump of the guest's
   memory held no return address of the test function on any stack).
   The thread parks and exits on its wake now, and the runner's waits
   do not call the scheduler. `tests/sleep_wakeup.rs` has the runner
   yield before its probe parks, the same exposure for the few
   iterations before the park.
3. Open, not chased (user direction of 2026-12-07: platforms other than
   x86_64+KVM need the minimal system to boot) — on riscv64 the
   unit-test kernel runs the suite before the secondaries leave
   `secondary_cpu_entry`, so a wake whose target CPU is a secondary
   never completes. The wake-timer-state test held that platform's
   suite for its whole 200 s budget (the first final-tree run); through
   the gdb stub the probe thread was still INTERRUPTIBLE on cpu 0 after
   the timer's wake and `kthread_stop`'s, and the three secondaries
   were in the entry spin. The test is registered on x86_64 only. The
   riscv64 minimal-system boot regression passes (6/6, 0 panics).

## Log-thread lock-order round (2026-12-08): the persistent log's file
## creation inverted the ext4 lock order and parked the whole system
## (irqstack lane)

**The defect (safe code, lock-order class).** `ext4::create_file`, the
helper the persistent printk log thread uses to create
`/var/log/kmsg`, did not come through the VFS wrappers. It ran the
mkdir entry body for the missing parent directories with no lock held.
That body takes the entry mutex first, and the block allocator inside
it asks for the ext4 big lock second. Every VFS creator takes the two
in the other order. The reference has no second path of this kind: a
kernel thread creates its file through `filp_open`, which is the
syscall path and its locking.

**Consequence.** At the log thread's first wake, 30 s after boot, the
mkdir held the entry mutex and waited for the big lock, while appspawn
(pid 340) held the VFS mutation lock and the big lock and queued on the
entry mutex. Neither moves again. Every later create, unlink, rename
and mkdir queues on the VFS mutation lock and all four CPUs go idle.
The image stops between 33 s and 38 s of uptime, boot animation on
screen. Two boots out of two under the same conditions (raw syscall
trace on; earlier boots without it had not shown it).

**Evidence.** Lock snapshot of the second boot through the gdbstub, at
jiffies 8218: `VFS_MUTATION_LOCK` owner 340, acquired at jiffies 3264,
12 waiters (14 in the next snapshot); `EXT4_BIG_LOCK` owner 340,
acquired at 3264, 23 waiters (24); `ENTRY_MUTEX` count 0 with one
waiter, pid 340. The serial log of the same boot carries
`EXT4-BIGLOCK-STALL waiter=303 holder=340 held=23771j`: pid 303 is the
log thread. Its chain: `klogd_fn → flush_once → resolve_file →
namei::ext4_mkdir → BlockAllocator::alloc_block →
SleepMutex::lock_inner → schedule`.

**Why it first looked like slow I/O.** The stall lines before the
final one name other holders, each at a 5 s wait, and the holders
change from line to line: those were waits in the lock queue, not one
holder stuck. The permanent stall is the one whose holder stays the
same while `held=` keeps growing.

**The fix.** The helper takes `EXT4_BIG_LOCK` first and calls the same
entry bodies the VFS wrappers call (`ext4_mkdir` for the parent
directories, `ext4_create` for the file). The helper's own assembly
(inode by hand, private directory-entry writer) is gone; the suite test
showed that it also failed with EIO when it added an entry to a
directory it had just created. Each entry body (create, mkdir, mknod,
symlink, link, unlink, rmdir, rename) asserts that the caller holds the
big lock (`INV-LOCK-9`, debug builds).

**Pinned by.** Suite test `kernel create under the big lock` (the
parent directory is removed first, so the mkdir runs) and `kernel
create releases the big lock`. Negative check: with the lock line
removed from the helper, the suite stops at `namei.rs:830` with "ext4
entry mutation entered without EXT4_BIG_LOCK" in test 122.

**After.** Suite 2414/2414 before, 2416/2416 with the two new tests.
Two OH boots under the conditions that wedged the system: both run
the full 900 s with zero panics, the console answers at 100 s. Before:
0 of 2 past 38 s. Performance gate and the riscv64 and aarch64
regression boots were not run for this change.

**Leftovers.**
1. OPEN: the helper still does not go through the VFS: no
   `VFS_MUTATION_LOCK`, no dentry for the created file, and which
   filesystem `GLOBAL_EXT4_FS` names on the OH image is not verified.
2. OPEN: performance. Waits of 5 s to 9.9 s in the ext4 big lock
   queue during boot (42 and 48 stall lines in the two boots, holders
   changing, system progressing).

## Inode identity round (2026-12-08): a second VFS inode for one
## on-disk inode read written data as a hole
## (irqstack lane)

**The defect (safe code, cache-identity class).** The inode cache had
1024 buckets of one entry. A new arrival whose bucket was occupied
evicted the least recently used evictable entry somewhere in the table
and then overwrote its own bucket, whatever the occupant was. An inode
still held by an open file or by a cached dentry left the identity map
that way. The reference never drops a referenced inode from its hash
and never puts one with dirty pages on the inode LRU (`__inode_add_lru`
leaves out `I_DIRTY_ALL` and a mapping that is not shrinkable).

**Consequence.** From then on one on-disk inode had two VFS inodes.
Writeback resolves the inode through the cache, misses, and builds one
from the disk inode; it writes the file's blocks through that object,
and that object's cached block map gets the extents. The next open by
path gets the first object back from its dentry, whose cached block map
has none: the file reads as a hole. Written data comes back as zeros
while the right bytes are on the disk. With 5000 sequential inode
numbers all 1024 buckets are in use and some hold five keys, so a
system start drops entries all the time.

**Evidence.** Suite, before the fix (kernel 3ec4f0770): write 1000
bytes, close, add 2124 inodes to the cache, `flush_all_dirty()`, evict
the cached page, read back: 1000 bytes, 1000 of them zero. The on-disk
inode had size 1000 and 8 blocks, and the data block held the written
bytes. OH image (x86_64, KVM): three files written at 2.4 s of uptime
on the debug disk (`v12.started`, `rp-early.txt`, `inot-early.txt`)
read back as their size in zero bytes at 100 s and 124 s, through the
console and through init's root alike. Files written after 47 s were
intact, and so were the `/data` files written during the first 47 s.

**Why it first looked like a writeback bug.** The first reading blamed
the writeback flush (a page past the inode's size is a discard there).
The experiment's prints showed the flush correct: the staged bytes, the
written count and the data block all carried the written pattern. The
zeros came from the reader's inode object, not from the disk.

**The fix.** INV-ICACHE-IDENTITY (fs/inode.rs): an entry leaves the
cache only when nobody outside it holds the inode and it has no dirty
page-cache page (`icache_entry_evictable`, used for replacement and for
the table's overflow). A bucket takes a second entry when a new arrival
finds every entry of the bucket still in use. The destructor of an
evicted inode runs outside the cache lock. Lock order: the inode cache
lock before the page cache's per-inode lock, read only (INV-LOCK-10).

**Pinned by.** `writeback after inode cache pressure` (the steps of the
reproducer; passes when the read-back equals the written bytes) and
`held inode keeps its identity under pressure` (the same object after
more arrivals than buckets).

**After.** Suite 2442/2442 before, 2445/2445 with the three new tests.
On the OH image, kernel with the fix: the same three files read back
with their content at 44 s of uptime. Performance gate and the riscv64
and aarch64 regression boots were not run for this change. Cost, not
measured: a lookup scans the entries of its bucket (one, except behind
entries still in use); a collision scans its own bucket for an entry to
replace where it used to scan the whole table.

**Leftovers.**
1. OPEN: an inode removed by key (unlink) while a descriptor stays open
   can be written again, and those pages are keyed by the inode number.
   Whether the deferred reap drops them before the number is reused was
   not checked.

## Inotify path round (2026-12-08): a watch on a path passed as an
## argument failed with EFAULT
## (irqstack lane)

**The defect (safe code, ABI class).** `read_inotify_path`
(syscall/misc.rs) checked `access_ok(ptr, 4096)` before reading the
path: 4 KiB of address space had to lie below the pointer. The common
path reader lost that check on 2026-11-17; this reader had kept a copy.
The reference's `inotify_add_watch` calls `strncpy_from_user(kname,
pathname, PATH_MAX)`, which stops at the string's NUL and reports
EFAULT only for a byte it cannot read.

**Consequence.** The argument strings of a program sit within 4 KiB of
the top of user memory (the stack ends there), so
`inotify_add_watch(fd, argv[i], mask)` answered EFAULT for every path
given on a command line. On the OH image `inotifyd - /dev/input:c`
failed with "Bad address". The input service of the image watches
`/dev/input` with inotify.

**Evidence.** Guest probe `inotify_timeline` (argument paths), kernel
bz-icache1, uptime 2.47 s: `watch /dev/input = -1/14`,
`watch /dev = -1/14`,
`watch /mnt/sandbox/system/dev/input = -1/14` (14 is EFAULT).

**The fix.** Only the pointer is range-checked (`access_ok(ptr, 1)`);
`strncpy_from_user` limits itself to the distance to the end of user
space and stops at the NUL.

**Pinned by.** The probe's `--selftest` mode (adds a watch on every
argument path and exits with the number of failures; the source is in
userspace/probes/probes.tar.gz). The suite kernel has no user mappings,
so this class is covered from user space only.

**After.** Same image, kernel with the fix: `watch /dev/input = 1/0`,
`watch /dev = 2/0`, `watch /mnt/sandbox/system/dev/input = 1/0`; the
timeline from 2.83 s holds 20915 events in 108 s; `inotifyd -
/dev/input:c` starts without an error. Suite 2445/2445 on x86_64 (no
test touches the change). Performance gate and the riscv64 and aarch64
regression boots were not run for this change.

**Leftovers.**
1. Note: with the watch on `/dev`, an open-for-write and a close of
   `/dev/access_token_id` show up about ten times a second from 2.8 s
   of uptime on; which process does it was not checked.

## Wall-clock round (2026-12-08): x86_64 set its system clock from a
## device it does not have

**The defect (safe code, logic class: one platform reading another
platform's device).** `drivers::rtc::rtc_init_wall_clock` armed the wall
clock from the goldfish RTC of QEMU's riscv64 `virt` machine, at
0x101000, on every platform. On x86_64 that address is ordinary memory:
the boot path mapped the page as a device, read a value below the
plausibility floor, and returned. The offset stayed 0 and the system
clock began at the epoch. Nothing printed. The service manager of the
Ubuntu 24.04 image then pinned the clock to the image's build date
(`System time before build time, advancing clock.`), so the guest ran 56
days behind its host: on 2026-12-08 it said 2026-10-12, and every check
of a date — a certificate, a package file's validity — was judged
against that. There was no `/dev/rtc0` either.

**Why it lasted.** The check that rejects an implausible reading has no
output, and the guest still showed a date: the service manager's
fallback, which reads as a working clock. It was found from a test
program's timestamps, not from any log.

**The fix.** x86_64 reads the PC's own RTC, the MC146818 behind ports
0x70/0x71, the way the reference does (`drivers/rtc/rtc-mc146818-lib.c`,
`arch/x86/kernel/rtc.c`, `drivers/rtc/lib.c`):

- `mc146818_avoid_uip`: the reading is taken between two looks at status
  register A's update-in-progress bit, the seconds register is stored
  before the first look and compared after the reading, and the chip is
  looked at again once the reading was taken;
- BCD unless status register B says binary; the century register the FADT
  names (offset 108 of a revision-3 FADT — `find_fadt_century`, in the
  ACPI scan that already finds the HPET table); a century above 19 adds
  its hundreds to the two-digit year, a year of 69 or less is in the
  next hundred;
- `rtc_valid_tm`, then `rtc_tm_to_time64` by the reference's `mktime64`;
- the boot line says what was taken; a warning says when nothing could.

The goldfish path stays for riscv64 and is no longer compiled on x86_64.

**After.** Same image, 8 CPUs, KVM, two machines of one mainline started
side by side (ubx279 on b5024afc9, ubx280 on this tree):

| machine | guest UTC | host UTC | "System time before build time" lines |
|---|---|---|---|
| b5024afc9 | 2026-10-12 08:00:52 | 2026-12-08 02:07 | 1 |
| this tree | 2026-12-08 02:06:49 | 2026-12-08 02:07 | 0 |

A second reading on the fixed machine: guest 02:04:52 against a host at
02:04:53. The chip on this machine, read through the monitor: status A
0x26, status B 0x02 (BCD, 24-hour), the century register 0x32 holding
0x20, and the time equal to the host's.

Unit tests: `tests/rtc_cmos.rs`, 58 asserts — the arithmetic of a reading
(BCD, leap years, the length of a month, dates to seconds, the century
and the two-digit year, which times are valid) and a reading from the
chip of the machine against the system clock. That check allows one
second on either side of the chip: the clock is armed with a whole
second, taken at some point within that second. Its first form demanded
that the clock never stand before the chip and failed on a later boot,
by where in its second the boot read had fallen. x86_64 suite 2503/2503
(2445 without this change). riscv64 build rc=0, minimal-system boot
regression 6 of 6, 0 panics. aarch64 build rc=0. Compiler warnings:
1026 sites before and after (cd5a1f34d and this tree, same features).

Performance: no hot path is touched — the chip is read once at boot;
`wall_secs()` and the tick-cached second are as before. A functional fix
on the boot path, merged without the performance tiers (the standing
rule for functional fixes).

**Leftovers.**
1. Closed by the sandbox round below (an `O_PATH` open of a device node
   without a driver). Found with the clock fixed — `systemd-timedated` now gets
   activated (nothing called it while the date was wrong) and fails
   every time: `Failed to set up mount namespacing: /dev/kmsg: No such
   device or address` (226/NAMESPACE), twice in one boot and once more
   by hand, while `open("/dev/kmsg")` in the guest succeeds. Same family
   as the service manager's first start of `systemd-timesyncd`
   (`/proc/sysrq-trigger`).
2. Open — there is no `/dev/rtc0`: `hwclock`, and the service manager's
   own handling of the hardware clock, have no device to go through.
3. Open — `settimeofday` and `clock_settime` do not write the chip back
   (the reference's `sync_hwclock`). On this machine the chip holds the
   host's time at every boot, so nothing depends on it yet.
4. Note — the chip keeps whole seconds, and the offset is kept in whole
   seconds: from boot on the system clock stands up to one second before
   or after the true time, by where in its second the reading was taken
   (the unit test's check allows one second on either side). A time sync
   is what refines it.
5. Note — aarch64 still goes through the goldfish path at the riscv64
   address, 0x101000; the aarch64 `virt` machine's goldfish RTC is at
   0x09010000. Not checked: the platform's gate is its build and the
   minimal system's boot.
6. Note, not this round's — on both machines `systemd-hostnamed` fails
   some of its later activations with exit status 1 and
   `systemd-localed` once with a signal, and `systemd-timesyncd` is
   killed by its watchdog three minutes after it starts. Present before
   the clock was fixed as well.

## Sysfs link round (2026-12-08): a link that resolved only in the
## kernel's walk kept the input service from every event node
## (irqstack lane)

**The defect (safe code, ABI class).** A relative symlink resolves
against the directory that holds it. Three sysfs links had one `..`
too many for that rule: `/sys/devices/virtual -> ../../class` (two
levels up from `/sys/devices` is the root directory, so the target
named `/class`), `/sys/dev/char/5:1 -> ../../../class/tty/console`
and `/sys/dev/char/4:0 -> ../../../class/tty/tty0` (three levels up
from `/sys/dev/char`). The kernel's own walk answers `..` at the
filesystem root by staying there, so every lookup through these links
succeeded. User space resolves component by component (`realpath(3)`
calls `readlink(2)` on every prefix and pops `..` off what it has
built) and answered ENOENT.

**Consequence.** The input devices of the OH image sat behind the
first link: `/sys/dev/char/13:64 -> ../../devices/virtual/input/
input0/event0`. The image's libinput builds its udev device for an
event node from that link with `realpath(3)`, and the image's libudev
shim reads every property file the same way. The input service
therefore never opened an event node.

**Evidence, before.** Guest console, uptime 299 s (kernel with the
three earlier fixes of the day, OH image):
`realpath /sys/dev/char/13:64` and `realpath /sys/class/input/event0`
answer "No such file or directory"; `lstat` and `readlink` of
`/sys/devices/virtual/input/input0/event0` succeed;
`/sys/devices/virtual` is a link with the target `../../class`. The
input service (pid 450) has 30 fds 205 s after boot, none under
`/dev/input`; its log holds `OnDeviceAdded` for event0, event1 and
event2 and no `open_restricted` line (490 s after boot on an earlier
boot the same state, with "The error path is, error:No such file or
directory").

**What was ruled out first.** A stale negative dentry for the event
nodes: a probe started at 0.41 s of uptime in the root mount
namespace lists `event0 event1 event2` under `/dev/input` and gets
EINVAL from `readlink` on all three from 0.42 s to 22.8 s, without
one change. A second probe, started as a sandboxed service (the input
service runs in the system sandbox), sees the same. The nodes were
fine; the sysfs path behind them was not.

**The fix.** The input devices follow the layout the reference kernel
gives a device without a parent device: the `input_dev` and event
node directories live under `/sys/devices/virtual/input/`, the links
in `/sys/class/input` and `/sys/dev/char` point at them, and
`/sys/devices/virtual` is a directory. The classes that keep their
device directories under `/sys/class` (net, tty, block, drm,
graphics) have one link each inside it with a target that resolves
from there. The two tty links lose one `..`. DEVPATH is now the
directory's own path, so the coldboot replay's "add" events for input
nodes carry the same DEVPATH as the registration events.

**Pinned by.** Suite `sysfs links` (kernel/src/tests/sysfs_links.rs):
it follows every link of the sysfs tree the way user space does and
fails on a path that leaves the filesystem, and it pins the input
layout (five checks). Negative check, suite on the tree before the
fix with the test added: `9 of 30 links leave the filesystem` (the
three `/sys/class/input` links, the three `/sys/dev/char` input
links, `virtual`, `5:1`, `4:0`), `/sys/devices/virtual` reported as a
link. Rule 12 and a checklist item in coding-standards.md section 5.

**After.** Same image, kernel with the fix, uptime 55 s:
`realpath /sys/dev/char/13:64` and `realpath /sys/class/input/event0`
answer `/sys/devices/virtual/input/input0/event0`;
`realpath /sys/dev/char/5:1` answers `/sys/class/tty/console`. The
input service (pid 464) logs `open_restricted` with a file
descriptor for event0, event1 and event2 (fd 20, 6, 21) and keeps
event0 (keyboard) and event1 (pointer) open. Suite 2450/2450 on
x86_64. Performance gate and the riscv64 and aarch64 regression boots
were not run for this change.

**Leftovers.**
1. The event node of the touchscreen (event2, fd 21) is closed again
   by libinput right after the open (`close_restricted fd:21`). The
   device reports no input property: the uevent file says `PROP=0`
   and `EVIOCGPROP` answers zero, where a direct-input device carries
   INPUT_PROP_DIRECT. Next round.
2. The kernel's walk answers `..` at a mount root by staying inside
   the filesystem; the reference moves to the parent mount. The three
   links were the only place that relied on it (the link walk now
   passes). The walk itself was not changed.
3. The net, tty, block, drm and graphics classes still keep their
   device directories under `/sys/class/<class>/<name>`; the reference
   keeps them under `/sys/devices/virtual/<class>/<name>` or a bus
   path and links them from `/sys/class`. Their DEVPATHs are
   `/class/...` spellings.

## Input device property round (2026-12-08): the touchscreen
## reported no property (irqstack lane)

**The defect (safe code, ABI class).** An input device carries a
property bitmap. The reference's `input_dev_uevent` prints it as
`PROP=` unconditionally, `EVIOCGPROP` returns it and the `properties`
attribute shows it. The evdev devices of this kernel had no property
bitmap at all: the uevent line said `PROP=0` and `EVIOCGPROP` answered
zero for every device. The virtio-input driver of the reference sets
INPUT_PROP_DIRECT for a touchscreen. The input_id rules of udev, and
the copy of them in the libudev shim of the OH image, tag a device as
a touchscreen only when that bit is set (`CheckPointers` in
udev_device.cpp: `isDirect = prop.CheckBit(INPUT_PROP_DIRECT)`).

**Evidence, before.** Guest console, OH image, kernel without the
change (earlier boot the same day): the touchscreen's uevent file says
`PROP=0` and `EVIOCGPROP` answers zero. The rest of the file is the
same with and without the change: `NAME="VirtIO Touchscreen"`, `EV=b`,
`KEY=400 10000 0 0 0 0` (BTN_TOUCH and BTN_LEFT),
`ABS=60000000000003` (ABS_X, ABS_Y, ABS_MT_POSITION_X,
ABS_MT_POSITION_Y).

**The fix.** `EvdevDevice` carries `prop_bits`; the touchscreen sets
INPUT_PROP_DIRECT at init. `EVIOCGPROP`, the `PROP=` line of the
registration and the new `properties` attribute read the same bits
(`drivers/input/evdev.rs`, `fs/sysfs.rs`).

**Pinned by.** Suite `evdev property bitmap`
(kernel/src/tests/evdev_props.rs), three checks: the registered bitmaps
are `0` (keyboard), `0` (pointer), `1` (touchscreen); the three uevent
files carry `PROP=0`, `PROP=0`, `PROP=1`; the attribute reads `0` and
`1`. The negative check was not run: before the change the
registration had no property to read, so the test does not compile on
that tree. Rule 13 and a checklist item in coding-standards.md section
5.

**After.** Same image, kernel with the change:
`/sys/devices/virtual/input/input2/uevent` says `PROP=1` and
`properties` reads `1`. Suite 2511/2511 on x86_64. Performance gate
and the riscv64 and aarch64 regression boots were not run for this
change.

**Leftovers.**
1. The input service still closes the touchscreen node right after
   the open (`open_restricted id:2, fd:21` then `close_restricted
   fd:21`; the service, pid 617, holds 31 fds, fd 20 on event0 and fd
   6 on event1). With the bit set the shim tags the device both as a
   mouse and as a touchscreen (its rules test BTN_MOUSE before the
   touchscreen test), so the reason lies further along libinput's
   device setup; it is being traced with the syscall trace events.

## ext4 reservation round (2026-12-08): the write-time ENOSPC gate
## counted every filesystem's reservations, and writeback forgot to
## release them (irqstack lane)

**The defect (safe code, resource accounting).** A buffered write on
ext4 reserves the blocks its writeback will allocate, so that a full
filesystem answers ENOSPC at write(2) (`da_reserve_blocks`). Two
errors in that accounting:
1. The total of reserved blocks was one global counter, and the gate
   compared it with the free space of whichever filesystem the write
   went to. The reference compares `s_dirtyclusters_counter` with
   `s_freeclusters_counter` of the same superblock
   (`ext4_claim_free_clusters`).
2. The write core released reservations only on the arm that allocates
   the whole range (`needed_blocks > current_blocks`). When the on-disk
   size already covered the write, because the inode had been written
   before its data (a chmod, a link count change, a rename), the
   per-block body materialized each block on its own and the
   reservation stood. The count only grew.

**Evidence, before.** OH image, uptime 98 s: `grep ... > /mnt/dbg/t2`
fails with "No space left on device" on a 64 MB ext4 scratch disk;
`df` answers 57724 KB free; `echo hello > /mnt/dbg/x1` creates a
0-byte file and answers the same error; `/proc/meminfo` says `Dirty: 0
kB`, so no write owed any block. Overwrite in place and `mkdir`
succeeded (they allocate nothing through the gate). An earlier boot
with the same images could still write at 93 s: the difference is how
much had been written before. In the suite on the tree with the
per-filesystem count and the test added, before the release fix:
`a writeback after a metadata change leaves no reservation - 0 blocks
reserved before, 3 after`, and the stale three failed the next three
checks (run/suite-reserv-red.log).

**The fix.** `Ext4FileSystem::da_reserved` holds the count of its own
filesystem; every reservation and release moves that one
(`fs/ext4/mod.rs`, `fs/ext4/file.rs`). The write core settles the
reservations of the range it made real at its successful end
(`da_release_range`), whichever arm allocated the blocks, as the
reference's `ext4_da_update_reserve_space` runs after the allocation
for the reserved and the direct case alike.

**Pinned by.** Suite `ext4 write reservation`
(kernel/src/tests/ext4_reservation.rs), 13 checks on the mounted root:
a buffered write reserves the blocks of its range (4 for three pages
and 100 bytes); fsync, the system-wide writeback, a writeback after
`fchmod`, a truncate and an unlink leave nothing reserved; the files
read back; a second filesystem object holding 32 reserved blocks does
not stop a one-block reserve here with 16 free blocks estimated. The
cross-filesystem check has no negative run: the tree before the change
had no per-filesystem count to read. Rule 16 and a checklist item in
coding-standards.md section 3.

**Not changed.** A deleted file's reservations end when the next ext4
entry point frees the inode (the free cannot run in the inode's drop
context), so a count read between an unlink and the next entry point
still includes that file. The reference frees at the last `iput`.

**After.** Suite 2524/2524 on x86_64. OH image, kernel with the fix,
uptime 103 s: `echo hello > /mnt/dbg/probe.txt` answers 0 and the file
holds 6 bytes, the 6577-line trace file is written, a later append
answers 0 (the boot before, same images, uptime 98 s: "No space left
on device" for the same write). Performance gate and the riscv64 and
aarch64 regression boots were not run for this change.

## Absinfo round (2026-12-08): EVIOCGABS answered only the first
## eight axes (irqstack lane)

**The defect (safe code, ABI class).** `EVIOCGABS(abs)` is
`_IOR('E', 0x40 + abs, struct input_absinfo)`. The reference accepts
every axis up to ABS_MAX (`(_IOC_NR(cmd) & ~ABS_MAX) ==
_IOC_NR(EVIOCGABS(0))`, drivers/input/evdev.c). The dispatch in
`drivers/input/evdev.rs` took axes 0..7 only. The arm's own code
mapped ABS_MT_POSITION_X and ABS_MT_POSITION_Y (0x35 and 0x36), but
the range in front of it excluded them, so the two requests of the
touchscreen answered ENOTTY.

**Consequence.** `libevdev_set_fd` reads the absinfo of every ABS bit
the device declares and gives the device up on the first error. The
input service of the OH image opened the touchscreen's event node and
closed it again right after (`open_restricted id:2, fd:21`, then
`close_restricted fd:21`); the pointer (ABS_X and ABS_Y only) stayed
open. The INPUT_PROP_DIRECT change of the round before did not change
this, which placed the cause after the open.

**Evidence, before.** Found by reading the dispatch against the ioctl
sequence of libevdev; the syscall trace of a service restart did not
reach the device setup (the eight-second window ends before it).
Guest before the fix: the service holds fd 21 on event0 and fd 7 on
event1, none on event2 (two boots).

**The fix.** The decode of the request is one function
(`eviocgabs_axis`: read direction, 0x40 + abs with abs at most
ABS_MAX); the record comes from `EvdevDevice::absinfo_of` (the record
installed for the axis, zeros for an axis without one, EINVAL for a
device without absolute axes, the reference's `!dev->absinfo`).

**Pinned by.** Suite `evdev absinfo request`
(kernel/src/tests/evdev_absinfo.rs), 11 checks on the decode and on
the records of the three devices. Negative check, with the range put
back to eight axes: `EVIOCGABS of ABS_MT_POSITION_X names the axis -
request 0x80184575 names None, expected Some(53)`, and the same for
ABS_MT_POSITION_Y and ABS_MAX (run/suite-absinfo-red.log). Rule 14 and
a checklist item in coding-standards.md section 5.

**After.** Same image, kernel with the fix, uptime 135 s: the input
service (pid 443) holds fd 20 on event0, fd 6 on event1 and fd 21 on
event2, the touchscreen. The lock screen is on the display ("上滑解
锁"). Suite 2535/2535 on x86_64. Performance gate and the riscv64 and
aarch64 regression boots were not run for this change.

**Leftovers.**
1. A swipe injected through the monitor (absolute position and the
   touch button, ten moves up the display) changed no pixel of the
   lock screen, and the service's threads read nothing from the three
   event descriptors during it (trace of all its threads: 4108
   lines, no read and no epoll wait). Either the events do not reach
   the event devices, or the service's event loop is not waiting on
   them. Next round.
2. One suite run of the day failed with an I/O error that has nothing
   to do with these changes (run/suite-virtio-eio-1919.log, while an
   OH guest was booting on the same host disk): the first
   `virtio-blk: out-of-order completion` of the boot, then 134
   poll-wait snapshots (`VW-POLLSTALL`, each a wait past two million
   laps), then `jbd2: journal aborted (errno -5)` in the fsync of the
   reservation test and EROFS for every later write. The two runs
   after it, both alongside the booting OH guest, show no such wait.
   Not explained. One candidate is in `wait_for_used_interruptible`
   (drivers/virtio/queue.rs): a preempt-disabled waiter polls with a
   budget of five million laps, while the sleeping path is bounded by
   the ten-second deadline only; the function's own comment says a
   lap budget turns slow, healthy I/O into EIO.

## Sandbox round (2026-12-08): an O_PATH open of a device node without a
## driver answered ENXIO

**Defect.** fs/vfs.rs, the open path: the check "a device node without a
bound driver fails the open with ENXIO" ran for `O_PATH` opens as well.
The reference (`do_dentry_open`, fs/open.c) returns for `O_PATH` before
the file operations are taken and before `->open()` runs, and `->open()`
(`chrdev_open`) is where a device number without a driver answers ENXIO.

**Why it lasted.** An ordinary open of such a node does answer ENXIO, so
the check is right for every open a probe writes by hand. The program
that failed uses another sequence. The service manager of Ubuntu 24.04
(`ProtectKernelLogs=yes`) binds its inaccessible node — a character
device 0:0 with no driver, `/run/systemd/inaccessible/chr` — over
`/dev/kmsg` with `mount_nofollow` (the target opened `O_PATH`, the mount
made on `/proc/self/fd/N`), then opens `/dev/kmsg` `O_PATH` again in
`bind_remount_one_with_mountinfo` to make the bind read-only. By then
the path is the node without a driver, and the second open failed. Every
service with `ProtectKernelLogs=yes` died with 226/NAMESPACE: "Failed to
set up mount namespacing: /dev/kmsg: No such device or address".

**Fix.** The check carries `flags & O_PATH == 0`.

Before and after, two machines started side by side (8 CPUs, KVM), one on
7d398143a and one on 7d398143a with this change, the same services started
by hand on each:

| service | 7d398143a | with this change |
|---|---|---|
| systemd-timedated | failed (226/NAMESPACE, `/dev/kmsg`) | active |
| fwupd | failed (226/NAMESPACE, `/dev/kmsg`) | past the namespace; exits 1 on its own |
| systemd-hostnamed | active | active |
| systemd-localed | active | active |

Units in state `failed` three minutes after boot: 11 before, 9 after
(fwupd and fwupd-refresh left the list). A guest probe, step by step as
the manager does it: the `O_PATH` open of `/run/systemd/inaccessible/chr`
ENXIO before, a descriptor after; the third step of the `/dev/kmsg`
sequence ENXIO before, success after; the ordinary open of the same node
ENXIO before and after.

Unit tests: `tests/opath_device.rs`, 15 asserts — a node without a
driver made on a tmpfs: three ordinary opens are ENXIO; two `O_PATH`
opens give a descriptor that names the node, carries no file operations
and reads EBADF; `/dev/null` the same; the node is removed again. With
the fix x86_64 suite 2550/2550 (2535 without this change); with the fix
taken out of the same tree the two `O_PATH` opens fail (2 of 2518, measured
before the rebase). riscv64 build rc=0, minimal-system boot regression
6 of 6, 0 panics. aarch64 build rc=0. Compiler warnings: 1027 sites
before and after (37bcfaa9e and this tree, same features, the same
messages).

Performance: one flag test on the open path, evaluated for device nodes
only. A functional fix, merged without the performance tiers.

**Leftovers.**
1. Open — `systemd-hostnamed` fails a later activation with `Failed to
   set up mount namespacing: /sys/fs/cgroup: No such file or directory`;
   `systemd-resolved` exits with "Failed to start manager: Inappropriate
   ioctl for device"; `upower` fails with "Failed to set up user
   namespacing: No such file or directory" (217/USER). Each is its own
   defect.
2. Open — a device node on ext4 does not reach its driver:
   `ext4_get_file_ops` answers for regular files and directories only,
   where tmpfs and devfs look the driver up by device number. Measured
   in the guest: a 1:11 node made on a tmpfs opens, the same node made on
   the root filesystem answers ENXIO.
3. Note — a bind onto `/proc/kmsg` made through `/proc/self/fd/N`
   answers ENOENT; the manager tolerates it for that entry
   (`ignore_enoent`).

## Flags round (2026-12-08): an `asm!` block promised to keep EFLAGS and
## wrote them (irqstack lane)

**Defect.** kernel/src/arch/unsafe.rs, the x86_64 preempt count add:
`lock add` inside an `asm!` block that declared
`options(preserves_flags)`. A locked addition writes the arithmetic
flags like an unlocked one. The option came in with 7e95b1451
(2026-12-06).

**Consequence.** `preserves_flags` is a promise to the optimizer. With
it in place the compiler kept the result of a comparison in EFLAGS
across a spinlock acquisition (which updates the preempt count) and
placed the conditional jump after it, so the jump read the flags of the
addition instead of the comparison. In the virtio-input probe the code
was `testb $1, is_pointer; mov $1, %eax; lock add %eax, %gs:0x18; je`:
the jump was taken only when the count wrapped to zero. It was never
taken, so the keyboard (not a pointer) was stored as the pointer, the
keyboard count stayed zero, and the tablet, the pointer device, found
the slot taken and was dropped. Its rings were freed while the function
stayed DRIVER_OK; the pages came back as file cache, and the device
stopped at the first pointer report (`Guest says index 63620 is
available`, device broken). No pointer report reached the kernel on any
x86_64 build of these two days.

**Evidence, before** (QEMU 10.2.1, q35, KVM, the OH image):
1. the emulator's trace of the config reads (`-d
   trace:memory_region_ops_read`) shows the keyboard function answering
   0 for EV_ABS and 0 for EV_REL: the device is not a pointer, so the
   branch, not the data, was wrong;
2. a hardware watchpoint on the two device statics shows the single
   store of the boot landing in INPUT_POINTER with the keyboard's name
   and BAR; INPUT_KEYBOARD keeps its `None` tag.

**Fix.** The option is removed from the block (5aa93fc26). The
disassembly of the new build loads `is_pointer` into a register before
the addition and tests the register after it.

**Pinned by.** `scripts/asm_flags_gate.py` finds every `asm!` block that
declares `preserves_flags`, decides the architecture of the block (the
`mod` it sits in, or the enclosing `cfg(feature)`), and fails when a
statement starts with an instruction that writes EFLAGS (x86_64) or NZCV
(aarch64). With the old option it reports one failure; on this tree it
passes with 75 blocks (40 x86_64, 24 aarch64, 10 riscv64, 1 generic). It
runs in `make verify` (step 3) and in the smoke workflow. The
instruction table is a reviewed list, not a parser: an instruction that
is missing is added by hand.

**After.** Same image, same machine type: `virtio-keyboard [ok]` and
`virtio-tablet [ok]`, both functions stay unbroken (`x-query-virtio
-status` broken false), and a report injected through the monitor is
read by multimodalinput on each of the three event nodes. Gate of
5aa93fc26: x86_64, riscv64 and aarch64 builds rc=0, x86_64 suite
2550/2550.

**Leftovers.**
1. Open: which other branches the compiler kept in EFLAGS across a
   preempt count update in the builds of these two days is not
   enumerated; the gate stops the class, the search does not run
   backwards.
2. Open: a virtio-input function that is not stored is dropped with its
   rings freed while the function stays DRIVER_OK (before this fix, the
   tablet on this image, and those freed rings are what the first
   pointer report corrupted). The function has to be reset before its
   memory is released. The touchscreen node of this image is not a
   second virtio function: the evdev layer derives it from the tablet
   (the commit message of 5aa93fc26 calls the dropped device "the
   touchscreen"; the tablet is meant).
3. Note: `scripts/unsafe_gate.py --check` fails on this tree without
   this change as well (rows that name removed files, and two hot-path
   print counts); not touched here.
4. Not run — the performance tiers (the change alters code generation
   at every preempt count update) and the riscv64 and aarch64 boot
   checks.

## Evdev poll round (2026-12-08): the evdev poll operation delivered
## events and took the epoll lock twice on one CPU (irqstack lane)

**Defect.** drivers/input/evdev.rs, `evdev_file_poll`: before it
answered the readiness question it drained the virtio queues and pushed
what it found into the evdev queues. A push wakes every poll, select and
epoll waiter of the node.

**Why it lasted.** The push from a poll operation is harmless for every
caller that polls with no lock held (select, poll, a plain `poll(2)`),
and those are the callers the suite exercises. `sys_epoll_wait`
polls its watched files while holding the epoll instance's `entries`
lock with interrupts off. The wake of the node reaches
`epoll_wake_trampoline` of every epoll instance watching it, and that
function takes the same lock.

**Evidence, before** (OH image, one boot, first touch report, hard
lockup report of the lock detector): CPU 3, multimodalinput, in
`epoll_wake_trampoline` <- `epoll_notify_file` <- `push_input_event` <-
`poll_virtio_events` <- `evdev_file_poll` <- `epoll_file_poll` <-
`sys_epoll_wait`; CPU 0 in `input_bh_run` <- `tasklet_action` <-
`__do_softirq` <- `irq_exit`, spinning on the device lock CPU 3 still
held. Before the flags round the touchscreen function was dropped at the
probe and no touch report ever reached the queue, so the path had no
visitor on x86_64.

**Fix** (0cacb8355). `evdev_file_poll` reads two things: the node's
queue and the used ring of the backing device (`queue_has_events`). The
events come off the device in two places only, the interrupt's tasklet
and read(2), both through `collect_events` (the two device locks, one
after the other, nothing that can wake inside) and `deliver_events` (no
device lock held). Three functions without callers that still pushed
under the device lock (`poll_events`, `get_keyboard_event`,
`get_pointer_event`) are removed.

**Audit.** No function of the tree whose name contains `poll` calls a
wake, a push or a notify from its body (the remaining matches are the
wake trampoline itself, a dump helper and a debug helper).

**After.** The same image with three swipes injected after the lock
screen: no lockup report, and the injected events reach
multimodalinput (hilog `ET:pointer` lines for the injected reports; the
event stream of the touchscreen node read with a second reader). Gate
of 0cacb8355: x86_64, riscv64 and aarch64 builds rc=0, x86_64 suite
2550/2550 on the second run. The first run of the same tree failed 8
tests in the ext4 reservation group after `jbd2: journal aborted
(errno -5)`: 116 stall snapshots of the synchronous block poller
(`VW-POLLSTALL`, a completion that took more than 2 million laps)
preceded it, and the rerun on the same tree printed none.

**Leftovers.**
1. Open: `sys_epoll_wait` still polls its watched files under the
   `entries` spinlock with interrupts off. The reference holds `ep->mtx`
   (a sleeping lock) there. A poll operation that takes a sleeping lock
   or that wakes still locks the holder; the rule (coding standards,
   section 3, rule 17) stops the known shape, the caller has to move to
   a sleeping lock to close the class.
2. Open: the suite flake above. A slow completion is not an error; one
   request of that run came back as EIO with nothing on the console
   that says which path returned it. Not reproduced in the rerun; the
   log is kept in the lane (`gate-evpoll1-fail-journal-abort.log`).
3. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks.

## Touchscreen round (2026-12-08): the touchscreen node declared the
## wrong property bit, a mouse button, and frames without contacts
## (irqstack lane)

**Defect.** drivers/input/evdev.rs, the touchscreen node that the evdev
layer derives from the tablet. Three things did not match what a
touchscreen is:

1. `INPUT_PROP_DIRECT` was `1 << 0`. Bit 0 of the property bitmap is
   INPUT_PROP_POINTER; INPUT_PROP_DIRECT is bit 1 (the reference's
   `input-event-codes.h`).
2. The node declared BTN_LEFT next to BTN_TOUCH, and sends no mouse
   button.
3. The frames ended with SYN_REPORT alone. The node declares no
   ABS_MT_SLOT, so its frames are protocol A, and protocol A closes
   every contact with SYN_MT_REPORT.

**Why it lasted.** The tablet node is a pointer, and its events reach
the input service, so every check that looked at the service's event
log showed input working. The touchscreen node's frames were read and
turned into nothing, without a message: the libudev shim of the image
logs the tag it assigns at debug level, and the tag read "mouse", which
is what a device with absolute axes and a mouse button is.

**Evidence, before and between** (OH image, one boot per row, the same
swipe up injected on the lock screen, the tag lines of the shim's
device log and the event types of the input service read from hilog):

| node                                   | shim tag              | device tag | events for the swipe           |
|---|---|---|---|
| bit 0, BTN_TOUCH + BTN_LEFT, no marker | ID_INPUT_MOUSE        | 5          | 19 pointer motion, 0 touch     |
| bit 0, BTN_TOUCH + BTN_LEFT, marker    | ID_INPUT_MOUSE        | 5          | 19 pointer motion, 0 touch     |
| bit 0, BTN_TOUCH, marker               | none                  | not added  | 0                              |
| bit 1, BTN_TOUCH, no marker            | ID_INPUT_TOUCHSCREEN | 17         | 18 pointer motion, 0 touch     |
| bit 1, BTN_TOUCH, marker               | ID_INPUT_TOUCHSCREEN | 17         | 1 touch down, 19 motion, 1 up  |

The pointer events of rows 4 and 5 come from the tablet node. What the
service read from the touchscreen node is on record in both shapes:
`input:evdev_read` (tracefs, enabled in the guest) shows
`ABS_MT_POSITION_X, ABS_MT_POSITION_Y, BTN_TOUCH, SYN_REPORT` before
and the same with `SYN_MT_REPORT` in front of `SYN_REPORT` after.

**Why the marker is needed.** This libinput hands a device without
ABS_MT_SLOT to mtdev. mtdev counts a contact when it reads the
SYN_MT_REPORT that closes it (`process_typeA` in core.c); a frame
without it has zero contacts, and libinput's slot state machine never
sees a tracking id. Row 4 against row 5 is that measurement.

**Fix.** d92f1f7a2 (the constant, and the unit test that had pinned
the wrong bitmap string), b941eb6a2 (BTN_TOUCH alone), 2d762a6cb (the
marker before every SYN_REPORT of the node).

**After.** One swipe up on the lock screen unlocks it: the screen
changes over 99.8 percent of its pixels to the home screen. A tap on
the recents button opens the task list, with cards for the clock, the
music app, the camera and the singing app, each with its label and its
picture; a swipe returns to the home screen. Gate of 2d762a6cb:
x86_64, riscv64 and aarch64 builds rc=0, x86_64 suite 2550/2550.

**Leftovers.**
1. Open: the home screen shows the wallpaper, the navigation bar and an
   empty dock bar, and no application icon, while the task list shows
   the applications running. The launcher's page content is the next
   thing to look at.
2. Open: BTN_LEFT together with bit 1 was not measured; by the shim's
   rules the node would be tagged mouse and touchscreen at once.
3. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks.

## Touchscreen hover round (2026-12-09): the touchscreen node began a
## touch on every pointer move (irqstack lane)

**Defect.** drivers/input/evdev.rs, the touchscreen node derived from
the pointer device. 2d762a6cb put SYN_MT_REPORT into every frame of
the node. A touchscreen has no hover: a contact lasts from the frame
that presses BTN_TOUCH to the frame that releases it. With the marker
in the frame of a pointer move and no button, the reader counted a
contact and began a touch.

**Why it lasted.** Every check of 2d762a6cb injected press, moves and
release. In that sequence the press opens the contact the gesture
needs, and the release frame ends the contacts. A pointer move with no
button was not injected before the change was pushed.

**Evidence** (OH image, tablet device, the same kind of move as the
pointer makes when it crosses the screen without a button pressed).

| kernel                                   | moves with no button | events logged by the input service        |
|------------------------------------------|----------------------|-------------------------------------------|
| tree of 2d762a6cb (boot ui30)            | 3                    | touch events, eventType 502 and 504       |
| with the fix (boot ui33)                 | 4                    | 3 pointer motion (eventType 401), no 50x  |

After the four moves, boot ui33, the swipe up of the touchscreen
round: the screen changes over 99.8 percent of its pixels to the home
screen, and the input service logs 43 touch events for it. The events
were counted after `hilog -r`, by `eventType`.

**Fix.** 00ee36bed: the node sends the marker only in a frame that
carries a contact. The frame that presses carries the latest position,
BTN_TOUCH and the marker; a frame with the button down carries the
position and the marker; the frame that releases carries BTN_TOUCH 0
and SYN_REPORT. Unit test `evdev touchscreen frames` reads the node's
queue after pointer events with the button up, down and released
(7 asserts). Gate: x86_64, riscv64 and aarch64 builds rc=0, x86_64
suite 2562/2562.

**Leftovers.**
1. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks.
2. The pointer events of row 2 are the tablet node's; the cursor of
   the image does not follow them (see the next entry).

## Ptrace round (2026-12-08): a peek request answered with the word

**Defect.** process/ptrace.rs: `PTRACE_PEEKTEXT`, `PTRACE_PEEKDATA` and
`PTRACE_PEEKUSER` answered with the word as the result of the system
call. The reference answers `put_user(word, data)`
(`generic_ptrace_peekdata` in ptrace.c, the x86 `ptrace_peekusr`): 0, or
EFAULT for a buffer that cannot be written.

**Why it lasted.** A probe that peeks a pointer or a small positive
integer sees the right number either way. The tracer's libc reads a
result in -4095..-1 as -errno, so only a word that is a small negative
number fails, and it fails as an errno: EPERM for -1, ENOENT for -2. A
debugger found it: the stack backtrace of the greeter's gnome-shell
(Ubuntu 24.04) stopped at 0x7fffffffd8a8, where the stack holds
0xffffffffffffff00.

**Fix.** Both request arms end in one function with the reference's
contract. The word is stored at the tracer's `data` address, range-checked
first, and the result is 0; a null buffer or one the store cannot write is
EFAULT; a word that cannot be read is EIO and the store is not tried.

Before and after, the same guest probe on one image (ten words, -1, -2,
-4095 and -4096 among them): 12 of 20 reads failed before; 10 of 10 words
come back through the data pointer after. A null buffer: the word before,
EFAULT after. gdb on the same stack: 54 lines before, 427 after (the
whole stack). LTP on the new kernel: ptrace01 4 of 4, ptrace02 1 of 1,
ptrace03 2 of 2, ptrace05 5 of 5, ptrace06 3 of 3 pass, 0 panics;
ptrace08, ptrace09 and ptrace10 are broken as before the change. The gdb
acceptance session passes: the stop at the image entry, a breakpoint, a
single step, a register write, the run to exit.

Unit tests: `tests/ptrace_peek.rs`, 5 asserts — ten words give 0 and are
stored as read at the buffer given; a null buffer is EFAULT and stores
nothing; a buffer the store cannot write is EFAULT; an unreadable word is
EIO. x86_64 suite 2555/2555 (2550 without this change); with the old
result put back 3 of the 5 fail (2552/2555). riscv64 build rc=0,
minimal-system boot regression 6 of 6, 0 panics. aarch64 build rc=0.
Compiler warnings: 1005 lines at 1027 sites before and after (59809f6b9
and this tree, the same features).

Performance: the peek path gains one range check and one store into user
memory per request. A functional fix, merged without the performance
tiers.

**Leftovers.**
1. Open: `PTRACE_GETFPREGS` and the `NT_FPREGSET` request answer EIO (gdb
   prints "Couldn't get floating point status").
2. Open: in one sequence the tracer is not told of a stop: attached as
   root to a process with children, on continue the tracee stops in
   ptrace_stop and the tracer's wait does not return.

## Memfd round (2026-12-08): a memfd's shared mappings were private copies

**Defect.** fs/memfd.rs: a memfd kept its content in the inode's buffer,
and mmap went through the private-copy fill of the generic file path.
Two MAP_SHARED mappings of one memfd were two copies, and a page never
written read whatever the buffer held.

**Why it lasted.** A memfd looked right through its descriptor: write,
read, ftruncate and the seals were all exercised by hand-written probes,
and none of them compared two mappings with each other. The program that
failed does compare them. libffi maps its closure memory twice from one
memfd, writable and executable; dlmalloc keeps the distance between the
two mappings in the last word of the data page and reads the same word
back through the executable mapping. It read zero, and libffi called
abort(). On this image libffi always takes this path: the service
manager mounts selinuxfs at boot, libffi reads that as "SELinux enabled"
and skips the single executable anonymous mapping it tries otherwise.

**How it was found.** The greeter's gnome-shell died with SIGABRT two
seconds into every start ("Session never registered", until gdm stopped
retrying). Under gdb the abort sat in dlmalloc's segment check inside
`ffi_closure_alloc`. The probe (`sharecheck2.py memfd`) mapped one
memfd twice and read through the second mapping what it had written
through the first: not there; the same probe on a file of `/dev/shm`:
there. So the tmpfs alias path was sound and the memfd storage was the
one outside it.

**Fix.** The reference's shape: `shmem_file_setup` makes a memfd as an
unlinked regular file of the kernel's internal tmpfs instance, mode
0777, seals on the shmem inode. The same here (3d00c8e8f, a3a0d84f4).
The file has the tmpfs file operations, so the fault paths map the same
page-cache frame into every shared mapping. The seals are the
reference's checks at the reference's places: ftruncate (F_SEAL_SHRINK,
F_SEAL_GROW), fchmod (F_SEAL_EXEC), write and fallocate (F_SEAL_WRITE,
F_SEAL_FUTURE_WRITE, F_SEAL_GROW), a new shared mapping (F_SEAL_WRITE,
F_SEAL_FUTURE_WRITE), and F_ADD_SEALS itself. Three behaviors changed
with it: F_GET_SEALS reports F_SEAL_SEAL for a memfd made without
MFD_ALLOW_SEALING (it reported 0), F_SEAL_WRITE alone no longer stops
ftruncate, and F_GET_SEALS and F_ADD_SEALS answer for every tmpfs
regular file.

Before and after, one image, one machine each (8 CPUs, KVM; 6faa71876
with the ptrace fix, and this tree):

| check | before | after |
|---|---|---|
| first word of a fresh memfd page through a shared mapping | 0xa408a0 | 0 |
| a word written through the data mapping, read through the second mapping | 0 | the word |
| last word through the second mapping (the libffi check) | 0 | the word |
| `ffi_closure_alloc(0x48)` in a plain process | SIGABRT | returns; one `rw-s` and one `r-xs` mapping |
| greeter's gnome-shell | SIGABRT at 2 s, in every attempt | loads its extensions, "Registering session with GDM" 1.5 s after start |

The session then ends at 197 s by another defect (leftover 1). The four
`reg_file_*_pub` re-exports in fs/file.rs, which only the old memfd
wrappers called, are gone.

Unit tests: `tests/memfd_shmem.rs`, 52 asserts through memfd_create,
fcntl, write, ftruncate and fallocate: what the descriptor is, that a
page never written reads as zero, what each seal stops and what it
leaves alone, the EBUSY check, the three creation flags, and the two
fcntl requests on a file that is not a memfd. The first run of the test
caught a wrong errno in the new code: the seal checks answered EACCES
(`Errno::PermissionDenied` is 13) where the reference answers EPERM.
x86_64 suite 2607/2607 (2555 without this change). The shared mappings
need user address space; the guest probe holds them.

**Leftovers.**
1. Open: the greeter session ends 197 s after boot. systemd-udevd's
   workers stay in epoll_wait on the add events of the boot, are killed
   at the 180 s event timeout, and the session closes 16 s later (the X
   server logs its input devices going away at 180.75 s). Reproduced
   with `udevadm trigger --action=add`: ten workers stay, `udevadm
   settle` times out. What they wait for is not found; the pipes of a
   spawned program do report their end through epoll (probe `epipe.py`,
   seven cases).
2. Open: a gdb attach to one of those workers does not return and leaves
   the debug shell without input.
3. Note: the reference counts an inode's shared mappings
   (i_mmap_writable) for the EBUSY check of F_SEAL_WRITE; here only the
   caller's address space is looked at. And mprotect making a read-only
   shared mapping writable is not refused under F_SEAL_FUTURE_WRITE
   (the reference clears VM_MAYWRITE).
4. Open: a memfd has no path here. readlink of /proc/self/fd/N shows
   `anon_inode` where the reference shows `/memfd:<name> (deleted)`,
   and the maps line shows device 00:00 and inode 0.
5. Note: a tmpfs page is a kernel-heap allocation that nothing reclaims,
   and a mapped page is held twice (the node's page and the cache
   frame). This is how `/dev/shm` already works; a memfd now costs the
   same.

## Mouse button round (2026-12-09): the button of a relative mouse opened
## a contact at (0, 0) on the touchscreen node (irqstack lane)

**Defect.** drivers/input/evdev.rs, the touchscreen node derived from
the pointer device. The node takes the position of a contact from the
last ABS_X and ABS_Y of the pointer. The boot script of the OH image
(`scripts/test/run-oh.sh`) passes a relative mouse since fecb2b980,
because the input service of the image moves its pointer from relative
motion only. A mouse reports no position, and the button of the mouse
is mirrored like the button of a tablet: every press opened a contact
at (0, 0) on the touchscreen node, beside the click that the pointer
node reports at the pointer.

**Why it lasted.** The checks of 00ee36bed ran with a tablet as the
pointer. The mouse came into the boot script the next day, and the
first run that swiped and clicked with it was a rehearsal of the
recording for the README. The defect and its fix were pushed together,
so main never carried it.

**Evidence.** Stock OH image, 8 CPUs, KVM, the mouse of `make oh-run`.
The trace point `input:evdev_read` with the filter `node == 66`
(event2, the touchscreen node): at the press the input service reads
`ABS_MT_POSITION_X 0`, `ABS_MT_POSITION_Y 0`, `BTN_TOUCH 1`,
`SYN_MT_REPORT`, `SYN_REPORT`; at the release `BTN_TOUCH 0`,
`SYN_REPORT`. One click reached the service from two nodes.

| tree | pointer | swipes up on the lock screen | clicks on the home screen and in the task list |
|---|---|---|---|
| 2fd60ef6e (boot fz1, scratch image) | mouse | 0 of 8 unlocked | stop working after the first |
| 2fd60ef6e, the mirror of the touchscreen node disabled (boot fz2, scratch image) | mouse | 1 of 1 unlocked | the task list and the clock application open |
| with the fix (boots reh2, reh3, and the recording of the README) | mouse | 1 of 1 unlocked each | the task list opens; the clock application opens from its card and from its icon on the home screen |

How the input service of the image joins a pointer node and a
touchscreen node is not measured; the rows are what was observed.

**Fix.** 104214ff7: a node derived from another carries what that one
reports. The button of the pointer reaches the touchscreen node only
after the pointer reported a position. Unit test `evdev touchscreen
frames` starts with the button of a pointer that reported no position
and expects nothing on the node. Gate on tree 38329b52f: x86_64,
riscv64 and aarch64 builds rc=0, x86_64 suite 2615/2615.

**Leftovers.**
1. Not run: the performance tiers (two VMs of another lane were up; the
   script refuses to start then) and the riscv64 and aarch64 boot
   checks.
2. With the mouse the touchscreen node is silent; the image makes the
   touches of the mouse itself, at its pointer.
3. Open: on one boot of five with the fix (a fast one: 13.6 s from the
   VM window to the lock screen, the swipe 7 s later) the home screen
   came up without its application icons and stayed so for the 160 s it
   was watched. The status bar and its clock were there. Of the four
   boots with icons, one was as fast and had the swipe 13 s after the
   lock screen, one had the lock screen 43 s after the window and the
   swipe 6 s later, and two did not log the time of the window.

## Udev round (2026-12-09): the device manager's workers never received their events

**Defect.** Two, both in sockets. net/netlink.rs: a socket created while
another socket of the same protocol already held its task's pid was
left out of the port id table and kept that pid as its port id, so a
unicast to the id reached the first socket of the task.
syscall/network.rs, syscall/io.rs and net/unix.rs: on an AF_UNIX socket
a receive of zero bytes answered 0 without looking at the queue, FIONREAD
answered 0 for every socket, and an accepted connection did not carry
its listener's SO_PASSCRED.

**Why it lasted.** Each of these requests has a wrong answer that a
single-socket probe accepts: 0 for "how long is the next message", 0
for "how many bytes are queued", success for a unicast to a port id.
The program that failed uses several sockets of one process and sends
from one to another.

**How it was found.** The greeter session ended 197 s after every boot
(leftover 1 of the memfd round). The X server logged its input devices
going away at 180.75 s, the device manager's event timeout; the
manager's log had "Worker [383] processing SEQNUM=26 killed" for eight
workers at 181.0 s. Those workers waited on their monitor sockets for
an event the manager had sent them. The manager sends it as a netlink
unicast to the port id getsockname reports for each worker's monitor. A
probe (one process, three sockets bound with nl_pid 0) showed all three
reporting 0x755, and a unicast to the second arriving at the first. On
the way there: `udevadm control --log-priority=debug` had no effect,
because the manager dropped every control message whose size probe
answered 0 and that carried no credentials.

**Fix.** The reference's shape. netlink_autobind (af_netlink.c): the
calling process's pid, or the first free negative id searched downward
from -4096; at a bind with nl_pid 0 and at the first send. Every queued
message carries its origin (NETLINK_CB: the sender's port id, the
destination group, the sender's credentials) and a receive reports it.
The rule of __unix_dgram_recvmsg for an empty buffer, unix_inq_len for
FIONREAD, unix_sock_inherit_flags and the stamp at send time for the
credentials (e9b7b1224, 76a193f8e, daf325a3f, db80dc310, 05a788aad).

Before and after, one image, one machine each (8 CPUs, KVM; 042e179ab
for the first two rows and the control channel, this tree):

| check | before | after |
|---|---|---|
| three sockets of one task bound with nl_pid 0 | 0x755, 0x755, 0x755 | 0x60d, -4097, -4098 |
| a unicast to the second is received by | the first | the second, with the sender's port id and credentials |
| `udevadm control --log-priority=debug`, then one trigger | no debug line | 52 debug lines |
| `udevadm settle --timeout=8` after boot | times out | rc 0 in 0 s |
| workers the manager killed at the 180 s event timeout | 8 | 0 |
| events "blocked by" an event of the same device, 181–183 s | 10 | 0 |

Unit tests: `tests/unix_msg_size.rs` through the recvfrom entry point
on datagram, seqpacket and stream sockets (the probe on an empty queue,
on one record, on two records, a zero-length record, what the probe
consumes, FIONREAD on each kind, a listening socket, and an accepted
connection with a message sent before the accept), and
`tests/netlink_portid.rs` through the create, bind, unicast and
multicast entry points (three sockets of one task, an unbound socket's
first send, a closed socket's id, a named bind and EADDRINUSE, and the
origin of a unicast and of a multicast). x86_64 suite 2705/2705 (2613
without these).

**Leftovers.**
1. Open: the greeter session still ends after boot, by the next defect.
   Every service with `PrivateUsers=yes` fails to start with 217/USER
   (upower, colord): the service manager sets the user namespace up
   through `/proc/<pid>/setgroups`, `gid_map` and `uid_map`, and procfs
   has no such files. gsd-power cannot get the power daemon (the D-Bus
   call times out after 25 s), dereferences the missing client and dies
   with signal 11, twice; the session manager declares the failure and
   logs the session out 91 s later. Reproduced twice, once with no probe
   running.
2. Open, in the same boot: avahi-daemon and gst-plugin-scan die with
   signal 11 (avahi at one address on every start, faulting on
   0x7ffffffff000); systemd-resolved does not listen on its UDP socket
   (ENOTTY from an ioctl); dev-mqueue.mount fails ("Mount process
   finished, but there is no mount"); systemd-timesyncd misses its
   watchdog once at 3 min; apport fails; each display-manager start
   leaves six sessions in state closing (its Wayland attempts).
3. Note: SCM_CREDENTIALS reports the sending thread's id where the
   reference reports the process's.
4. Note: a connected netlink socket that sends without an address does
   not use the peer connect() recorded; the port id table is not per
   network namespace; the negative search starts at -4096 every time
   where the reference picks a random start.
5. The memfd round's leftover 1 is closed by this round. Its leftover 2
   (a gdb attach to one of those workers does not return) can no longer
   be tried the same way, since no worker stays; the attach itself is
   not shown to be fixed.

## User namespace round (2026-12-09): the maps of a user namespace had no files

**Defect.** fs/procfs: /proc/[pid]/uid_map, gid_map and setgroups did
not exist, and every file in a task's /proc directory was owned by
root. process/ns.rs kept a user namespace as a name and a parent, with
no maps.

**Why it lasted.** A user namespace was never needed to boot to a
session: nothing in the boot path makes one, and the stub kept
`unshare(CLONE_NEWUSER)` from failing. The services that use one start
in parallel with the session and only fail on their own.

**How it was found.** After the udev round the greeter session still
ended, now 195 s after boot. The chain, from the journal: gsd-power
logged "Couldn't connect to proxy: Error calling StartServiceByName for
org.freedesktop.UPower: Timeout was reached", then used the missing
client and died with signal 11; twice, 50 s apart; the session manager
declared the failure in a required component and logged the session out
91 s later. upower.service failed with 217/USER and "Failed to set up
user namespacing: No such file or directory". `systemd-run` with one
sandboxing property at a time: `PrivateUsers=yes` alone fails, the
other properties pass. The service manager's `setup_private_users`
opens /proc/<child>/setgroups, gid_map and uid_map; procfs answered
ENOENT.

**Fix.** The reference's behavior (user_namespace.c): the maps of a
namespace and the rules of its files — written once, from the namespace
or from its parent; who may write what (new_idmap_permitted,
verify_root_map, cap_capable); the lower ids through the parent's map;
the setgroups file; setgroups(2) needing the gid map and the switch; the
display of a map. A task's directory and files take the task's
effective uid and gid while it is dumpable (proc_pid_make_inode)
(994ed1c27, 4ba97e397).

Before and after, one image, one machine each (8 CPUs, KVM; bf85a148e
and this tree):

| check | before | after |
|---|---|---|
| `systemd-run --wait -p PrivateUsers=yes true` | rc 217, "Failed to set up user namespacing: No such file or directory" | rc 0 |
| what that service reads in its own uid_map, gid_map, setgroups | no such files | `0 0 1`, `0 0 1`, `deny` |
| upower.service, colord.service | failed (217/USER) | active |
| gsd-power of the greeter | signal 11 twice, 50 s apart | up for the life of the session |
| greeter session | logged out 195 s after boot | alive at 38174 s |
| `unshare --user --map-root-user` as root | cannot open /proc/self/uid_map: No such file or directory | uid_map `0 0 1`, setgroups `deny` |
| owner of /proc/self/uid_map for the gdm user | root | gdm |

Unit tests: `tests/userns_map.rs`, 103 asserts on the parse, the
refusals in the reference's order, the permission rule for root, for
the owner of a namespace and for a nested namespace, the setgroups
file, the lookups and the display. The first run found a wrong
expectation in the test: a map of a nested namespace is written from
its parent, not from the grandparent — the code had it right. x86_64
suite 2809/2809 (2706 without this change).

**Leftovers.**
1. Open: a task that makes a user namespace is not given capabilities
   in it (set_cred_user_ns), and a task's capabilities are not bounded
   by its user namespace (cap_capable). A task can therefore write its
   own namespace's maps only with capabilities it already held: the
   service manager's setup works (the parent writes), and an
   unprivileged user's `unshare --map-root-user` is refused with EPERM
   at the uid map. The two belong in one change: granting the
   capabilities without bounding them would hand every user the whole
   system.
2. Note: ids are not translated through the maps. A task's credentials
   and a file's owner are those of the initial namespace everywhere;
   the maps are kept, checked and shown as the reference keeps them.
3. Note: /proc/[pid]/environ is 0444 here and 0400 in the reference;
   comm is read-only here and writable by its task there; the fd
   directory is 0555 here and 0500 there.
4. Open, in the same boot: the display never leaves the firmware's text
   screen (the screen is 720x400 with the boot banner; no mode is set on
   the GPU); avahi-daemon and gst-plugin-scan die with signal 11;
   systemd-resolved does not listen on its UDP socket (ENOTTY from an
   ioctl); dev-mqueue.mount fails; apport fails; each display-manager
   start leaves six sessions in state closing.
5. The udev round's leftover 1 is closed by this round.

## Owner id round (2026-12-09): an ext4 owner id above 65535 was read as
## its low half, and the launcher of the OH image came up without its
## application icons (irqstack lane)

**Defect.** fs/ext4/inode.rs and fs/ext4/namei.rs. The ext4 inode keeps
the owner id and the group id in two 16-bit halves each: `i_uid` and
`i_gid`, and `l_i_uid_high` and `l_i_gid_high` in osd2 (bytes 120 to
124 of the inode). The conversions between the disk form and the
in-memory form read and wrote the low half alone, a new file stored the
low half of its creator's ids, and chown stored the low half of the new
ids. The in-memory form held 16 bits too. A file owned by 20010013
reported the owner 21533, which is 20010013 mod 65536. The reference
reads and writes both halves (`__ext4_iget`, `ext4_fill_raw_inode`).

**Why it lasted.** Nothing in the suite, the probes or the images the
project builds owns a file with an id above 65535. The applications of
the OH image have ids of 20000000 and above (the id of an application
is the user id times 200000 plus its number; the launcher's is
20010013). The access check of a directory compares the caller's id
with the owner the filesystem reports, so the launcher was refused its
own directories, mode 0700 and 0770.

**Evidence.**
1. The bytes on the disk were right. `userdata.img`, inode 524669
   (`/data/app/el1/100/base/com.ohos.launcher`, a 0700 directory): bytes
   2 to 4 are `1d 54` and bytes 120 to 124 are `31 01 31 01`, owner and
   group 0x0131541d. e2fsprogs `debugfs` reports `User: 20010013`.
2. The image named both ids (tree c597da419, console boot): AMS
   `GenerateAbilityRequest end, app name: com.ohos.launcher ... uid:
   20010013`; BMS `path: /data/app/el1/100/database/com.ohos.launcher
   uid is not same, fileStat.uid:21533, bundleInfo.uid:20010013`;
   BMSInstalld `uid or gid are not same, uid:21533 vs 20010013`; the
   launcher `create dir /data/storage/el1/base/haps/phone_launcher/files
   failed, errno is 13`, `RdbStoreManager --> queryGridLayoutInfo
   error:{}`, `queryDesktopApplication error:{}`.
3. Boots of the scratch image on the console driver: 8 CPUs, KVM, the
   relative mouse, the swipe 8 s after the lock screen. A home screen
   counts as showing the icons when the first row of the home screen
   has more than 500 pixels brighter than 235 in every colour (the icon
   faces and labels). Every screenshot was judged again with this count.

| tree | boots that reached the home screen | with the application icons |
|---|---|---|
| c597da419 (ib1, ib2, ib4, ib5, ib7 to ib10, ic1 to ic3, it-2.5, it-7, it-15, it-30, it-60) | 17 | 1 (ib3) |
| with the fix (ow21 to ow25, ow27 to ow210, dg3, ld11 to ld16) | 16 | 15 |

4. With the fix the image logs no owner mismatch (boot dg2: 0 lines of
   `uid is not same` and of `uid or gid are not same`). The launcher's
   own errors changed: the mkdir failure with errno 13 and the failed
   database queries are gone, and `ls -ldn` in the guest reports the
   owner 20010013 for the two launcher directories. What the launcher
   still logs at level E (114 lines in boot dg5; 0 at level F) names
   other missing pieces: 35 times `Get overlay paths from bms failed`,
   15 times `open qos node failed, errno = 2`, 8 times a failed ashmem
   name, 8 times a missing resource, 3 times an empty result set of
   the settings provider.
5. The first count of the fixed tree said 0 of 9. The check then took
   three fixed pixels, one of them in the second row of the home screen;
   the launcher now puts four applications into the dock and leaves the
   second row empty, so the pixel fell on the wallpaper. The boots were
   right, the check was not.

**Fix.** 283ee89c8: the in-memory inode holds a 32-bit id, and
`Ext4InodeOnDisk::uid`, `gid`, `set_uid` and `set_gid` are the one
place that knows the halves; chown, create and both write paths go
through them. Suite test `ext4 owner ids above 65535` (19 checks): the
conversion, two inodes of the image as bytes, chown and create on the
root filesystem with the inode table slot read back as bytes, and the
inode allocator on its own.

**Leftovers.**
1. Open: boot ow25 (lock screen after 24 s, the slowest of the 16)
   showed a plain blue picture 20 s after the swipe, without icons and
   without the dock, and the kernel dumped the launcher (58 threads,
   the first eight in futex waits) in that boot. Who sent the signal is
   not looked up; a start of the launcher that ran into a timeout of
   the image is the guess.
2. The launcher lays the home screen out in two ways between boots
   before the fix (two rows and an empty dock on ib3; the dock alone on
   ib1), and in one way after it (one row of 7 and 4 in the dock). The
   layout comes from the launcher's database; which state of it selects
   the layout is not read.
3. Open: `errno is 13` is still in the log of the image after the fix
   (316 lines in boot dg5, 212 in boot dg6), all of the form
   `SqliteConnection: InnerOpen:db not exist errno is 13`, from three
   or four processes that are gone by the time the guest shell can
   look (their ids differ between the boots). Which processes and
   which databases is not looked up.
4. Open, not scanned: the first form of the new test held the
   reference of the current task across a file operation and the
   compiler could drop its change (coding standards, chapter 3, rule
   18). Whether kernel code outside the tests holds such a reference
   across a call that takes the reference again was not searched for.
5. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks. Gate on tree 483126146: x86_64, riscv64 and aarch64 builds
   rc=0, x86_64 suite 2828/2828 (86 lines skipped).

## Exec capability round (2026-12-09): a service of the OH image kept
## the full permitted set of root across its exec (irqstack lane)

**Defect.** syscall/process.rs, the branch of do_execve for a file that
carries neither the setuid nor the setgid bit; process/task.rs. The
exec kept the permitted set of the caller, made the effective set from
the permitted, the inheritable and the ambient set, and cleared the
ambient set. The reference computes the sets of the new program in
`cap_bprm_creds_from_file` (security/commoncap.c). For a file without
file capabilities the file's permitted and inheritable set are both
empty, so pP' = pA' (the bounding set and the inheritable set join when
the new effective or real id is 0 and SECBIT_NOROOT is off), pE' = pA'
(pP' when the new effective id is 0), pA' = pA, pI' = pI, and
SECBIT_KEEP_CAPS is cleared while its lock stays.

**Why it lasted.** The service manager of the OH image starts every
service the same way (`SetPerms` in init_common_service.c): the
keep-caps bit, the switch to the group and the id of the service, a
capset with the declared capabilities, the declared capabilities raised
into the ambient set, then the exec. A service that declares none
(distributeddata, uid 3012) comes to the exec with the permitted set it
had as root, and the exec let it keep that set. The images with the
other service manager never show it: systemd empties the sets before
the exec of an unprivileged service. No test started from a caller that
carries capabilities and ends as another id.

**Evidence.**
1. The probe on the debug disk (`captest`, a static x86_64 program),
   the same binary on both kernels, the same sequence: keep-caps,
   setgid(1000), setuid(3012), exec of the program again, then a capset
   that asks for every capability permitted and in effect. Boot of the
   scratch image on the console driver, 8 CPUs, KVM.

   | | c597da419 with the owner id fix | with the fix |
   |---|---|---|
   | before the exec, CapPrm / CapEff | 000001ffffffffff / 000001ffffffffff | the same |
   | after the exec, CapPrm / CapEff | 000001ffffffffff / 0 | 0 / 0 |
   | the capset | returns 0 | returns EPERM |
   | CapEff after the call | 000001ffffffffff | 0 |

2. The services of the image, read from /proc/[pid]/status in the
   guest (CapPrm, CapEff, CapInh):

   | service | uid | before the fix | with the fix |
   |---|---|---|---|
   | distributeddata | 3012 | 000001ffffffffff, 0, 0 | 0, 0, 0 |
   | foundation | 5523 | 0000000000080020, the same, the same | unchanged |
   | appspawn, storage_daemon | 0 | 000001ffffffffff, 000001ffffffffff, 0 | unchanged |
   | systemui, launcher | 10008, 20010013 | 0, 0, 0 | unchanged |
   | composer_host, render_service | 3036, 1003 | not read | 0000000000800000, the same, the same |

3. The services that declare capabilities keep them. The probe with the
   sequence of the service manager (keep-caps, setgid, setuid, capset of
   every set, 41 capabilities raised into the ambient set: 0 failures,
   exec): after the exec CapInh, CapPrm and CapEff are
   000001ffffffffff and the ambient set counts 41. Without the ambient
   step: CapInh is 000001ffffffffff and CapPrm and CapEff are 0. The
   inheritable set alone reaches nothing, as in the reference.
4. SECBIT_KEEP_CAPS is cleared by the exec and its lock stays: the
   shell of the image reads 0x20 after the fix where it read 0x30
   before.
5. Boots of the OH image with the fix: 3 of 3 on the console driver
   (cp11 to cp13) and 3 of 3 with make oh-run (sc1 to sc3) reached the
   home screen with its icons, and the three of make oh-run opened the
   clock application from its icon.
6. Ubuntu 24.04 (`ub2404.img`, 8 CPUs, KVM, 150 s), the same smoke on
   both kernels: no panic and no out-of-memory line on either; the same
   units fail on both (dev-mqueue.mount, systemd-resolved, avahi-daemon,
   snapd, snapd.seeded, apport, update-notifier-download); both reach
   graphical.target and the session of gdm; both show the fault of
   avahi-daemon at 0x7ffffffff000 (4 times before the fix, 7 after) and
   the fault of gst-plugin-scan at 0x2aaab16cd008. These faults are
   older than this change.

**Fix.** e8ae84220: `Cred::exec_capability_sets` holds the computation
for a file without file capabilities, the exec takes its two sets, and
the keep-caps bit is cleared. Suite test `capability sets after an exec`
(9 checks): a service without declared capabilities, one with two
declared, the inheritable set alone, the ambient set, root, root with a
capability dropped from the bounding set, real id 0 with another
effective id, SECBIT_NOROOT, and the caller left unchanged.

**Leftovers.**
1. Open: the setuid and setgid branch of the exec, the rules of capset
   (the reference lets the inheritable set grow to the old inheritable
   and permitted set and narrows the ambient set to permitted and
   inheritable), the trigger of the capability fixup of setuid and
   setgid, and PR_SET_KEEPCAPS (the reference sets the bit
   SECBIT_KEEP_CAPS, so PR_GET_SECUREBITS reports it; here only an
   internal flag is set) are not in the form of the reference.
2. Open: /proc/[pid]/status prints an empty Groups line for every task
   (the supplementary groups are set; `getgroups` in the guest reports
   them), has no CapAmb line, and prints a fixed Umask. This cost one
   wrong reading of the image during this round.
3. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks.

## Status file round (2026-12-09): /proc/[pid]/status printed fixed
## values and lacked the rows of the reference (irqstack lane)

**Defect.** fs/procfs/pid.rs. Four rows held a value that did not come
from the task: Umask was 0022, Groups was empty, TracerPid and Seccomp
were 0, for every task. Twelve rows of the reference were not printed:
CapAmb, NoNewPrivs, Seccomp_filters, NStgid, NSpid, NSpgid, NSsid,
VmPin, CoreDumping, THP_enabled, Cpus_allowed and Cpus_allowed_list.

**Why it lasted.** The suite pinned the order of the keys and the shape
of the values, and no test changed the task and read a row back. The
one time the wrong row was read it cost a wrong reading: during the
search for a refused open of the OH image the supplementary groups of a
service were taken for lost, while getgroups(2) in the guest reported
them.

**Evidence.**
1. distributeddata (uid 3012) on the image, read from the guest with
   the new file: `Umask:\t0002`, `Groups:\t2000 3009 3012 3822 1065 `
   (the five groups of its configuration), `NStgid:\t691`, `NSpid:\t691`,
   `NSpgid:\t1`, `NSsid:\t1`, `CapAmb:\t0000000000000000`,
   `NoNewPrivs:\t0`, `Seccomp_filters:\t0`, `Cpus_allowed:\t0000000f`,
   `Cpus_allowed_list:\t0-3` (4 CPUs in that boot). Before the change
   the file printed an empty Groups row for the same task.
2. The Groups row ends with one space, after the last group or alone
   when the task has none, as `task_state` prints it.
3. The first form of the new rows printed `NStgid:\t\t691`: the row
   value carried a tab of its own behind the tab of the renderer. The
   guest read showed it; the reference prints `NStgid:` and then one
   tab per namespace. The test now holds the one-tab form.

**Fix.** 0a926dcf2 reads the umask, the groups, the tracer and the
seccomp mode from the task; 4165ae59c prints the twelve rows (the pid
of the thread group and of the task in every pid namespace from the
initial one to the task's own; the affinity mask in the two forms of
the reference). Suite test `proc: the status file reports the values of
the task` (14 checks): each value changed on the task and read back,
the old file system table put back, the forms of a cpu mask; the key
order pin of tests/procfs.rs holds the rows of the reference.

**Leftovers.**
1. FDSize (64), SigQ (0/0), VmData, VmStk, VmExe and VmLib (0 kB) are
   still fixed values.
2. VmHWM, VmPTE, RssAnon, RssFile, RssShmem and the two Speculation rows
   are not printed: nothing counts the peak resident set or the bytes
   of the page tables, and Rux has no answer to give for the processor
   it runs on.
3. NSpgid and NSsid carry one number: a task of a child pid namespace
   has no number of its own namespace for its process group and its
   session here.
4. Not run: the performance tiers and the riscv64 and aarch64 boot
   checks. Gate on tree 4bea95a74: x86_64, riscv64 and aarch64 builds
   rc=0, x86_64 suite 2850/2850 (86 lines skipped).

## Access list round (2026-12-09): the access lists of POSIX were
## stored and never read (irqstack lane)

**Defect.** fs/xattr.rs, fs/permission.rs, fs/ext4. The two access
lists of POSIX live in the attributes `system.posix_acl_access` and
`system.posix_acl_default`. Here only the root user and CAP_FOWNER
could write them, nothing read them, ext4 read no attribute of the
disk at all, and every access was judged by the bits of the mode. The
database of an OH service is handed to the other services with the
lists (`SqliteUtils::SetDbDirGid` of the image), so the owner could
not hand it out, and the services it was handed to were refused.

**Why it lasted.** No test set a list and read its effect back, and no
probe looked at what a task that is not the owner is granted. The
attribute calls were tested for their error codes alone.

**Evidence.** The image, x86_64, KVM, the same script and the same
window on two kernels: before is main without the three commits below,
after is e5bec67b4.
1. The lines `SetAcl: Failed to write into file's xattr` in hilog by
   65 s of uptime: 261 before, 7 after. The 7 are settingsdata setting
   a list on a directory it does not own, which the reference refuses
   too.
2. The system calls that returned EACCES in the 12 s window from 52 s
   of uptime (tracefs, `raw_syscalls/sys_exit` with the filter `ret ==
   -13`): 101 before, 17 after.
3. The lines `SqliteConnection: InnerOpen:db not exist errno is 13` in
   hilog: 440 before, 147 after.
4. The guest probe `acltest` on /data (ext4), 29 checks, all pass:
   the owner sets both lists; a task outside is refused and a task of
   the group the list names is granted; a directory made in it keeps
   the mode asked for (0770, the umask apart) and takes both lists; a
   file made in it is narrowed to the default list (0666 asked for,
   0660 made) and takes the access list; after chmod 0700 the group
   the list names is refused; a task that is not the owner gets EPERM;
   a list that is the mode is not kept and its bits become the mode.

**Fix.** 41f48b8d3 reads the attributes of an ext4 inode from the disk,
in the inode and in the attribute block. e55562fc2 is the list
(fs/posix_acl.rs): the rules of the reference for writing it, the
judgement of a task that is not the owner by the list before the bits
of the group, and chmod keeping the list in step. e5bec67b4 gives an
inode made in a directory the default list of the directory. Suite:
2940 tests, 74 of them new (`fs: the access control lists of POSIX`
and `fs: the access control lists of POSIX in the VFS`). An inode
without a list pays one atomic read on a permission check
(`Inode.has_acl`).

**Leftovers.**
1. A list a task sets is in the memory of the inode. ext4 does not
   write it to the disk yet, and the inode cache holds 1024 inodes: on
   the image a directory is evicted and read back without its list
   during the boot. Most of the 147 lines left come from there. The
   write side is the next change of the lane.
2. The ids in a list are not mapped through a user namespace.
3. Seen before and after the change, not from it: on the tmpfs of /dev
   a directory made by uid 3057 comes out owned by 0 with the time
   stamp 0, while the same step on ext4 gives 3057.
4. Not run: the performance tiers. The permission check was split in
   three (capabilities, list, bits of the mode) and the callers that
   passed the bits alone pass the inode now; the `pbench` rows of the
   fs group have to be read against the baseline. Gate on tree
   e5bec67b4: x86_64, riscv64 and aarch64 builds rc=0, x86_64 suite
   2940/2940.

## Ubuntu desktop round (2026-12-09/10): the login screen took no
## keyboard, no pointer was drawn, and a login could stop the machine

**Defects.** All on the x86_64 Ubuntu 24.04 image, 8 CPUs, KVM.

1. drivers/input/evdev.rs: one event ring per node, and a read took one
   event out of it. systemd-logind reads every device that carries the
   power keys, so it took each key event of the display manager's X
   server.
2. drivers/drm: SETCRTC looked at the mode and answered 0; DIRTYFB was
   not implemented. The X server, without glamor, sets the mode once and
   shows every later frame through DIRTYFB: nothing after the first
   frame reached the display.
3. kernel/src/fs/sysfs.rs: an attribute's content was taken once at the
   open and a poll answered "changed" on the first call and never again.
4. ipc/sysv_shm.rs: IPC_RMID hid a shared memory segment's id at once,
   where the reference marks a segment that is still attached. GTK
   removes the id right after attaching and hands it to the X server.
5. fs/ext4/mod.rs: a truncate to the file's live size wrote a lagging
   inode-table copy back and regressed the stored size; the next flush
   discarded the pages past it. Data loss, in safe code: a logic error
   over three copies of one value, not a memory error. SQLite ends each
   WAL checkpoint with such a truncate; 8 of 8 runs lost the tail, every
   call returning 0.
6. fs/pty.rs: TIOCPKT and the flow control of a terminal were not
   implemented (ENOTTY), and the slave of a pair was a node the kernel
   made in /dev instead of a node of the devpts instance. The terminal
   emulator of GNOME sets packet mode right after posix_openpt and
   gave the terminal up; grantpt() then failed on the empty instance.
7. drivers/input/evdev.rs: a "VirtIO Touchscreen" node repeated every
   pointer move as a touch. The reference has a touchscreen only where
   the hardware is one. The login screen opened the on-screen keyboard
   on a focused field and at times took no click.
8. drivers/drm: the two cursor calls answered ENOTTY. The clicks landed
   where the user could not see them.
9. process/exit.rs: the wake of the threads blocked in wait4 walked the
   thread ring under the process tree lock, and the softirq that
   re-arms a deferred parent notification reached it. A task interrupted
   while holding the lock saw its own CPU spin on it until reboot.

**Why they lasted.** The OH image runs none of these paths: no service
manager polling sysfs, no X server on a ShadowFB, no terminal emulator in
packet mode, no GTK 4 client sharing memory with the server, no second
reader of the keyboard node.

**How they were found.** The debug shell on the serial console with a
script channel; input through the machine-protocol socket with
screendumps; the X server's own log; the kernel's DEADLOCK lines and
the preempt count in the RCU stall report; a breakpoint on the ioctl
handler through the debug stub; a guest probe issuing the same calls.
For 9, a stress that crashes multi-threaded processes while processes
and threads churn (`run/rec/stress.sh` in the lane): 18 s into it the
unfixed tree was wedged, with the holder CPU named by the lock word and
waiting at `wake_group_chldexit` on its own CPU.

**Fixes.** One commit each, the behavior of the reference: the reader
state of an event node per open file description; a modeset that shows
the framebuffer and DIRTYFB that shows the rectangles it names; an
attribute read on a read from the start, with the notification count
per description; a removed segment that lives until its last
attachment; a shortcut that checks every copy of the state; packet mode
and the flow control of pty.c and n_tty.c; the slave nodes of devpts
(devpts_acquire, devpts_pty_new, devpts_pty_kill, the mount options);
the touchscreen node behind `virtio_input.touch_twin=1`; the cursor
calls as updates of the CRTC's cursor plane; one child-exit wait queue
per thread group, in the signal structure.

Before and after, one image and one machine (8 CPUs, KVM):

| check | before | after |
|---|---|---|
| keyboard at the login screen | no key reached the display manager's X server | the password typed through the machine protocol logs in |
| screen after the display manager starts | the boot framebuffer | the login screen, 1280x800 |
| terminal of the desktop | "Failed to open PTY: Inappropriate ioctl for device"; then grantpt() failed on the empty instance | a shell: `uname -a`, `free -h` print |
| pointer | none: both cursor calls ENOTTY | the arrow of the image's theme, following the moves |
| on-screen keyboard at the login screen | opened when a field was focused | not opened in 6 logins |
| crash-and-churn stress of 240 s | deadlocked 18 s in | ran to its end, no deadlock line, no panic |
| truncate to the current size after an extending write | tail lost, 8 of 8 runs | unit test keeps the pages (image-level run not measured) |

Not measured for this round: the performance tiers. These are
functional fixes; the paths they touch (the event read, the exit
notification, the pointer move) are not among the gated domains, and no
number is claimed for them. One change removes work: waking the waiters
of wait4 no longer walks the thread ring under the tree lock.

Unit tests, x86_64 suite 3092/3092 (2961 before the round):

| test | asserts |
|---|---|
| `evdev client queues` (tests/evdev_clients.rs) | 4 |
| `drm damage rectangles` (tests/drm_damage.rs) | 18 |
| `sysfs attribute reads and notifications` | 19 |
| `ipc shm remove` | 13 |
| `ext4 truncate to the current size` | 9 |
| `pty packet mode` | 45 |
| `pty devpts` | 18 |
| `the child-exit wait queue of a thread group` | 5 |

**Leftovers.**
1. Open: GTK 4 applications starting from the overview were still not
   on screen after fix 4; the X server's answer to their first shared
   memory image is not verified on the image.
2. Open: avahi-daemon and gst-plugin-scan die with signal 11 at each
   session start, and the crash reporter of the image shows a dialog
   for them.
3. Open: the cursor plane is not in the plane list; a client that
   commits it atomically (a Wayland compositor) finds no plane.
4. Note: the boot mounts devpts at /dev/pts because the minimal systems
   have no init that mounts anything; the reference leaves it to init.
5. Open: the display manager fails six session registrations in a row
   at boot; a login screen left alone for a long time took no typing.

## Initial stack round (2026-12-10): the exec initial stack diverged
## from the reference's layout, and no dynamically linked program of the
## Ubuntu desktop could start (port-fixes lane)

Three defects of the exec initial stack, all fixes in 2f5ddf1cb, f9f118848
and d31b55d26, pushed to main the same morning.

1. The strings were padded to 8 bytes each and placed with the
   environment below the arguments; the vector, the random bytes and the
   platform string were counted down from the strings. The reference's
   create_elf_tables packs the strings (argv lowest, the environment
   above, the file name highest) and puts the vector right above the
   lists of pointers. Consequences: avahi-daemon computed its in-place
   title room as a negative length and cleared the memory through the
   top of the stack (SIGSEGV every boot); the loader walked the lists,
   landed a byte early on the vector, kept its default AT_ENTRY of its
   own entry point, decided it had been run as a command, and answered
   "missing program name" to every dynamically linked program (systemd,
   dash, the whole GNOME session).
2. AT_PHDR was 0 for every static executable (the table search was
   confined to the interpreter branch). musl's __init_tls walks the
   table through AT_PHDR at startup; the static /bin/sh of the riscv64
   minimal system took a null dereference in its first loop, found by
   the riscv64 boot regression of the gate.
3. /proc/[pid]/stat field 28 (startstack) reported 0.

Evidence of the shape: the full auxiliary vector of an exec was dumped
over the serial console and compared against the reference's
create_elf_tables line by line; the loader's own source
(dl-sysdep.c, dl-parse_auxv.h) names the default of AT_ENTRY and the
linear walk that finds the vector.

Before/after on the Ubuntu 24.04 desktop: avahi-daemon SIGSEGV 2 per
boot -> 0; dynamically linked programs starting: none -> systemd to
graphical.target, the greeter drawn, a session logged in to the welcome
wizard (screenshots in the lane's run/). The riscv64 minimal system
boots to its shell, zero panics. The unit suite is 3098/3098 (3092
before the round), including tests/exec_stack.rs, 5 asserts over the
packing, the title room, the vector-above-lists invariant, the entry sp
alignment and the size bound over argument shapes up to 300.

Method note recorded for the future: an emulator serial socket with
`wait=off` drops every byte written before a reader connects. The whole
boot output of these virtual machines (including panic reports) is
inside that window; several hours were spent chasing a phantom "no
output at all" before the boot script was switched to `wait=on`, which
holds the guest until the reader is connected. Every boot used for
forensics must start its serial reader first.

**Leftovers.**
1. `/proc/sys/kernel/core_pattern` rejects pipe handlers (apport's
   `--start` write fails, its service fails, and the crash dialog of the
   desktop comes from the old report files in /var/crash). Supporting
   them needs a usermodehelper, which the kernel does not have yet.
2. gst-plugin-scan still SIGSEGVs at a fixed address of its own text
   (present before this round, independent of the layout).
3. ldconfig, a static-PIE binary, faults in its TLS bootstrap
   (independent of the layout).

## Stale read-only leaf round (2026-12-10): a helper heap write hit a
## read-only PTE whose VMA still said rw (port-fixes lane)

The gstreamer plugin-scanner helper died on its first heap store every
GNOME session: `Permission denied` page fault, cr2 in an anonymous
mapping whose VMA read `rw`, leaf PTE `Present|User|Accessed|Dirty|RO`
with no COW marker — the VMA and the page table disagreed, and the
fault handler sided with the PTE (`PermissionDenied`) instead of the
VMA. The reference re-presents the leaf with the VMA's permissions in
this case (`handle_pte_fault` -> `do_wp_page` / `wp_page_reuse`).
Reproduction: any uid=1000 process spawning the scanner helper with a
cleared registry cache (`GST_REGISTRY_FORK=yes gst-launch ...`) faults
on the first store; the same command as root never faults (different
heap layout). gdb itself faults the same way under uid=1000, which
also blocked the usual live-debugging route — the fix plus the new
VMA/PTE fault report were used instead.

Fix (arch/unsafe.rs, x86_64 `handle_mm_fault` already-mapped arm): a
store fault on a leaf without the write bit, where the covering VMA is
writable and private, restores the write bit from the VMA (`wp_page_reuse`
parity), flushes, and retries — instead of killing the task. The USEGV
report now also prints the faulting leaf PTE and the covering VMA line
(the riscv64 fault path already printed the VMA).

Boot evidence: with the fix, the GNOME session reaches the welcome
wizard on the Ubuntu 24.04 desktop with zero `USEGV` reports from
`gst-plugin-scanner` (the unfixed kernel faults on the same session
every time); `gst-inspect-1.0` lists 114 plugins / 609 features; the
scanner helper spawned by `gst-launch` exits rc=0 as uid=1000.

**Leftovers.** The trigger that originally stripped the write bit is
still unidentified (a protection change that dropped W and the COW
marker without the VMA following — the stale state is recreated each
session before the first store). The restore makes the fault benign,
but finding and fixing the writer is the real closure; the new
`segv leaf pte` print gives every future occurrence the evidence for
free.


## W2 false-alarm investigation round (2026-12-11): the relL panic on
## the lane branch traced to the already-linked race; main's funnel
## already supersedes the fix

Evidence: relL (lane branch, full systemd boot) panicked
`W2-WAKE-REFUSED-SLEEPING` on a snapd thread during
`kill_other_threads` sibling SIGKILLs; the panic's own anatomy showed
`se.on_rq=false` with `state=RUNNING claim=1 on_cpu=true` at the
unlocked re-read — a racing waker had linked and started the target
microseconds after the funnel's locked read. On the lane branch the
guard panicked on this benign already-linked refusal; the investigation
round first shipped an ALREADY_LINKED verdict split on the lane, then
the merge reconciliation found that main's evolved funnel already
handles the shape end-to-end: on a refused insert,
`ensure_linked_locked` reports a physically-linked target, the funnel
sets RUNNING and reports the wake delivered, and the caller-side W2
panic is unreachable for the race. No change to main was needed; the
lane's split is superseded. relS (the round's boot) passed the same
window with zero W2 reports on main's funnel.

## mprotect reference-parity round (2026-12-11): len==0 is a no-op
## success and PAGE_ALIGN precedes the range math

Evidence: the reference `do_mprotect_pkey` (mm/mprotect.c) returns 0
for len==0 and rounds the length up before any boundary math; the old
code returned EINVAL for len==0 and split VMAs at the raw unaligned
end while the PTE rewrite rounded its walk up — one syscall
disagreeing with itself about its own range.

Fix (syscall/memory.rs): addr-unaligned stays EINVAL, len==0 returns
0, the length is page-rounded once (align overflow ENOMEM, as in the
reference), and every downstream consumer (USER_END bound, coverage
walk, EACCES scan, PTE rewrite, VMA surgery) uses the aligned length.
Unit test 8a (tests/mem_mmap.rs) pins both behaviors.

## Unconditional FS-base install round (2026-12-11): the switch-in
## cached-mirror skip started fork+exec children on the wrong TLS

Evidence: the stab-r2 monkey run (Ubuntu 24.04 desktop, merged main
release kernel) caught fork+exec'd children — dash subshells and dd —
crashing at `segfault at 0x28` (NULL pointer + 0x28 offset) in the
loader's first fs-relative access, intermittently, at fixed instruction
addresses (0x2aaaaab00764 in the loader, 0x555555560976 in dd), with
the kernel confirming `segv vma[0x28]: unmapped`.

Root cause: the __switch_to FS install skipped the write when the
incoming task's cached fs_base equaled the outgoing task's, assuming
the mirror always equals the live MSR. The mirror has a mirror-only
writer: fork's CLONE_SETTLS arm (set_user_tls) stores the child's TLS
in the mirror of a task that has not run yet, deferring the MSR write
to the first switch-in "when it differs". Any window where the mirror
matches the outgoing task's mirror while the MSR holds that outgoing
TLS starts the child on the wrong TLS.

Fix (arch/unsafe.rs): the FS base installs UNCONDITIONALLY on every
switch-in (one wrfsbase with FSGSBASE, one wrmsr without) — the
reference's __switch_to parity. The class is eliminated by
construction; the per-switch cost is one instruction. The stab-r3 run
on the fixed kernel (this round's verification) shows zero segfaults
through the full desktop boot and monkey window.

## Dentry reclaim round (2026-12-12): a directory walk could exhaust
## the kernel heap

Evidence: the stock OH boot (release kernel, the unchanged images of
the image store, `scripts/test/run-oh.sh <dir> console`) died about
150,000 files into init's restorecon walk: `ALLOCTHROW heap: ... free=0K`,
pid 1 killed by the allocation-failure path. Every looked-up path left
a dentry in its parent's child map for the life of the boot, and every
dentry held its inode in the inode cache. The reproducer
(`scripts/test/walkprobe_boot.py`, probe `test/walkprobe.c` from the
probe archive: 4000 directories x 100 files, three passes of
fts walk with fstatat and lgetxattr) killed pid 1 after its first pass
on the kernel before the round and completes on the kernel after it:
404,000 entries per pass, no stat error, no wrong inode number, no
xattr error, no allocation failure. Report:
`docs/test/2026-12-12-oh-boot-stock-image-bisect.md`.

Safety properties landed (each in the reference's shape):

1. **The kernel heap has a reclaim engine.** Watermarks (min / low /
   high), kswapd's pass over the heap, direct reclaim where sleeping
   is allowed. A cache a caller can fill without bound (the dentry
   tree) now gives memory back instead of ending the boot.
2. **Allocations that cannot reclaim have a reserve.** The band above
   the min watermark is what a task under a spinlock allocates from;
   a task that can reclaim puts the heap back above it before it goes
   on. Without it the reproducer's three passes completed and pid 1
   was still lost, to a 280-byte node allocated under the page cache
   lock with the heap at 0 K free.
3. **The reclaim pass allocates nothing and reads no disk.** The
   ext4 inode destructor no longer reads the inode block (it used to,
   from a destructor the pass runs): `vfs_unlink` marks an inode whose
   last link went, and only a marked inode is freed by the destructor.
4. **Room and use are one critical section.** A push under the dentry
   reclaim list's lock finds its room in the same critical section;
   the storage it lacks is added outside the lock, in 16 KiB chunks.
5. **The unsafe count of the kernel did not grow.** Compared with the
   base by code (`scripts/unsafe_census.py` on both trees, regions
   matched by file, function and text): 1666 regions before, 1672
   after; the six new ones are the test's own descriptor closes in
   `tests/dentry_reclaim.rs`, none was removed, none was added outside
   `tests/`. The gate's own count (`scripts/unsafe_gate.py --diff
   a61cfa6e4`) is 16 new region ids, 0 without a ledger row: the six,
   and ten that are the same code at other lines.

Defects of the first versions, all in safe code, none a corruption,
each ended by an assertion, a panic or a failing test: the list as one
doubling array (a 4 MiB contiguous request with 58 MiB free in 16 KiB
blocks), a first chunked queue that reported the missing chunk and not
the missing room for it, a put-back without a room check on a full
queue, a count left behind by a dying task (the list reserved forever
on an empty queue), a deferred drain read as an empty cache, an order
that underflowed in a trace event. The taxonomy's claim holds: safe
code produced loud, bounded failures.

Tests that pin the properties (all in `kernel/src/tests/`):
`heap_reclaim.rs` (the free count is the bitmap's population and the
free lists' census; the watermarks; the band rule: a task-context
allocation out of the band runs one pass, one under a spinlock none),
`dentry_reclaim.rs` (the chunked list; an unused tree leaves and every
path resolves again with its inode number; an open file's and a mount
point's dentries stay; a tmpfs file keeps its content, mode and number
across the reclaim; a socket bound to a path is reached again after its
dentry's reclaim), `small_alloc.rs` (the doubly linked page lists).
The reproducer's concurrent phase: two runs, 23 million lookups by seven
threads while the pass removed 3.5 million dentries, no mismatch.

Performance, the final kernel against the base `a61cfa6e4` on the
same host (medians, µs; every row and band is in the report).

- pbench, release kernels: null call 0.050 on both; context switch
  0.160 against 0.145; stat 0.371 on both; pipe round trip 0.210 on
  both; fork + exec 78.0 against 108.1; mkdir + rmdir 39.0 against
  138.5 (the ext4 inode destructor no longer reads the inode block);
  unlink 9.56 against 23.7.
- What it costs: open + close 0.761 against 0.691 and open + cached
  read + close 1.052 against 0.942, the same in three pairs of boots
  (a close calls `icache_release`, which takes the inode cache's lock
  and finds the entry still held); write + fsync 6467 against 5957,
  within what two boots of one kernel differ by on that row (12
  percent) and not attributed.
- The reproducer's pass: 4.1 to 4.9 s, against 6.1 to 6.7 s with the
  slab path's page-cache shrink still in place (two runs each).
- Tier 1, two boots of each kernel on the stock OH image: a read 396
  and 452 ns against 5852 and 6457 on the base kernel, whose `kmalloc`
  shrinks the page cache whenever a cache runs dry and whose first
  boot stalled in that shrink (`DEADLOCK: spinlock stuck`, a task
  dump, an NMI backtrace request, 27 percent idle in the window,
  against 93.9 and 97.0). Null call 62 and 73 against 72 and 67 ns,
  clock_gettime 86 and 82 against 91 and 82, write 71 and 76 against
  68 and 68, nanosleep p99 1.06 against 1.29 and 2.15 ms; tick 99.5
  on both; no deadlock report, no task dump on the final kernel.

## Re-landing round (2026-12-12/13): a revert of a merge had taken
## thirteen fixes and instrument removals out of main's tree (irqstack
## lane)

Evidence: `7701d9924` reverted a merge of origin/main into the
panic-restore line. A revert of a merge restores the first parent's
tree, so the thirteen commits the merge had brought in stayed in
main's history and left its tree. The boots and the unit suites of
that tree were green (3203 and 3318 tests, the stock OH boot at the
lock screen). What they did not reach: the LTP list stopped after 473
of 1795 tests with two kernel panics, `SCHEDULE-HOLDOUT ...
(clamped)`, then `PREEMPT-UNDERFLOW`, then `spinlock released by
non-holder: HOLDER-MIGRATED` on `LOOPS[0].file` while a test formatted
a loop device; PASS 264 against 294 on the same tests the day before.
Report: `docs/test/2026-12-12-revert-dropped-cleanup-line.md`.

What is back, the commits in their original order on `c771c20f3`:

1. **A raw-lock bracket left open across a sleep stops the machine at
   its producer.** `schedule()` entered with a preempt-count base
   above zero panics and names the sleeping site. The clamp it carried
   (`preempt_count_repair`) destroyed the open bracket for every later
   task on the CPU, whose paired unlock then underflowed: the
   fanotify, ftruncate and fallocate wedge family. The clamp was a
   self-heal on a per-CPU count, where the reference's per-task clamp
   has no counterpart.
2. **The loop driver's spinlock no longer spans the backing file's
   I/O.** The binding is cloned out under the lock. The panic above
   was this lock, held across a write that slept.
3. **A deep orphaned dentry chain drops iteratively**, through a
   worklist instead of one stack frame per level (open14 and openat03
   double faulted on small stacks).
4. **Less code in the hot paths, none of it a mechanism the reference
   has.** 8484 lines removed and 2005 added over 24 files: the census
   decoders, the budgeted hunt writers, the stall reporters and their
   healer, the mutex anti-starve timer, the sleepsnap and socksnap
   drivers are gone (`sync/futex.rs` 6026 to 2735 lines,
   `ipc/binder.rs` 10408 to 8291).

Measured after the re-landing, the kernel before it in brackets (one
boot of each; the kernel before it is main with the dentry reclaim
round and without the cleanup line): unit suites 3206 (3203) and 3321
(3318); the LTP list of 1795 tests with 0 kernel panics (2 in the
first 473), PASS 1095 (1097 on 2026-12-11; the three that differ are
older defects, each rerun alone on three kernels); pbench, debug
kernels, in µs: null call 0.050 (0.050), clock_gettime 0.070 (0.070),
context switch 0.235 (0.240), fork + exec 84.9 (86.2), fork + exit
46.5 (49.5), append 0.731 (0.902), open + close 0.721 (0.862), open +
cached read + close 1.042 (1.122), mkdir + rmdir 41.5 (57.0), unlink
11.2 (13.8), write + fsync 6685 (6825), sleep of 1 ms 3.52 (4.43): no
row slower, the largest gain 27 percent (mkdir + rmdir). Tier 1 on
three boots of the stock OH image: idle share 96.9 and 95.9 in two,
90.3 in one, the control boot of the kernel before it 92.3; the first
boot had less going on in its window (0.05 forks per second against
0.07); context switches 2957 to 3035 per second (2919); the syscall
row is out of band on both kernels (the trace ring overruns; a defect
of the tool, open). The stock OH boot of 1800 s on the release kernel reached the lock screen and still showed it at 1798 s (no allocation failure, no panic, no deadlock report, one hard-lockup report at 120 s in `kmalloc` under `epoll_wait` that ended by itself: open, with the report).

The two shared memory defects the LTP list showed on the way, both
older than the dentry reclaim round, are the next round.

## cgroup and mlock round (2026-12-13): the cgroup files did what no
## one had asked for, and the populate loop of mlock could not end
## (ltp-fixes lane)

Evidence: three tests of the LTP list ended in a stack overflow in
every scan (`cgroup_core01` to `cgroup_core03`, rc 139, about 18700
levels of recursion), and `oom01` hung in its mlock stage until the
harness killed it at 30 s, with the memory still taken for the tests
behind it (`oom02` to `oom04` could not fork; in one scan 22 tests
more). Without the populate fix, two boots of 37 lost pid 1 during
that test and sat for 240 s; with it, none of 19. Report:
`docs/test/2026-12-13-cgroup-procs-cgroup-kill-mlock-populate.md`.

What is fixed, the commits from `0ecec029e` to `7ddc68a06`:

1. **The cgroup files follow the reference.** A write of 0 to
   `cgroup.procs` is the writing task (`cgroup_procs_write_start`),
   not whatever the pid hash holds under 0: here a per-CPU idle task,
   which made the cgroup impossible to remove. `cgroup.kill` takes 1
   and SIGKILLs the members of the cgroup and of its descendants
   (`cgroup_kill_write`, `__cgroup_kill`). The number is read with
   `kstrtoint(strstrip(buf), 0)`: base 0, EINVAL, ERANGE. A migration
   is judged in `cgroup_procs_write_permission` and `cgroup_may_write`
   with `file->f_cred`: the task that opened the file must be allowed
   to write the `cgroup.procs` of the common ancestor. Before, any task
   that could write the file moved any pid into any cgroup.
2. **A syscall that faults pages in a loop answers with its result.**
   The populate pass of `mlock()` dropped what `handle_mm_fault`
   returned and never looked at the pending signals: with the last
   page gone it faulted the same address down the reclaim slow path
   for as long as the caller lived (19322 runs of the deep pre-OOM
   drain in one boot, 0 pages freed), and the OOM killer was never
   asked. It follows `__get_user_pages` now: the errno of the first
   failed fault, EINTR on a pending fatal signal, the OOM decision of
   the trap layer on an OOM fault, `cond_resched()` per page.

Neither is a memory-corruption defect. Both are a path that went on
where the reference stops, found by tests of the list and fixed at the
producer. The safety property added is a permission one: a privileged
task no longer migrates through a file a lesser task opened.

Measured after the round, the kernel before it in brackets; the
kernel before is main `6c8f49e14`, built in a worktree of its own and
run in the same hour:

- Unit suites 3215 (3206) on x86_64 and 3330 (3321) on riscv64; nine
  tests were added.
- The LTP list of 1795 tests: PASS 1097 (1097), CRASH 26 (33), FAIL
  186 (182); no kernel panic, no boot lost. Five tests are reported
  worse, each run alone twice in boots of their own on both kernels:
  `getrusage04` fails in about half of the runs on either, `select02`
  is a timing check that fails on either, `kmsg01` fails on both,
  `renameat01` and `send02` answer as before when run alone.
- Tier 1 on the release kernel: 25 of 26 rows in band: idle share
  96.5, tick 100 per second on both CPUs, context switches 2912 per
  second, reclaim 0, free memory 1592 MB; null 70 ns, clock_gettime
  88 ns, read 417 ns, write 74 ns, nanosleep of 1 ms p99 1.062 ms. The
  syscall-rate row reads 3723 against 7067 ± 1413: the tool's ring
  overruns (35,185 records dropped), the defect recorded on 2026-12-12.
- pbench, two boards each, interleaved: null 0.050 (0.050), clock_gettime
  0.070 (0.070), context switch 0.235 (0.235), fork + exec 87.1
  (86.8), fork + exit 47.5 (48.5), open + close 0.766 (0.807), open +
  cached read + close 1.187 (1.142), append 0.766 (0.741), mkdir +
  rmdir 49.9 (44.7), unlink 11.4 (12.4), write + fsync 5912 (6248),
  sleep of 1 ms 3.600 (3.588). No row outside ± 12 percent; mkdir +
  rmdir is the row on the slow side, and the same image read 55.5 and
  50.3 in two boards of one evening.
- `oom01` alone in a boot: three OOM kills at 5.17, 7.22 and 9.14 s,
  rc 0.

Open after the round, all on main before it: pid 1 of a guest can die
in the OOM path (two boots, mechanism not established); on x86_64 a
power off parks the calling CPU and the guest runs on; with 8 vCPUs
the NMI watchdog reports its own sender threads as hard-locked after
the tests of a scan are over; `CLONE_NEWCGROUP` is accepted as a
no-op.

## Fork and swap round (2026-12-13): a fork dropped every page that was
## in swap (ltp-fixes lane)

Evidence: a reproducer fills 512 pages with a pattern and builds an
environment on the heap, waits 70 s, runs LTP `oom01` to swap its cold
pages out, and forks without touching anything itself. The child found
512 of 512 pages wrong and 0 environment variables where the parent had
15; the parent's own pages were intact. In the LTP list the same defect
ran under another name: the scan runner is pid 1 of the guest, `oom01`
swaps its heap out, and every test it starts afterwards is a fork of it
with an empty environment. `ptrace06` failed behind `oom01` in four
runs of four and passed in two runs of two without it; `open12`
(`Couldn't find 'mkfs.ext2' in $PATH`) and `openat02` (`execlp()
failed`) sat behind it in the full list. Report:
`docs/test/2026-12-13-fork-inherits-swap-entries.md`.

What is fixed, the commits `bb66ad0c7` and `a0c8b2ebc`:

1. **The child inherits the swap entries of its parent.**
   `copy_page_table_cow` passed over every entry that was not present,
   on three architectures. It is the reference's
   `copy_nonpresent_pte()` for a swap entry now: the child's entry is
   the parent's, and `swap_duplicate()` takes the reference on the
   slot. An entry whose slot carries no reference is stale, and the
   fork fails instead of installing it.
2. **A slot counts its references**, as `swap_map[]` does: the
   allocation carries the first, each further page-table entry that
   names the slot takes one, the last release frees it. Before, the
   first release freed the slot under whoever else held the entry. The
   swap-out of a page mapped in several places counts one reference
   per entry it replaced, and its partial case writes the page before
   the entries it replaced can read the slot.

Where the defect lived: in the three page-table walkers that copy
(`arch/x86_64/mm/mm_ops.rs`, `arch/aarch64/mm/mm_ops.rs`,
`arch/unsafe.rs` of riscv64), one line of logic in each, which went on
past an entry that is not present without asking what it names. The
access to the tables is audited unsafe code and did nothing wrong; the
loss came from the decision. No kernel data structure was overwritten:
a child read zeros where the parent's data was. A test of the list did
not report it by its own name; it showed as tests behind `oom01`
failing for want of `PATH`, and it took a probe that prints the
environment and a reproducer without exec or environment to find the
copy.

Measured after the round, the kernel before it in brackets (main
`f74f198c4`, whose kernel is the one built at `7ddc68a06`):

- Reproducer: 0 of 512 pages wrong in the child (512), 15 environment
  variables (0).
- Behind `oom01` in one boot: a probe reads 8 variables (0);
  `ptrace06` passes (fails).
- Unit suites 3216 (3215) on x86_64 and 3331 (3330) on riscv64.
- The LTP list of 1795 tests: PASS 1101 (1097), FAIL 183 (186), CRASH
  27 (26), TIMEOUT 3 (5), TCONF 448; no kernel panic, no lost boot, no
  journal abort in 19 boots. `shm_test` is reported worse (TIMEOUT to
  CRASH) and crashes alone on both kernels.
- Tier 1 on the release kernel: 25 of 26 rows in band: idle share
  97.4, tick 100 per second on both CPUs, context switches 2898 per
  second, reclaim 0, free memory 1591 MB; null 67 ns, clock_gettime
  86 ns, read 395 ns, write 69 ns, nanosleep of 1 ms p99 1.047 ms.
  The syscall-rate row is the tool's ring overrun (37,442 records
  dropped).
- pbench, two boards each, interleaved, in µs: fork + exec 86.8
  (85.4), fork + exit 47.5 (46.8), COW fault 0.646 (0.651), null 0.050
  (0.055), clock_gettime 0.070 (0.070), context switch 0.235 (0.235),
  open + close 0.751 (0.786), open + cached read + close 1.087 (1.127),
  append 0.827 (0.766), mkdir + rmdir 51.4 (46.8), unlink 12.7 (11.4),
  write + fsync 6113 (6063), sleep of 1 ms 4.101 (3.681). The rows on
  the slow side move with one board of four (the second of this
  kernel's); the first board reads as main's. The fork rows are the
  ones this round touches: + 1.6 and + 1.4 percent.

Open after the round: a page-table copy that fails leaves the tree it
built (the references it took on the pages, the page-table pages, the
slot references); the other entries that are not present (a migration
entry, a marker) are still not inherited; there is no swap cache, so a
page that stays mapped somewhere and is swapped in from its entry is a
second copy; `VmSwap` reports 0.

## Fork copy release round (2026-12-14): a failed copy kept its tree, a
## file hole held old bytes, and riscv64 did not inherit the swap entry
## (ltp-fixes lane)

Evidence: a suite test stops the fork's page-table copy part-way, with
a stale swap entry behind 64 pages in 64 leaf tables, and compares the
counts before and after the failed fork. On the kernel before, the
page-table ledger stood at 276 frames against 146 before: the copy's
root, one upper table, 64 middle tables and 64 leaf tables stayed
allocated, and every page kept the reference and the map count the copy
had taken. The same suite run failed `gap zeros`, a test that had
passed by luck of what a freed block held: the page-backed chunk of a
`FileBuffer` was taken without zeroing, and the hole of the file read
back the previous owner's bytes. On riscv64 the new test failed with
`failed=false`: the swap entry inheritance of the round before stood in
the loop above the leaf table and the fork went through the stale
entry. Report: `docs/test/2026-12-14-fork-copy-release.md`.

What is fixed, the commits `1a0a037da` to `6983f56d7`:

1. **A copy that fails releases what it built.** `copy_page_table_cow`
   hands the root back through a `partial` argument, and the caller
   releases it (`release_partial_fork_tree`) with the walk a child's
   exit runs: the references, the page-cache pins, the slot references
   and the page-table pages. The release runs where no lock is held
   that it needs; on riscv64 and aarch64 the copy runs under the
   parent's PTE section and the release comes after it.
2. **A hole starts zeroed.** The page allocator acts on `__GFP_ZERO`
   (`prep_new_page` zeroes the block there), and the chunk of a
   `FileBuffer` asks for it.
3. **The swap entry is inherited on riscv64**, in the leaf loop.
4. **Two attachments of one segment are two records** (the merge rule
   asks for offset continuity for every type with a backing object,
   as `can_vma_merge_after` and `_before` do); **a detach removes its
   own attachment** (the fragment walk of `ksys_shmdt`); **an attach
   that names no address is placed and inserted under one write hold**
   (`do_shmat` holds `mmap_write_lock` across `get_unmapped_area` and
   `mmap_region`). Two commits of the irqstack lane.
5. **The aarch64 page-table ledger counts each frame once**: `stamp()`
   is the only raise, and `live_count()` reports the stamps not
   returned. It counted every frame twice and every kernel page
   mapped once more.

Where the defects lived: in decisions made by audited unsafe walkers
and by safe code alike. The copy returned early without an undo; the
allocator ignored a flag it declared; the inheritance stood one level
too high in the riscv64 copy; the merge rule exempted one type from a
test the reference makes on all. No kernel data structure was
overwritten by the first three: pages and frames stayed allocated, and
a reader saw old bytes. The fourth removed a mapping under a thread
that was writing to it. The new test is what found three of the four;
the fourth was found by a reproducer of the irqstack lane.

Measured after the round, the kernel before it in brackets (main
`27d69d8eb`, whose kernel is the one built at `a0c8b2ebc`):

- The copy test: 0 frames and 0 references left behind by a failed
  fork (130 frames, and a reference and a map count on each of 64
  pages).
- `__GFP_ZERO`: a dirty block comes back zeroed (with its bytes).
- `gap zeros`: three rounds of three read zeros (failed three of
  three).
- Unit suites 3242 (3216) on x86_64 and 3357 (3331) on riscv64: 26
  and 26 tests added. On aarch64 the four new groups pass; the suite
  there stops at `ext4 extent tree walk` on main's tree as well.
- The aarch64 ledger after a failed fork: 0 frames in the count for
  the 130 the copy built (260).
- The LTP list of 1795 tests: PASS 1102 (1101), FAIL 182 (183), CRASH
  26 (27), TIMEOUT 4 (3), TCONF 448; no test reported worse, no kernel
  panic, no boot lost, no journal abort in 19 boots. `shmt08` passes
  (failed); `shm_test` runs to its wall clock with 0 `segfault` lines
  (3).
- Tier 1 on the release kernel: 24 of 26 rows in band in the
  isolated rerun: idle share 97.9, tick 100 per second on both CPUs,
  context switches 2939 per second, reclaim 0, free memory 1600 MB;
  null 62 ns, read 398 ns, write 68 ns, nanosleep of 1 ms p99 1.074 ms.
  The syscall-rate row is the tool's ring overrun (42,587 records
  dropped). The clock_gettime row (109 against 85.5 ± 17.1) is out of
  band on main's kernel as well: 123 and 107 there against 109 and 114
  here, interleaved; the release binary that read 88 ns on 2026-12-13
  reads 116 now. The kernel is not what moved (report, "Gates").
- pbench, two boards each, interleaved, in µs: fork + exec 84.0
  (84.4), fork + exit 46.3 (46.2), COW fault 0.636 (0.646), anonymous
  fault 0.010 (0.010), null 0.050 (0.050), clock_gettime 0.070
  (0.070), context switch 0.230 (0.230), open + close 0.701 (0.706),
  open + cached read + close 0.992 (0.992), append 0.902 (0.902),
  mkdir + rmdir 62.9 (61.3), unlink 14.4 (18.9), write + fsync 5746
  (6153), sleep of 1 ms 4.497 (4.485). Every row within ± 20 percent;
  the largest difference is the 24 percent on the fast side of unlink.

Open after the round: Tier 1's clock_gettime row reads 107 to 123 ns
since 02:46 on 2026-12-14 against 77 to 91 before, on the same release
binary (88 at 21:50 on 2026-12-13, 116 at 05:51 on 2026-12-14); the
cause is not found and the gate's baseline for that row no longer
holds. `proc01` stops its boot in every scan. A write to a loop device
node reads and writes
back every 4 KiB block synchronously (the slow part of every `mke2fs`
in the list; not measured yet); the `ext4` instance registry has 8
slots and refuses the ninth; the other entries that are not present
are still not inherited; there is no swap cache; `VmSwap` reports 0.

## /proc/kmsg round (2026-12-14): a reader that could not be stopped
## (ltp-fixes lane)

Evidence: LTP `proc01` read the file without blocking, as it reads
every file under /proc, and the boot it ran in produced no line for
240 s; the scan parked it as POISON and sent SIGTERM and SIGKILL that
nothing answered. Two samples with gdb: 2 s after the SIGTERM the
reader was back at the ring lock, and 20 s before that it slept its
10 ms interval with the ring lock free. A probe in user space on the
kernel before, each case alone in a boot: a reader that must not wait
got no answer in 70 s, and a reader waiting in the read got no answer
in 70 s after a SIGTERM, the scan's SIGTERM and its SIGKILL. On the
kernel after: EAGAIN at once, and the reader dead of signal 15. With a
handler and no SA_RESTART the read returns EINTR; with SA_RESTART it
starts again and SIGKILL ends it. Report:
`docs/test/2026-12-14-kmsg-read.md`.

What is fixed, the commits `d21f60164` and `d8c7086c8`:

1. **A reader that must not wait does not wait.** The read answers
   EAGAIN when nothing is unread, as the reference's `kmsg_read` does.
2. **A signal ends the read.** The sleep says what it ended on, and a
   pending signal ends the read with the restart sentinel, as
   `syslog_print` returns from `wait_event_interruptible`. Before, the
   property "a process can be ended" did not hold for any reader of the
   file: the signal was pending and the loop went on. That is a class
   the taxonomy had no row for, a wait that ignores signals; rule 37
   of the coding standards names it.

The defect lived in safe code: a loop that did not look at the result
of the sleep it calls, in a function that took its file and did not
read the flag on it. Suite checks, group `kmsg read` (x86_64): a
reader that must not wait gets EAGAIN, a reader that waits is released
by a record, and one that is sent a signal ends with the restart
sentinel; with either fix reverted its check fails, and with the
second one reverted the suite stops there, as the boot did.

Numbers: LTP r27 PASS 1103 against 1102, POISON 0 against 1, no
kernel panic, 18 boots with one banner each. Tier 1 on the release
kernel of the OH image, whose log reader waits in this read for the
whole window: 24 of 26 rows in band (idle share 95.2, tick 99.5 and 100
per second, context switches 3032 per second, free memory 1592 MB;
null 70 ns, read 388 ns, write 69 ns); the two rows out of band are the
syscall-rate row's ring overrun (38,860 records dropped) and the
clock_gettime row (109 against 85.5 ± 17.1) that moved on main's own
binary. pbench, two boards each, interleaved: every row within ± 20
percent, the largest on the slow side + 2.9 percent (sleep of 1 ms).

Open after the round: `proc01` now reports its own errors (two causes:
`/proc/<pid>/mounts` is missing, and `lstat` of `/proc/self/fd/<n>`
reports the target's type); `shmat1` loses a thread to SIGSEGV in two
of three runs alone on main's kernel; the block driver hands the device
a malformed chain under `dio_read` and the device completes nothing
more in that boot (the 21 tests read as EXECFAIL since the first scan).

## Completion wait and epoll edge round (2026-12-13): the stock OH
## image's boot stalls had two kernel causes, and the measurement a
## third (irqstack lane)

Evidence: the stock OH image booted in series on the console flow.
Before this round 7 boots of 364 stopped before the console came up
(one in 52); each first stop of a series was followed through the debug
stub with every task's state and kernel stack.

1. **A wake of an empty wait queue was decided without a fence**
   (`ea33e4dad`). `WaitQueueHead::wake_up` skips the list lock when the
   waiter count reads 0. The count is only changed under that lock, but
   the waker's condition store could still be in its store buffer when
   the load was satisfied, and a sleeper whose increment landed after
   that load could re-check the condition, miss the store and sleep on a
   completed event. Captured: `msdp` asleep in `IoCompletion::wait` for
   its 10 s deadline, holding the filesystem's big lock; twenty tasks
   UNINTERRUPTIBLE on that lock, among them init; no request in flight
   at the device and an empty pending table. The reference orders the
   store ahead of such a read (`smp_mb()` before `waitqueue_active()`).
   `empty()` now confirms a zero reading with a second load after a
   full fence. Reproducer `test/iowaitloop.c` (four tasks looping on
   O_DIRECT 4 KiB reads): 8 stalls of 10 s in 180 s without, none with.
2. **The polling exit of the completion wait skipped the delivery
   drain** (`6e28897a3`). `wait` polls `done` for about 14 us before it
   sleeps and returned at once from there, while every other exit ends
   in the drain: for a direct read the completion is one of 64 in a heap
   array that the caller frees when `wait` returns, and the completion
   walker may still hold a reference. Measured: the walker's decrement
   landed in the next owner's count (0 minus 1: 20 overruns of 14 to
   15 s in 180 s), or its wake took the list lock of memory that was no
   longer a completion (`lock=0xba`) in the block device's interrupt,
   a hard lockup of that CPU and the 10 s deadline for every other
   reader. `wait` has one exit now and it drains. Taxonomy: the file
   forbids `unsafe`; the defect is an ownership decision (which exit
   owes the drain) that the type system does not check, the same group
   as the eleven in section 2.
3. **The hard-lockup detector counted one sample twice**
   (`a1e0a5cd0`). One NMI can run the handler again with no second one
   sent; two equal timer counts microseconds apart met the two-sample
   rule and printed `BUG: hard lockup - CPU#7 stuck for 0s!` in 3 of the
   last 5 ordinary boots. A frozen count now counts only between samples
   at least half a period apart. Under the debugger's stop and resume
   the unfixed kernel showed streaks up to the report, the fixed one
   keeps every streak at 0.
4. **Edge-triggered epoll entries lost the next event of inotify,
   netlink and signalfd descriptors** (`506b678f2`, `748d87b92`,
   `43befbf34`). epoll emulates edge-triggered reporting with the mask
   an entry reported last time, and a producer clears it through the
   epoll notification. These three producers only woke their own wait
   queue: an arrival between one `epoll_wait`'s report and the next call
   was suppressed, and every later call suppressed the descriptor again
   because it stayed ready and nobody read it. The reference keeps no
   such memory: its callback hangs on the file's wait queue and runs at
   every wake. Captured on the image (5.3 s into the boot, after the
   three fixes above): all eight CPUs idle, init parked in the
   event-driven epoll wait, which has no timed re-check, and every
   service waiting for init. Reproducer `test/etedge.c`, 200 rounds per
   row of event, `epoll_wait`, consume:

   | producers          | pipe | inotify | uevent | sigfd |
   |--------------------|------|---------|--------|-------|
   | before             | 200  | lost at 2 | lost at 2 | lost at 2 |
   | after              | 200  | 200     | 200    | 200   |
   | host kernel        | 200  | 200     | no row | 200   |

5. **The same unfenced read in the epoll registry's shard count**
   (`ce451e964`), found by an audit for the pattern of 1, not
   reproduced. **Its cost, and where it went** (`964f8b5b1`): the fence
   costs about 25 ns and a pipe event paid it twice (the wake of an
   empty queue and the notification). pbench, release kernels, two to
   four boots each, medians in µs, against main's kernel of the day in
   the same window: pipe ping-pong 0.305 against 0.301, process
   ping-pong 0.152 against 0.158; with the fence on every notification
   they were 0.361 and 0.188. The real-time reader rows moved by one
   10 ns tick. The pipe now notifies right after it woke its own queue,
   and that wake already ran a full barrier (`epoll_notify_file_after_wake`).
6. **Older defects of this branch, each with its reproducer**: two
   attachments of one shared memory segment merged into one record and
   a detach removed the neighbour (`49bc9f466`, LTP `shm_test` SIGSEGV);
   an attach that names no address chose its gap and inserted under two
   holds (`6983f56d7`, ENOMEM forty times a second with a 24 KiB
   segment); the directory lookup built an entry per name it passed
   (`73db834cb`: render_service starts at 5.0 to 5.4 s instead of 9.2 to
   9.7 s, a cold fstatat over an 11867-entry directory 25.6 us instead
   of 337 us); the stack reaper busy-waited on its FIFO lock and ran
   one CPU at 100% for most of the boot (`fd9779a5d`: 4.85 CPU-seconds
   in the first 10 s, not sampled after); `setns` left the cwd inside
   the sandbox it left (`9c4f478bb`); a path walk crossed a mount
   attached by a namespace created inside the walker's, and init's
   `restorecon /mnt/sandbox` walked a nested path for 3.5 s on every
   boot (`d3f451f8e`).
7. **A datagram sender took its cached peer's lock twice**
   (`368a6c6e8`). The datagram branch of `unix_send` read the socket's
   resolved-peer cache in the condition of an `if let`, so the cache's
   lock stayed held to the end of the block, and the branch for a peer
   that had closed replaced the cache under that same lock. The sender
   spun on the lock it was holding, with interrupts off, and every later
   user of the socket waited behind it. On the image hilogd's send
   thread took the path at 0.9 s in 1 boot of 100 and the screen stayed
   black; the watchdog's line names the holder as the waiting CPU itself
   (`locked=0x02`). The audit of the 37 `if let` sites that take a lock
   found no other re-entry and one inversion: `unix_close` held the
   socket's registered name while it took the name table, which `bind`
   takes first. Reproducer `test/dgramre.c`
   (`scripts/test/dgramre_boot.py`): before, the first send never
   returns and the watchdog prints its line; after, 200 of 200 rounds
   are delivered to the new listener.
8. **The zone's free lists were singly linked** (`1cbcce5b7`). Every
   buddy merge takes the buddy off its free list, and with a singly
   linked list that is a walk from the head to the buddy, under the
   zone lock with interrupts off and preemption disabled. The cost is
   the buddy's position: on the image the scheduler tick's monopolist
   line (one task current for 50 ticks with the preempt count at 5)
   is in 7 of the 167 captured boots, all of them abnormal, and in 5 of
   the 7 the interrupted instruction is in that walk; those boots
   reached the lock screen 7 to 10 s late. The blocks carry a back
   pointer now, as in the reference's free lists, and the removal is
   two pointer updates. The field fills the page descriptor's tail
   padding (the descriptor stays 128 bytes). Reproducer
   `test/freewalk.c` (`scripts/test/freewalk_boot.py`): 64k frees whose
   buddies sit deep in the order-0 list took 7351 ms before and 40 ms
   after; the same number of frees without a merge takes 38 ms.
9. **A mapping that replaced another left a hole between the teardown
   and the install** (`1adddfeee`). `mmap` with `MAP_FIXED` ran the
   chunked `munmap` of the covered range under its own guards and
   installed the new mapping under another. Between the last guard
   drop and the install no mapping record covered the range; a page
   fault of another thread of the process found none and died with
   SIGSEGV on an address that was mapped before and after. The C
   library of the image overlays a slice of its CFI shadow this way on
   every library it loads (4.5 to 8.2 thousand times per boot) while
   every thread of the process reads the shadow on an indirect call:
   the image's `segfault at 2aaac10xxxxx ip 3fbf089ac6` is that read,
   in `__cfi_slowpath`, and it was in 44 of the 100 boots of the
   series below. The reference holds the writer lock across
   `do_munmap` and the link (`mmap_region`); the three architectures
   do the same now (`unmap_pieces_locked`).
10. **`mremap` with `MREMAP_FIXED` installed the destination before
    its content existed** (`5879115ab`). The library moves each filled
    shadow slice onto the shadow with this call. It ran as three
    steps under no common lock: the destination installed by `mmap`,
    the pages copied one by one, the source unmapped. Between the
    install and the copy a reader got a zero page (an "invalid" entry
    where a valid one stood), and the copy took the frames the
    install's teardown had just released while other CPUs could still
    hold translations to them: through such a translation a reader
    watched another page being written into the frame it was reading
    (an intermediate build that copied after the teardown let the
    reproducer's reader read 50 to 62 thousand such pages in 20000
    rounds). The whole move is under the writer lock now
    (`mremap_move`), and the pages are copied into frames taken before
    any teardown, at most 1024 pages; a larger move copies in place
    after a flush of the destination range. No memory during the copy
    leaves the process unchanged and returns `ENOMEM`.

Reproducer `test/movefix.c` (`scripts/test/movefix_boot.py`): one
thread reads every page of the destination (first word, middle word,
first word again) while another repeats the library's sequence, each
round with the next generation number. One finding fails the run.
Each run is 20000 rounds; the last three rows list their runs.

| kernel                        | reader                                     | zero words     | half-copied pages |
|-------------------------------|--------------------------------------------|----------------|-------------------|
| host                          | lives                                      | 0 (3 of 3)     | 0 (3 of 3)        |
| before 9 and 10               | dies in round 1, fault at the destination  |                |                   |
| with 9 only (`1adddfeee`)     | lives                                      | 3046, 160, 201 | 848, 1242, 1072   |
| with 9 and 10 (`5879115ab`)   | lives                                      | 0 (5 of 5)     | 0 (5 of 5)        |

**The measurement had a cause of its own.** Four of the boots that the
first verification series counted as stops (5 of 40 on the kernel with
the first three fixes) were the host stopping the virtual machine while
other machines ran: the device queues were still uninitialized 7.5 s
after the launch in one, and the guest's timers fired 0.5 to 7.2 s late
in the others. A driver that judges by wall time counts them. The
drivers now judge by the guest's own clock and mark a boot whose serial
log has a timer 500 ms or more late as host-stopped. The same day the
series driver, which still judged by wall time, read 8 boots of 17 as
guests frozen at 0.42 s until a question was typed: their machine had
started 12 to 26 s after the launch, in D state on
`folio_wait_bit_common` while other machines loaded the host's disk (a
stop of 20 s over the machine protocol moves the guest's clock on by
20 s, so a guest clock that did not move means the kernel had not
started). The series driver times a boot from the kernel's first line
now and sets such boots apart (`slowstart`).

**The stock image in series.** 100 boots of the kernel with items 1 to
6 (`43befbf34`), each run to 25 s and judged by the screen: 84 reach
the lock screen (it appears at 10.5 s and the driver confirms it after
6 s of rest); of the other 16, 10 show the lock screen at 20.7 s, 4
are still at the logo at 25 s, one is item 7 and one goes to the home
screen without a lock screen. No panic, lockup or late timer in the
100. With items 7 and 8 as well (`e20927a00` on the lane's branch),
54 boots in two series: 51 reach the lock screen (39 at 10.1 s, 6 at
11.1 s, 3 at 12.1 s, 2 at 13.1 s, one at 20.1 s), 2 stay at the logo
and one goes to the home screen without a lock screen.

**Open after this round.**

- The kernel console prints nothing between 5.6 s and 13.5 s of a
  normal boot while the applications start (258 tasks are created
  between 7.0 s and 9.6 s); that silence is not an idle window. An
  earlier entry here read it as one.
- Boots that are not normal after item 8: 3 of 54, two at the logo
  and one at the home screen without a lock screen.
- On 29 of 70 boots a thread of a service faults in the C library's
  CFI slow path (`__cfi_slowpath+0x86`, a read of the shadow at
  `2aaac1...`), survives because a handler is installed and leaves no
  crash log. Pre-existing on main (2 of 5 boots); not attributed.
- The console interleaves characters between concurrent writers and
  drops bytes of a long output; the emulator's own log file shows the
  same, so it is produced in the guest.
- A binder descriptor is polled per thread and its producers do not
  notify the registry: with EPOLLET the same loss as in 4 is to be
  expected. No reproducer, not changed.
- The edge-triggered emulation stands on every producer's own
  notification. The reference derives the edge from the wake itself
  (D-39).
- Stalls of 0.4 to 2 s on the read and the write path under load
  (pbench `write_fsync` 929 ms, `mkdir + rmdir` 1959 ms, four direct
  readers stalled together for 0.5 s), no reproducer yet.
- The gain of the lock-free empty check over taking the lock has not
  been measured on this rig.
## Binder read round (2026-12-15): the stock OH image stayed on its logo
## because one read handed out two transactions, and a released
## reference stayed taken (irqstack lane)

Evidence: the probes below on the host kernel (7.0.0, `binder_linux`)
and on the kernels before and after each fix; the stock OH image in
series on the console flow, judged by the screen; a boot traced from
its first tick through the two trace events of this round.

1. **A released reference stayed taken** (`984462e18`, `92bd6215e`,
   `df52d8045`). The node counts did not follow the reference: every
   `BC_ACQUIRE` raised the node's count, a weak reference counted as a
   strong one, `BC_RELEASE` and `BC_DECREFS` lowered the node without
   reporting it, `BC_FREE_BUFFER` freed the block and nothing else, a
   closing process lowered nothing on the nodes of the references it
   held, and the context manager's reference did not get handle 0. No
   node reached zero, so no owner ever read `BR_RELEASE` or
   `BR_DECREFS`, and a service kept every stub it had handed out for
   the rest of the boot. On the image the data service allows one
   result set per `ISharedResultSet` stub (32 in all) and refused each
   settings query at the limit: 264 lines "resultSetCount is full" in
   one minute of a normal boot. The three functions of the reference
   keep the counts now (`binder_inc_ref_for_node`,
   `binder_cleanup_ref_olocked`, `binder_dec_node_nilocked`), each
   block counts the objects whose references it holds, and whoever
   gives a block up releases them. Probe `test/binderrefs.c`
   (`scripts/test/binderrefs_boot.py`), 20 objects of each kind:

   | kernel | strong released | weak released | spurious `BR_ACQUIRE` | objects kept to a client's exit | the four handle commands on handle 0 |
   |---|---|---|---|---|---|
   | host | 20 of 20 | 20 of 20 | 0 | 16 of 16 | pass |
   | before | 0 of 20 | 0 of 20 | 20 | 0 of 16 | 3 of 3 boots refused |
   | after | 20 of 20 (8 of 8 runs) | 20 of 20 (8 of 8 runs) | 0 | 16 of 16 (5 of 5 runs) | 3 of 3 boots pass |

2. **One read handed a thread two transactions** (`3003d2f43`). The
   read went on draining after an oneway transaction, so an oneway call
   and the synchronous call queued behind it came out of one ioctl.
   The IPC library of the image runs the commands left in its input
   buffer before it waits for a reply, so the second transaction ran
   inside the first handler's next synchronous call, on that thread.
   The telephony state registry takes its shared mutex read-locked in
   `UpdateSignalInfo` and publishes from there; the nested
   `UpdateNetworkState` asks for the write lock, a second IPC thread
   holds the other read lock, and the three wait for good. The read
   ends after the copy for every kind of transaction, as
   `binder_thread_read` does. Probe `test/binderoneread.c`
   (`scripts/test/binderoneread_boot.py`): host 7 reads with 1
   transaction each; before 5 reads, one carrying 2; after 7 with 1.
3. **The acquire-order probe had tested nothing** (`2c98f9184`). Its
   client freed the buffer of the reply before it took its own
   references; that buffer holds the handle's first strong reference,
   so every call of the client failed before the service, on the host
   kernel as well (its log: "got transaction to invalid handle"), and
   the verdict did not count them. The client takes its references
   first now and its exit status is part of the verdict: 3 of 3 cases
   with acquire before completion, 750 rounds without a failed call.

Taxonomy: both defects are in safe code (`ipc/binder.rs` has six
`unsafe` uses, none in these functions): a count that was not the
reference's, and a loop exit that was missing. Nothing was corrupted.
One service leaked its objects and another deadlocked, and the image
did not reach its lock screen.

**The stock image in series.** Kernel with fixes 1 alone (`91fbea56e`
on the lane's branch, 40 boots): 3 reach the lock screen, 37 stay on
the logo. With fix 2 as well (`af86100dc`, 8 boots): 8 reach it, at
10.1 s. With all six (`3003d2f43`, 48 boots in five series): 43 reach
the lock screen (38 at 10.1 s, 2 at 10.0 s, 2 at 12.1 s, one at 8.0 s),
3 go on to the home screen with no lock screen, 2 stay at the logo. No
panic, no lockup line and no late timer in the 48.

**Performance.** Tier 1 of the gate, release image, third run: 24 of
24 rows in band (the first two put one row out each, under other
machines of the host: census TERM 3 against 7 ± 2, fork 0.10 against
0.07 ± 0.01 per second, write 99 ns against 68.5 ± 13.7). Tier 2
against main, release images, two CPUs, three boards each in one
window: every row within ± 20 percent or better, and five pipe and
socket rows 45 to 211 percent higher. Those five are not a slower send
path. A bisect ends at `fd9779a5d` (the stack reaper sleeps), which
touches no send path; and the same kernel of this round reads main's
numbers when one process is busy beside the probe (two CPUs, three
boards each, all six with the null call at 0.050 µs):

| this round's kernel | pipe ping-pong | datagram sendto | stream write | stream sendto |
|---|---|---|---|---|
| a busy process | 0.200, 0.190, 0.200 | 0.210, 0.220, 0.220 | 0.220, 0.220, 0.220 | 0.220, 0.220, 0.220 |
| nothing beside it | 0.301, 0.300, 0.301 | 0.661, 0.661, 0.691 | 0.391, 0.331, 0.350 | 0.351, 0.391, 0.361 |

Main's kernel reads 0.210, 0.220, 0.220 and 0.240 for the four rows:
its reaper loops while threads exit, which is one CPU taken. On one
CPU fork + exec takes 10000 µs on main's kernel and 81 on this one.

**The measurement has a cause of its own, again.** A pbench board
moves as a whole with the host's load: two kernels that differ by 26
lines in `net/netlink.rs` read 0.090 and 0.150 µs for the pinned
process ping-pong, with the null call at 0.050 and 0.070 on the same
boards. A bisect on one-CPU boards named that commit. From here on two
boards are compared when their null-call and `clock_gettime` rows are
equal.

**Open after this round.**

- Boots that are not normal: 5 of 48 (3 at the home screen with no
  lock screen, 2 at the logo). One of the two is followed to a service
  object sent with the cookie of a destroyed one that had lived at the
  same address: the binder node outlived its object.
- The anchors of the gate's five pipe and socket rows were read with
  one CPU taken; they are to be set again on release boards.
- The throughput of binder transactions is not measured by any stock
  tool.
- A write to `/dev/null` takes 330 to 450 ms once in 20,000 on an idle
  guest, on every tree measured.

## Binder node round (2026-12-16): a destroyed object's node outlived it
## and took the next object at its address (irqstack lane)

Evidence: the probe below on the host kernel (7.0.0, `binder_linux`)
and on the kernels before and after the fix; the stock OH image in
series on the console flow, judged by the screen; the gate.

1. **A node outlived its object, and the next object at its address
   was found through it** (`d2c732619`, `32a5723d8`). The nodes of a
   process that is alive never left its table: it was cleaned only
   when the process exited. A node that nothing held stayed, and the
   next object a service allocated at the same address was translated
   through it, by address alone: the owner was asked to acquire it,
   and called, with the cookie of the destroyed object, and refused
   both (`ProcessSkeleton::IsValidObject`, "OnAcquireObject: N is
   invalid"). On the image the system-ready callback that starts the
   lock screen is one such call; the image stays on its logo (one boot
   of forty-eight on the kernel of 2026-12-15, `dk1-5`). Three rules
   of the reference are in place now: the read side frees a node that
   has no weak and no strong reference left in the refless arm of
   `BINDER_WORK_NODE`; `binder_dec_node_nilocked`'s last branch takes
   a node that nothing holds out of its owner's table once the owner
   was told of no reference (the release of an oneway slot and the end
   of a transaction's pin on its target reach the same decision);
   `binder_translate_binder` refuses an object whose cookie is not the
   node's. Probe `test/bindernodereuse.c`
   (`scripts/test/bindernodereuse_boot.py`), two cases of 200 rounds
   each ("seen": the owner has read the release of the first object
   before the address is used again; "unseen": it never read the
   acquire commands of that object):

   | kernel | "seen" | "unseen" |
   |---|---|---|
   | host | 200 of 200 (3 of 3 runs) | 200 of 200 (3 of 3 runs) |
   | before | fails in round 0: 2 acquires not seen by the node addressed, 1 reply from another node | fails in round 0, the same counts |
   | after | 200 of 200 | 200 of 200 |

Taxonomy: safe code; a table entry whose lifetime did not follow the
reference's, and a lookup without the cookie compare. Nothing was
corrupted. A call to a service object was lost, and the image stayed
on its logo.

**The stock image in series.** The kernel with the fix (release image,
30 boots): 29 reach the lock screen (27 at 10.1 s, one at 9.0 s, one
at 8.0 s); one boot ends in a kernel panic at 3.5 s that is older than
this round and not a binder one (`NSLPARK-DEAD-TIMER`, the next
round's subject). The kernel without it on the day before (`land3`,
30 boots): 28 lock screens, one stall at the logo (the lock screen's
window was refused, 1300002), one boot with no lock screen; neither
of those two appears in the 30 boots with the fix.

**Performance.** Tier 1 of the gate, release image: 24 of 24 rows in
band (null call 65 ns, clock_gettime 82 ns, read 394 ns, write 70 ns,
nanosleep of 1 ms p99 1.067 ms, tick 100 per second on both CPUs,
census TERM 8 and REFUSED 0). Tier 2, release images, two CPUs, one
board each, both with the null call at 0.050 µs: against the previous
gate's board of the kernel without this round, pipe ping-pong 0.310
against 0.310, stream write 0.350 against 0.341, stream sendto 0.341
against 0.341, datagram sendto 0.521 against 0.691, datagram recv
with peek 0.611. The node's release path runs when its last reference
goes; the transaction path gained one compare per object (the
cookie), and its mismatch print is on the protocol-error path only.

## Futex round (2026-12-16): a waiter woken in its wake window lost
## the wake (irqstack lane)

Evidence: the probe below on the host kernel (7.0.0) and on the
kernels before and after the fix; LTP pidns12, pidns16 and pidns31
alone; the unit test; the gate of the landing of the same day.

1. **A waiter of `FUTEX_WAIT` lost its wake** (`005da3cf9`). The
   waiter read its woken mark under the bucket lock, released it, and
   unlinked itself under it again; a `FUTEX_WAKE` between the two took
   the waiter out and returned 1 for it, and the waiter then answered
   a pending signal (`EINTR`) or queued itself again. The wake was
   counted and never delivered, and the waiter's unlink found nothing
   and left the bucket slot taken. LTP's checkpoint library is a
   wake-only protocol, so pidns31 (a `SIGUSR1` from a message queue
   lands first), pidns16 and pidns12 timed out in some scans. The
   decision now comes out of the unlink, under the bucket lock, as the
   reference's `futex_wait` does after `futex_wait_queue`; what the
   wait ended with is looked at in the reference's order (timer,
   signal, spurious wake). Probe `test/futexsigwake.c`
   (`scripts/test/futexsigwake_boot.py`), a wake swept over the first
   12 us after a timer or a signal ends a wait:

   | kernel | timer phase, 20000 waits | signal phase, 300 waits | `futex-remove-miss` prints |
   |---|---|---|---|
   | host | 0 lost | 0 lost | |
   | before, 2 runs | 30 and 28 lost | 2 and 0 lost | 32 and 28 |
   | after, 2 runs | 0 lost | 0 lost | 0 |

   The three LTP tests alone, five runs with the fix: pass each time.

Taxonomy: safe code; a decision about queue membership taken outside
the queue's lock. Nothing was corrupted; a wake was lost and a slot
leaked. Unit test `test_futex_unqueue`, seven cases. The wake path
gained nothing on its fast path: the mark is read where it was, and
the unlink's result is examined instead of the mark a second time.

## Direct I/O round (2026-12-16): direct transfers of 64 KiB and more
## hung or returned old bytes, descriptor windows of the block device
## overlapped, and two kernel panics of the stock OH image (stack16 and
## dio-resume lanes)

Evidence: the probes below on the kernels before and after each fix
(x86_64, KVM, q35, the release image); the stock OH image in series;
the gate.

1. **A direct write of 64 KiB or more could stay in its block loop
   forever, holding the ext4 big lock** (`431589e3d`). A run left with
   length zero (its first block in the buffer cache) passed the
   pinned-pages arm's "run served" test. Probe `test/dioverify.c`,
   64 KiB x 40 blocks, 8 threads: stops after 1214 to 1395 steps in 11
   of 11 runs before; 80 iterations after.
2. **The first block of a direct run was never compared with the
   buffer cache** (`c7c54b071`). A direct read returned the disk's old
   bytes while a dirty buffer held the new ones; a direct write was
   overwritten by that buffer's write-back. The same probe with the
   loop fix only: 55 to 59 of 80 iterations wrong (three runs); with
   the split: 0 wrong (three runs). The batched reader's resume
   (`ba493af8d`) closes the third way of the same probe's wrong bytes:
   later blocks of the file recorded into earlier bytes of the buffer.
3. **Descriptor windows of the PCI block device overlapped**
   (`b3de7af69`, `50510f8ea`). The overlap test compared each head
   with the wrong chain's length; the synchronous read, write and flush
   chains filled their descriptors before the window check; a refused
   reservation kept its numbers. With 8 MiB buffers and 4 threads the
   device took a chain whose head was another chain's data descriptor
   and stopped ("virtio-blk missing headers"); the threads never
   returned. After: four runs without hang or device error.
4. **A nanosleep that a signal interrupted could sleep after its wake
   timer was deleted** (`8f581b4ef`); the scheduler's park check reads
   the timed-sleep record on every sleep and panicked
   (`NSLPARK-DEAD-TIMER`, one boot of 150 of the stock image, the same
   panic once on 2026-12-07). Probe `test/nspin.c`: panic after 6 s
   before; 406,286 sleeps and 23,616 interruptions after, no panic.
5. **Every ext4 write carried a 4 KiB frame it did not need**
   (`08d39087c`): 32 completions of 128 bytes on the stack of
   `ext4_write_at_core_src`, a frame of 5304 bytes. Boot 91 of the
   series overflowed the kernel stack in `open(O_TRUNC)` (the write
   core flushing dirty pages, the scheduler's exit notification on
   top), killed a task that held a spinlock, and stopped. The frame is
   728 bytes now. Probe `test/kstackdeep.c`: overflow after 0.42 s in
   2 of 2 runs before; 20 s, 2009 rounds, 37,091 children, no overflow
   in 2 of 2 runs after.
6. **A submission the ring refused for capacity failed with `EIO`
   instead of waiting** (`124ffd2f8`). In the full LTP scan one
   refused journal write under ftest01 aborted the journal and the
   file system answered `EROFS` for the rest of the boot; ftest01
   alone aborted it in 2 of 2 runs. Probe `test/diopress.c`, four
   readers and four writers for 20 s: 25839 short reads and the abort
   before; the scan of this gate has no abort.
7. **The batched direct read returned fewer bytes than it delivered**
   (`bd9c3f7b1`): a read of 64 blocks whose last ten came block by
   block returned 54. The same probe: 20439 short reads before, none in
   two runs after; the matrix of 38 reads, 10 short before and 38 full
   after.
8. **A batched direct read that had delivered nothing answered 0, the
   end of the file, where the device had refused the request**
   (`0cf541257`); **`bread_async` waited for an in-flight buffer under
   the cache bucket lock** (`e0c6909e4`; found by reading); **a task's
   name was copied without its padding and bytes after it became part
   of `comm`** (`255ea3aa2`).

Taxonomy: all in safe code. 1 and 4 are a record or a counter
that did not follow the state it belongs to (a hang under a sleeping
lock; a panic); 2 is stale data served against the buffer cache
(data integrity: old bytes read where the file has new ones); 3 is
the device-side face of a bookkeeping error: kernel memory was not
written by the kernel out of place, but the device was handed a chain
whose head another chain had rewritten, which is where a DMA to a
wrong buffer would come from; 5 is a stack frame over the 16 KiB
stack. Coding standards rules 40 to 48.

**The stock image in series.** The stock OH image, thirty boots of the release image: the lock
screen in 30 (27 at 10.1 s, 3 at 8.0 s), no panic, no lockup line,
no late timer.

**Performance.** Tier 1 of the performance gate, release image: 23 of 24 rows in band on the gate's run (`clock_gettime` 108 ns against 85.5 +-
17.1); in two isolated reruns that row is 85 and 87 ns, and the
rows that were out in one rerun are in band in the other. Null
call 60 to 72 ns, read 385 to 392 ns, write 65 to 70 ns, nanosleep
of 1 ms p99 1.05 to 1.09 ms, tick 99.5 to 100 per second. Tier 2, release image, two CPUs,
two boards against the board of the tree before the last five commits:
pipe ping-pong 0.300 and 0.310 against 0.301, context switch 0.160
and 0.165 against 0.155, stream write 0.351 and 0.341 against 0.331,
fork and exec 73.7 and 75.0 against 75.3, write and fsync 6347 and
6381 against 6366, the other rows within 9 percent but mkdir and
rmdir (47.6 and 30.7 against 35.4) and unlink (16.2 and 9.6 against
12.2), which moved in both directions. The capacity wait adds no work
to a submission that is admitted; the reader drains its window only
before a piece served outside the chains; the name is zeroed on
`set_comm` only. The split that starts at the first
block adds one cache probe per run on the direct paths only; the
reservation order adds no work; the heap-allocated completions trade
a 4 KiB stack reservation for one allocation per write of 64 KiB and
more.

## Timer slack round (2026-12-17): the two timer slack options of prctl
## were swapped and a read of the slack set it (ltp-hangs lane)

Evidence: LTP on x86_64 with KVM, each test alone before and after; the
full LTP list on the scan kernel of the fixed tree against the last
accepted run (the tree of `624d98489`); the gate.

1. **A read of the timer slack stored the caller's unused second
   argument as the slack** (`383237e12`). `PR_GET_TIMERSLACK` is
   option 30 and `PR_SET_TIMERSLACK` is 29 in the reference's header;
   here the two arms had been swapped on 2026-12-04. LTP's timer test
   framework reads the slack at setup with no second argument: a
   breakpoint on the sleep of its child shows a request of 1 ms armed
   for 140737.8 s, the request rounded up to a multiple of 2^47-1
   nanoseconds. nanosleep01 and clock_nanosleep02 alone, before:
   killed by the watchdog at 30 s; after: 7 and 7 passed, the slack
   read as 50 us. prctl08 before: 6 passed, 4 failed; after: 10
   passed. prctl09 before: killed; after: 7 passed.
2. **A realtime task's `PR_SET_TIMERSLACK` is left alone**, as in the
   reference. No test exercises it: LTP has none, and the unit suite's
   runner is not a realtime task. Honest gap.
3. **The full LTP list**: 1126 passed, 184 failed, 26 killed by a
   signal, 3 scan timeouts, 449 not configured, 3 not executed, 4
   warnings, against the last accepted run's 1121, 189, 27, 2, 449, 3
   and 4. Four rows are better (the tests above) and two rows that
   failed in the last run under host load pass again (send02,
   setrlimit06). Two rows were worse in this scan and were rerun alone:
   pselect01 passes 3 of 3 (its 1 ms waits ran with two other virtual
   machines of other sessions on the host), fanotify13 is skipped 2 of
   2 (skipped or killed in every earlier run).

**What did not change.** The sleep still rounds its length up to a
multiple of the slack. The reference applies the slack as a range on
the deadline instead; the two differ for a slack set by a caller that
does not divide the length. Not addressed here.

**Performance.** Tier 1 of the performance gate, release image: with
one virtual machine of another session up, 25 of 26 rows in band and
`syscalls_per_s` 5604 against a floor of 5654; rerun alone on a host
without another virtual machine: 26 of 26, `syscalls_per_s` 8303. Null
call 65 and 66 ns, `clock_gettime` 84 and 86 ns, read 394 and 406 ns,
write 65 and 67 ns, `nanosleep` of 1 ms p99 1.054 and 1.059 ms, tick
100 per second on both CPUs, census 8 and 0. The change is two match
arms of a call that no hot path makes.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 and riscv64,
all passed. The unit suite on aarch64 panics in its extent tree walk
test on main without this change as well: the test hands a shifted
buffer to `extent_node_step`, which forms a reference to the header
from it (`fs/ext4/extent.rs`, `node_header`). Not fixed by this round;
it is the next one.

## Inotify unmount and extent alignment round (2026-12-17): an unmount
## reported nothing to its watchers, and a node buffer off its
## alignment stopped the aarch64 unit suite (ltp-inotify lane)

Evidence: LTP on x86_64 with KVM, each test alone before and after; the
full LTP list on the scan kernel of the fixed tree against the last
accepted run; the gate.

1. **An unmount reports `IN_UNMOUNT` and `IN_IGNORED` to the watches
   of the filesystem and drops them** (`cc45cb7ed`), as the reference's
   `fsnotify_unmount_inodes` does. LTP inotify03 alone, before: killed
   by its watchdog at 30 s, blocked in the `read` after the unmount;
   after: 3 passed, twice. The reports are made when the last mount of
   the filesystem instance has left the mount table.
2. **An extent node buffer off the alignment of its fields is `EIO`
   before any typed view of it is formed** (`5897ea43b`). The unit
   suite for aarch64, before: `PANIC: misaligned pointer dereference`
   in its extent tree walk test, on main without this change as well;
   after: the suite runs to its end, 3158 passed and 3 failed (three
   `kprobe` argument capture tests that were behind the panic point).
3. **The full LTP list**: 1126 passed, 184 failed, 26 killed by a
   signal, 3 scan timeouts, 449 not configured, 3 not executed, 4
   warnings; the last accepted run has the same seven numbers. Two rows
   are better (inotify03; pselect01, which failed one wait in the last
   run with other virtual machines of other sessions on the host). Two
   rows were worse in this scan and were rerun alone: send02 passes 5 of 5 alone (two on this
   kernel, three on the last accepted one), so its scan failure was host
   load. select02 is intermittent on both kernels: under the scan runner
   alone it fails 2 of 2 on this kernel and 1 of 3 on the last accepted
   one (run directly, 1 of 3 and 1 of 4), always in its two longest
   sleeps (25 ms and 100 ms). Not a change of this round; the cause of
   the late wake-up is not known.

**What did not change.** A detached mount (`MNT_DETACH`) reports the
unmount at the moment it leaves the mount table, not when its last open
file goes; no test of the list tells the two apart. inotify07 and
inotify08 stop in their setup at an overlayfs mount.

**Performance.** Tier 1 on the release image, host without
another virtual machine: 26 of 26 rows in band, `syscalls_per_s` 8249;
null call 70 ns, `clock_gettime` 85 ns, read 384 ns, write 66 ns,
`nanosleep` of 1 ms p99 1.055 ms, tick 100 and 99.5 per second, census
8 and 0. Tier 2: one pbench board of this kernel against one of the
last accepted kernel in the same quiet window (`p1_null` and `p1_clock`
equal): every row within 20 percent or better; the largest change for
the worse is `p6_mkdrmdir` 41.4 to 47.1 us, and `p7_sleep1ms` went from
4.264 to 3.332 us. One board each. The two changes are on the unmount
path and add one alignment test to the extent node walk.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 (3308
passed), riscv64 (3420 passed) and aarch64 (3158 passed, 3 failed, the
tests of item 2).

## remap_file_pages and instance registry round (2026-12-17): a removed
## shared memory segment stayed reachable through its mapping, and the
## ext4 instance registry stopped at eight filesystems (ltp-hangs lane)

Evidence: LTP on x86_64 with KVM, the test alone before and after; the
full LTP list on the scan kernel of the fixed tree against the last
accepted run; a guest probe for the registry; the gate.

1. **`remap_file_pages()` on the last attachment of a removed shared
   memory segment fails with `EIDRM`** (`7caa125db`), as the reference's
   unmap-and-map-back emulation does. LTP shmctl05 alone, before: killed
   by its watchdog at 30 s, in every scan; after: 1 passed, 2 of 2
   alone. The suite test `ipc shm remap file pages` drives the table
   through the four cases.
2. **The registry of live ext4 instances grows with the number of
   instances** (`fc60e236d`). It had eight rows; one run of the LTP list
   printed "instance registry full" in eleven of its eighteen chunks, up
   to 32 times. The probe that mounts ten fresh loop devices in one boot:
   4 warnings on main, 0 here. No loss was reproduced from the refusal
   the warning announced (8 MB on the ninth instance, by write and by a
   shared mapping, synced, unmounted, read from the device back: 0 bad
   blocks on both kernels). The suite test `ext4 instance registry`
   resolves the ninth instance.
3. **The full LTP list**: 1129 passed, 181 failed, 26 killed by a
   signal, 3 scan timeouts, 449 not configured, 3 not executed, 4
   warnings, against the last accepted run's 1126, 184, 26, 3, 449, 3
   and 4. Three rows are better (shmctl05; select02 and send02, which
   failed in the last scan and are intermittent); none is worse.

**What did not change.** The loop instances are never freed: each
freshly formatted loop image that is mounted leaves its filesystem
object behind for the life of the boot, as before. The partition of one
run by the first warning of each chunk shows the refusal was not what
failed the tests after it (16.4 percent of the rows before the warning
fail, 16.1 percent after).

**Performance.** Tier 1 on the release image, host without another
virtual machine: 26 of 26 rows in band, `syscalls_per_s` 7761; null
call 68 ns, `clock_gettime` 82 ns, read 386 ns, write 66 ns,
`nanosleep` of 1 ms p99 1.095 ms, tick 100 per second on both CPUs,
census 8 and 0. Tier 2: two pairs of boards, this kernel against main
of the time. In the first pair every row is within 20 percent except
`p6_unlink` (10.26 against 12.33 us, +20.2 percent); in the second pair,
taken with main first, that row is 13.73 against 10.49 us, so it did not
repeat. The second pair's only row past 20 percent is `p5e_child_spin`,
which ran the other way in the first pair (1.75 against 0.35 us): the
pipe and socket rows depend on which CPU the two tasks land on. The
registry lookups are on the `sync(2)` paths only; the remap change is
in a call no hot path makes.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 (3348 passed),
riscv64 (3460 passed) and aarch64 (3198 passed, 3 failed: the three
`kprobe` argument capture tests of the round before).

## kmsg and terminal print round (2026-12-18): a blocking read of
## /dev/kmsg ignored a pending signal, records came out without their
## facility and cut short, and a print of a dying task could silence the
## console (ltp-hangs lane)

Evidence: LTP on x86_64 with KVM, the test alone before and after; the
full LTP list on the scan kernel of the fixed trees against the last
accepted run; the serial logs of the Tier 1 boots; the gate.

1. **A blocking read of `/dev/kmsg` ends when a signal is pending**
   (`759132c6f`), as the reference's `wait_event_interruptible` does.
   LTP kmsg01 alone, before: killed by its watchdog at 30 s, in every
   scan.
2. **A record keeps its facility, and the edge inputs of the interface
   are the reference's** (`b491d46ea`, `80c239de4`, `e93b271a3`): a new
   reader starts at the first record the ring still holds, an
   overwritten reader gets `EPIPE`, a short buffer `EINVAL`, and
   `lseek` follows `devkmsg_llseek`. With the four commits kmsg01
   passes 11 of 11.
3. **The prints of the terminal deschedule loop run with preemption
   off** (`0d312e2bd`). Before, in 2 of 15 short boots of the Tier 1
   image the kernel console fell silent for the rest of the boot: the
   printk re-entrancy guard of one CPU and the console emit lock were
   left taken by a task that was switched out inside the print and, its
   state being terminal already, never ran again. The two Tier 1 boots
   of this round after the change kept their console (census 8 and 0 in
   both).
4. **The full LTP list**: 1130 passed, 180 failed, 26 killed by a
   signal, 3 scan timeouts, 449 not configured, on both fixed trees,
   against the last accepted run's 1129, 181, 26, 3 and 449. kmsg01 is
   better in both; getrusage04 and select02, which are intermittent,
   moved once each (select02 alone afterwards: 2 of 2 with the host
   otherwise idle).

**Performance.** Tier 1 on the release image, host otherwise idle, the
landing tree and main of the time seven minutes apart: 26 of 26 rows in
band on both. This kernel: system calls 8266 per second, `fork_per_s`
0.07, null call 70 ns, `clock_gettime` 86 ns, read 388 ns, write 70 ns,
`nanosleep` of 1 ms p99 1.074 ms, tick 100 per second on both CPUs,
census 8 and 0. Main: 8319, 0.07, 68 ns, 82 ns, 383 ns, 71 ns, p99
1.052 ms, tick 100, census 8 and 0. Three earlier runs of this round's
kernels, each next to other load on the host, had different rows out of
band (`fork_per_s` 0.03 twice and 0.05 once, `op_write` 83 ns twice,
`syscalls_per_s` 5534 and 5313, `op_clock_gettime` 109 ns). Tier 2:
three pairs of boards against main, each with equal `p1_null` and
`p1_clock` rows. The first pair's only row past 20 percent is
`p6_write_fsync` (6945 against 5730 us); the second pair's is
`p6_unlink` (11.69 against 9.39 us), which ran the other way in the
first pair (10.70 against 12.15 us) while `p6_write_fsync` was at 13
percent (6324 against 5587 us); the third pair, the landing tree
against main, has no row past 20 percent.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 (3349
passed), riscv64 (3461 passed) and aarch64 (3199 passed, 3 failed: the
three `kprobe` argument capture tests of the round before).

## Mapping file, SIGCHLD default and report lock round (2026-12-18): a
## file mapping was visible without its file, every wait of the system
## answered ECHILD behind a default disposition, and a segfault storm
## could park a CPU (ltp-autoreap lane)

Evidence: LTP on x86_64 with KVM, 95 tests of ten families alone
against the last accepted run; the full LTP list on the scan kernel;
the reproducer of the worktree before and after; the gate.

1. **A mapping's file is installed with the mapping's record**
   (`810424690`, `cbf588f87`). `sys_mmap` inserted the record with a
   descriptor of -1 and patched descriptor, size, offset and the file
   on in two more lock holds. In that window a fault of another thread
   of the process found no file arm and mapped a writable zero page in
   place of the file's page; the stores of the mapping went there.
   Reproducer, 300000 iterations, one writer and three readers on two
   CPUs: before, the writer's fresh mapping was a zero page 6 times or
   more and a reader read 298766 zeros in a row; after, none in
   300000 iterations nor in 100 seconds (about 20 million). LTP mmap1
   failed 1360 checks per run before and passes now (2290000 mappings,
   2128223 handled segfaults). Two mappings of one open file that
   continue each other merge as in the reference; the merge compares
   the open file, since a descriptor number is reused by a later open.
2. **A child nobody waits for is released at its exit, and only such a
   child** (`ec83d7a1c`, `87e31260f`). The reference's `exit_notify`
   releases a child whose parent disposes SIGCHLD as SIG_IGN or with
   SA_NOCLDWAIT; LTP getrusage03 was killed by its watchdog in every
   scan. The first commit alone broke every wait of the system for as
   long as it was the only one: a fresh signal state held SIGCHLD at
   SIG_IGN, the rule read every parent as one that waits for nothing,
   and 52 of 52 tests of two LTP families ended TBROK after their
   TPASS line. Found by the targeted rerun, fixed in the same round
   before the gate; SIGCHLD's default disposition is SIG_DFL, which
   also makes `sigaction()` and the SigIgn row of `/proc/<pid>/status`
   answer as the reference does.
3. **The owner of the report lock is not preemptible while it holds
   it** (`1ad90edb0`). The owner check keys on the CPU id; with
   preemption enabled a preempted owner sent the next task faulting on
   that CPU down the nested branch, which parks the CPU for good.
   Probe: three of five runs lost a CPU before, none after.
4. **A handled segfault prints nothing** (`df5924305`), the rule of the
   reference's `show_signal_msg`. Before, every handled fault of a
   fault-driven workload printed a forensics block and a console line.
5. **The full LTP list**: 1137 PASS, 172 FAIL, 26 CRASH, 3 TIMEOUT,
   3 EXECFAIL, 5 WARN, 449 TCONF, against 1130, 180, 26, 3, 3, 4, 449
   of the last accepted run. Eight rows better (mmap1, getrusage03,
   fork13, mmap3, dio_sparse, dio_truncate, writev03, select02), one
   worse (getrusage04, which fails alone on the kernel of the round
   before too: FAIL and FAIL there, PASS and FAIL here).
6. **The runner**: eight tests of the list declare a runtime of
   their own; the runner's clock of 30 s ended them before their first
   verdict in every scan so far. From this round the runner asks each
   test for the runtime it declares and runs a long one with `-I 4`
   (`90f92bc86`). Their rows change class for that reason. The first
   form used the library's runtime factor and broke three tests with a
   shorter runtime; the full list caught it before the push.

**Performance.** Tier 1 (the release kernel, one quiet boot, rerun
once): every row in band in both boots except two readings,
`syscalls_per_s` 5411 in the first boot (the boot in which the services
start at 12 s; the rerun gave 8224, band 7067 +-1413) and `fork_per_s`
0.02 and 0.03 (band 0.07 +-0.01: one to four forks in a window, thread
creations of the services; runs of 2026-12-12, 12-13 and 12-18 on
kernels without this round read 0.03, 0.02, 0.03 and 0.03). In band:
null 69 and 70 ns, clock_gettime 80 and 85 ns, read 381 and 390 ns,
write 68 and 67 ns, nanosleep of 1 ms p99 1.052 and 1.057 ms, context
switches 3017/s and 3006/s, tick 100/s. Tier 2 (pbench, two boards per
kernel, 29 rows): no row slower on this kernel in both pairs;
fork+exec 74.9 and 75.0 µs against 74.1 and 74.5, fork+exit 42.4 and
44.8 against 41.8 and 41.5, context switch 0.15 against 0.16 and
0.155, write+fsync 6.10 and 7.22 ms against 6.56 and 6.13. The rows
outside +-20 % in a pair (mkdir+rmdir, open+close, read of a cached
page, stream send) move the other way in the other pair.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the riscv64 boot check; the unit suite on x86_64 (3375
passed), riscv64 (3487 passed) and aarch64 (3225 passed, 3 failed: the
three `kprobe` argument capture tests of the rounds before). The
unit-suite images were run from a copy in tmpfs: the first run of the
gate read them from the system disk and the x86_64 suite failed five
file-system tests on a journal abort with EIO, the known stall of that
disk. The kernel commits were gated on the tree before its history was
rewritten (`96851a297`); its kernel code outside the tests is the
landing tree's, and the second form of the runner was gated again with
the full list.


## Truncate and write-back round (2026-12-18): a write-back grew a
## truncated file back, a flush cleared a dirty bit it no longer owned,
## and a direct read reached the device before a write-back's new bytes
## (stack16 lane)

Evidence: LTP on x86_64 with KVM, ftest01, ftest05, ftest07, dio_read
and writev03 alone and in the lists, before and after; the `ftlike`
and `diostale` reproducers; the unit suites of the three architectures;
the full LTP list against the last accepted run; the gate. Report:
`docs/test/2026-12-18-truncate-writeback-and-direct-read.md`.

1. **A write-back writes no block past the file's current end, read
   under the lock a truncate takes** (`38852fc91`, `f249ab6b9`,
   `7cd553452`). The flush engine judged its pages against the file's
   size before it took EXT4_BIG_LOCK. A truncate that ran in between
   freed the blocks, and the write took the page for an extension: a
   block allocated where the freed one was, the file grown back to the
   page's end, and a chunk the test had truncated away reading back
   its previous contents. A truncate also left the cached copy of the
   inode at the old size, and the delayed-allocation guard raised it
   back when dirty pages lay beyond the new size: fstat reported the
   size before the truncate. LTP ftest01, ftest05 and ftest07 fail on
   main by this; 3, 4, 4 and 5 of 5 children failing in four runs on main on main, PASS in eight runs on the debug kernel and five on the release kernel: three children on one CPU, five on two, eight, and with a child holding 900 MB after
   (`ftlike`: five children, 3, 4, 4 and 5 of 5 failing in four runs
   before).
2. **The flush that collects a frame owns its dirty bit until the
   frame is written** (`94c7ea5ad`, `b57ab229d`, `93efe347d`,
   `0e9e77a63`, `eddea2018`). The bit used to be cleared when a flush
   ended, whatever had happened to the frame: a write that landed in
   the page during the flush set a bit that was already set, and the
   completion cleared it, so the bytes stayed in the frame. A truncate
   retired the pages another process's flush held, and the staged
   bytes were dropped or landed in a freed block. Now the bit is taken
   at the collection and a counted `writeback` mark stands in its
   place; a truncate and a punch wait for the marks of the file; the
   flush engine collects under the big lock; a write into a frame
   under write-back marks it dirty again. 28 assertions in
   `kernel/src/tests/page_cache_writeback.rs`.
3. **A caller that promises bytes on the device waits for the
   write-backs in flight** (`dfb1ddd5b`, `8cbae84af`; INV-LOCK-14).
   fsync, msync(MS_SYNC), sync_file_range, a direct read's pre-flush
   and sync(2) returned while a flush of the file was in flight, and
   the device still held the old bytes of every page that flush
   carried. The wait is taken before the caller has the big lock, and
   never with a spinlock held.
4. **The loop device's management ioctls run under the big lock**
   (`c390e63d3`; INV-LOCK-13). LOOP_SET_FD and LOOP_CLR_FD took
   EXT4_BIG_LOCK with the binding spinlock held; the flush of the
   stacked filesystem held the big lock and waited for that spinlock.
   LTP writev03 ended in `DEADLOCK: spinlock stuck`; now its four
   phases pass (its four phases pass; it is slow (295 s without the runner's `-I 4`), on main as well).
5. **A direct read returns the file's bytes** (`5f210f766`,
   `6d27bb0ae`, `572681657`, `a0edee10e`; INV-LOCK-15). The write
   core published a new extent before the block's buffer was dirty;
   lock-free walks of the extent tree met the write-back changing it (a
   short read traced to the per-block lookup returning EIO); a buffer
   was unhashed before its eviction wrote it. LTP dio_read read the
   bytes of the file's earlier life. The three ways showed on the
   intermediate kernels of the round; dio_read and `diostale` pass
   now, and main's kernel passes `diostale` too. 11 assertions in
   `kernel/src/tests/extent_tree_read.rs`.
6. **The lists.** The round's list: 88 PASS, 10 FAIL, 27 EXECFAIL, 6 TCONF, 2 TIMEOUT, against 86 PASS, 11 FAIL and one stuck row on main's kernel. The full LTP list:
   1144 PASS, 166 FAIL, 27 CRASH, 2 TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF against main's 1137, 172, 26, 3, 3, 5, 449; eight rows better, no worse row that is a defect.

**Performance.** Tier 1 on the release kernel: 25 of the 26 rows in band on the first boot (banners 1, panics 0, TERM 8, tick 100/s on both CPUs, null 56 ns, read 383 ns, write 72 ns, nanosleep p99 1.066 ms); `op_clock_gettime_avg_ns` read 108 ns against 85.5 ± 17.1, and by the rerun-once rule Tier 1 was taken again and read 84 ns, in band. The rerun's own row out of band was `fork_per_s` at 0.03 against 0.07 ± 0.01, a count of one to four forks in the window, which the first boot read at 0.07; the rerun ran with one other session's virtual machine on the host. Tier 2, same host, this tree's release kernel beside main `8766d5125`'s, the boards with equal `p1_null` and `p1_clock` rows (0.040 to 0.050 and 0.060 µs): 25 of the 28 compared rows within 4 percent or better. The first pair read `p6_mkdrmdir` 66.965 against 46.035 µs, `p6_unlink` 21.520 against 13.144 µs and `p6_write_fsync` 6289 against 5874 µs; four more boards of this tree and three of main were taken in one time window, with boards of the trees after 7, 14, 17 and 18 commits between them. Medians over all boards: `p6_mkdrmdir` 41.5 against 43.5 µs, `p6_unlink` 12.2 against 11.1 µs (+9.5 percent, inside the 20 percent band), `p6_write_fsync` 6078 against 6117 µs; one kernel's own boards spread as wide (the tree after 14 commits read 27.7 and 49.7 µs on `p6_mkdrmdir`), and the points after 7 and 14 commits read lower than both (28.9 to 33.7 µs). The first board was an outlier, not a regression.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64, each commit of the series on the three architectures (45
builds); the minimal-system boots at 2G, 4G and 8G; the riscv64 boot
check; the unit suite on x86_64 (3414 passed), riscv64
(3526 passed) and aarch64 (3264 passed and 3 failed; the three failures are
the `kprobe` argument capture tests that fail on main too).

## Stack release and extent index key round (2026-12-19): a dead
## task's stack is dropped nowhere, a block the allocator mapped is
## found by every later lookup, and the cached size is not lowered by a
## refresh from the disk (stack16 lane)

Evidence: LTP fork13, ftest01, ftest05 and ftest07 alone and in the
full list, before and after; the `kstackleak`, `exthole` and `ftlike`
reproducers on the kernels before and after; the unit suites of the
three architectures; the gate. Report:
`docs/test/2026-12-19-stack-release-and-extent-index-key.md`.

1. **A deferred release hands the object over and drops nothing**
   (`490332b94`). The release of a dead task's stack waited in a queue
   of at most 1024 entries for half a timer tick, and the oldest entry
   fell out when the queue was full, with the stack and its five pages.
   LTP fork13 forks and reaps 17,000 times a second: the arena (43,691
   stacks, 854 MB) was gone in under three seconds, the test failed
   with `clone-fail errno 12`, and every later test of the list ran
   with 13 MB of free memory; ftest01, ftest05 and ftest07 read chunks
   back as zeros on main by this. The release has the reference's shape
   (CONFIG_VMAP_STACK: `call_rcu`, a queue without a cap, a reaper on a
   wait queue). fork13: 1,000,000 forks TPASS in six boots (54 s),
   MemFree after it 918,928 to 965,760 kB against 13,304 kB before.
   `kstackleak` (60,000 forks as fast as possible): 855,244 kB lost on
   the kernel before, 244 kB now (debug kernel) and 1,520 kB (release
   kernel); paced at 5,000 forks a second the kernel before loses the
   whole arena in 60,000 forks.
2. **A block the allocator mapped is found by every later lookup**
   (`135da8148`). A write into a hole left of every index key of a
   tree with a leaf level went to the first leaf's first slot, and the
   index entry above kept its old key: the lookup answered "hole" for
   that block for good, and the file read zeros once the page had left
   the cache. The index key is corrected after the insert as the
   reference corrects it, at every depth. `exthole`: the three hole
   blocks and a block in front of a tree of 1500 extents read as zeros
   on the kernel before and read back now; the host passes. LTP
   ftest01, ftest05 and ftest07: FAIL on main in the full list, PASS
   now. `ftlike` with a child holding 900 MB: the chunk a child had
   just written read back as zeros at step 78 in every run before, and
   passes now in five runs (three with five children, two with one child reading every written chunk back).
3. **The cached size leads the disk size or equals it** (`64dcfe566`).
   The write core's tail copied the disk inode's size into the cached
   inode; under memory exhaustion a write-through stored a size below
   the file's end ("after writing chunk 64 the size is 1017856, the end
   of the file is 0xf9000"). The cached size is the larger of the two;
   only a truncate lowers it.
4. **The lists.** The full LTP list on main's scan image with main's runner: 1144 PASS, 166 FAIL, 27 CRASH, 2 TIMEOUT, 3 EXECFAIL, 4 WARN, 449 TCONF against main's 1137, 172, 26, 3, 3, 5, 449. ftest01, ftest03, ftest04, ftest05, ftest07 and ftest08 FAIL to PASS, getrusage04 FAIL to PASS, msgstress01 WARN to PASS; fanotify13 is killed by the wall clock on both kernels, and send02 fails in main's scans as well and passes alone four times of four.

**Performance.** Tier 1 on the release kernel: 25 of the 26 rows in band on the first boot (banners 1, panics 0, TERM 8, tick 100/s on both CPUs, null 56 ns, read 383 ns, write 72 ns, nanosleep p99 1.066 ms); `op_clock_gettime_avg_ns` read 108 ns against 85.5 ± 17.1, and by the rerun-once rule Tier 1 was taken again and read 84 ns, in band. The rerun's own row out of band was `fork_per_s` at 0.03 against 0.07 ± 0.01, a count of one to four forks in the window, which the first boot read at 0.07; the rerun ran with one other session's virtual machine on the host. Tier 2, same host, this tree's release kernel beside main `8766d5125`'s, the boards with equal `p1_null` and `p1_clock` rows (0.040 to 0.050 and 0.060 µs): 25 of the 28 compared rows within 4 percent or better. The first pair read `p6_mkdrmdir` 66.965 against 46.035 µs, `p6_unlink` 21.520 against 13.144 µs and `p6_write_fsync` 6289 against 5874 µs; four more boards of this tree and three of main were taken in one time window, with boards of the trees after 7, 14, 17 and 18 commits between them. Medians over all boards: `p6_mkdrmdir` 41.5 against 43.5 µs, `p6_unlink` 12.2 against 11.1 µs (+9.5 percent, inside the 20 percent band), `p6_write_fsync` 6078 against 6117 µs; one kernel's own boards spread as wide (the tree after 14 commits read 27.7 and 49.7 µs on `p6_mkdrmdir`), and the points after 7 and 14 commits read lower than both (28.9 to 33.7 µs). The first board was an outlier, not a regression.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64, the three kernel commits on the three architectures each; the
minimal-system boots at 2G, 4G and 8G; the riscv64 boot check; the
reproducers 27 times; the unit suite on x86_64 (3414 passed),
riscv64 (3526 passed) and aarch64 (3264 passed and 3 failed; the three
failures are the `kprobe` argument capture tests that fail on main
too); LTP's full list against main's scan of the same image and the
same runner; Tier 1 and Tier 2 of the performance gate on the release
kernel with the board of main's release kernel beside it; thirty boots
of the stock OH image.

## Grows-down, CPU time, splice and page-table walks round (2026-12-19):
## a mapping with MAP_GROWSDOWN did not grow, a timer interrupt charged
## two jiffies, splice waited on a descriptor that cannot take part,
## and two walks cost the length of an address range (ltp-cputime and
## ltp-sched lanes)

Evidence: LTP mmap18, getrusage04, splice07 and mallocstress alone and
in the full list, before and after; the mmap, mremap, mlock, madvise,
mincore and msync families (178 tests) and the memory families (133
tests) on the kernels before and after; the probes `hugefault`,
`rusage_group`, `splice_matrix` and `sigrate`; the unit suites of the
three architectures; the gate. Report:
`docs/test/2026-12-19-growsdown-cputime-splice-and-page-table-walks.md`.

1. **A mapping flag is honored (`e3858f70b`, `eae3255a7`).** MAP_GROWSDOWN
   was accepted and ignored, and every growth was answered from one
   bound of the main stack. The growth follows `expand_downwards`
   (lowest mappable address, the task's own RLIMIT_STACK, the guard gap
   of 256 pages to the mapping below), and the free-area search and
   the hinted placement keep that gap free, as the reference's
   `vm_start_gap` does. LTP mmap18: 2 of 4 before, 4 of 4 now.
2. **A charge takes the event's unit (`903c058d2`).** A timer dispatch
   that ran late charged the interrupted task every jiffy it carried;
   a task's time moved in steps of 20 ms and more, and LTP getrusage04
   failed in 6 of 7 scans. One jiffy per interrupt on the task, the
   whole count on the CPU's line of `/proc/stat`.
3. **A group quantity is read from the group (`62a68f26b`).**
   RUSAGE_SELF, `times()` and the leader's `stat` entry read the
   calling task alone: `rusage_group` read 0 us of growth over 300 ms
   of a member's run, 270 to 290 ms after the change. The ring is
   walked from the leader, where the members that left deposited their
   time; the fold at an exit clears the member's counters.
4. **The capability check comes before the wait (`2726079c3`,
   `abca60c99`).** splice read the pipe before it looked whether the
   target could take spliced output, and never returned with an epoll,
   eventfd, signalfd, pidfd or io_uring descriptor as the target. The
   reference refuses by the file's operations before any data moves.
   The matrix probe went from 190 to 286 of 289 cells equal to the host
   kernel; LTP splice07 passes 431 cases with 0 failures. timerfd's
   descriptor is open for reading and writing.
5. **A walk over an address range follows the page tables
   (`edefbb9b9`, `4d58c702b`).** mprotect read four entries per 4 KiB
   of an untouched range with interrupts off: 214 ms per terabyte, 2.9
   us now. The teardown of a mapping paid a writer-lock cycle and a
   remove and re-add in the VMA tree per 256 pages once one page of
   the range had page-table state: 324 ms for 1.2 TB and 16 s for 62
   TB, 5.8 to 6.8 us now at every size; LTP mallocstress was killed by
   its watchdog in every scan and passes.

**Performance.** Tier 1 on the release kernel, three quiet boots: the
first read 25 of 26 rows in band (banners 1, panics 0, TERM 6, REFUSED
0, tick 100/s on both CPUs, syscalls 8395/s, null 63 ns, read 378 ns,
write 68 ns, nanosleep p99 1.042 ms) and `op_clock_gettime_avg_ns` at
111 ns against 85.5 ± 17.1; the rerun read 83 ns there, in band, and
its own row out of band was `syscalls_per_s` at 5333 against 7067 ±
1413, the boot whose services start late (5313 and 5411 on trees
without this round); the third boot passed all 26 rows (syscalls
8001/s, clock_gettime 79 ns, null 69 ns, read 388 ns, write 68 ns,
TERM 8). Main's own gate of the day read clock_gettime at 108 ns on
its first boot and 84 on the rerun. Tier 2, this tree's release kernel
beside main `ff9c61ce0`'s, one board each with equal `p1_null` and
`p1_clock` rows (0.050 and 0.060 µs): 29 rows, none outside ±20
percent (context switch 0.160 against 0.155 µs, fork+exec 72.6 against
72.8 µs, fork+exit 40.1 against 40.4 µs, pipe 0.301 against 0.300 µs,
mkdir+rmdir 52.8 against 57.0 µs, unlink 21.0 against 20.7 µs,
write+fsync 5874 against 6306 µs).

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the minimal-system boot at 2G; the riscv64 boot check; the
unit suites of the three architectures; LTP's full list against main's
scan of the same image and the same runner (1147 PASS, 162 FAIL, 26
CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 449 TCONF against main's 1144,
166, 27, 2, 3, 4, 449: mallocstress, mmap18 and splice07 FAIL to PASS,
send02 FAIL to PASS in this scan); Tier 1 three times and Tier 2 of the
performance gate on the release kernel with the board of main's
release kernel beside it.

Builds of x86_64 (debug and release), riscv64 and aarch64, rc 0
each; the minimal-system boot of the debug kernel at 2G; the riscv64
regression boot with rc 0; the unit suites and the full LTP list as
above.

The performance part of the first gate, on the tree before main moved
and beside main `8766d5125`'s release kernel: Tier 1 with one row out
of band (`fork_per_s` 0.05 against 0.07 ± 0.01, the row that counts one
to four forks in its window) and Tier 2 with one row outside the band
in its one pair (write+fsync 7943 against 6475 µs). It is superseded
by the following.

Tier 1, the release kernel of the tree that lands, three quiet boots.
The first read 25 of the 26 rows in band (banners 1, panics 0, TERM 6,
REFUSED 0, tick 100/s on both CPUs, syscalls 8395/s, idle 97.2 %,
context switches 3239/s, free memory 1594 MB, null 63 ns, read 378 ns,
write 68 ns, nanosleep of 1 ms p99 1.042 ms) and
`op_clock_gettime_avg_ns` at 111 ns against 85.5 ± 17.1. By the
rerun-once rule Tier 1 was taken again: clock_gettime 83 ns, in band;
the rerun's own row out of band was `syscalls_per_s` at 5333 against
7067 ± 1413, the boot in which the services start late (5313 and 5411
were read on trees without this round). The third boot passed all 26
rows (syscalls 8001/s, clock_gettime 79 ns, null 69 ns, read 388 ns,
write 68 ns, TERM 8). Main's own gate of the day read clock_gettime at
108 ns on its first boot and 84 on the rerun.

Tier 2, pbench, this tree's release kernel beside main `ff9c61ce0`'s
release kernel, one board each, with equal first rows (p1_null 0.050
and p1_clock 0.060 µs on both): 29 rows, none outside ±20 percent
(context switch 0.160 against 0.155 µs, fork+exec 72.6 against 72.8 µs,
fork+exit 40.1 against 40.4 µs, pipe 0.301 against 0.300 µs, mkdir+rmdir
52.8 against 57.0 µs, unlink 21.0 against 20.7 µs, write+fsync 5874
against 6306 µs).
## HDF io-service round (2026-12-19): the kernel has the two
## io-service devices the image binds by name, and usb_host of the
## stock OH image no longer segfaults in every boot (stack16 lane)

Evidence: the kernel's log of the stock OH image on the debug kernel
before and after (four `usb_host` segfaults between 1.8 s and 2.0 s in
every boot before, none after; usb_host not running before, running
with five threads after, and up again after a stop and a start by
hand); the `hdfsvc` probe on the kernels before and after (ENOENT at
the first check before, 32 checks pass after); three hardware
breakpoints on a running boot that showed the listener list never made
and its initializer never entered; the unit suites of the three
architectures; the gate. Report:
`docs/test/2026-12-19-hdf-io-service-devices.md`.

1. **Every interface the image binds by name exists** (`3e4696e38`).
   The USB PnP manager of usb_host binds the kernel service
   `hdf_usb_pnp_notify_service` before it makes its listener list; the
   device manager and every device host listen on `hdf_kevent`. The
   product's device list declares both for the kernel and neither node
   existed: the bind returned NULL, the initialization returned before
   the list was made, and the next listener registration faulted on a
   list head that was still zero. The kernel has both devices now, in
   the reference's shape (`kernel/src/drivers/hdf_service.rs`: one
   client per open file, `HDF_WRITE_READ` with the 40-byte argument and
   the reply layout of the raw `HdfSBuf`, the four listener ioctls,
   poll on the file's own wait queue, the HDF status as the return
   value). The service's answers are the reference's answers where it
   finds no USB device. The listener threads of the userspace sleep in
   poll with no CPU time (two threads, 0 ticks over 5 s); a poll
   without the wait queue would re-check every 10 ms in every host.
2. **A cause written for a failure names the call that returned it**
   (`88335b1a4`). A comment of 2026-10-21 named a missing
   `/sys/bus/usb/devices` as the cause of the fault; the directory
   existed, and the failing call was `HdfIoServiceBind`. The comment
   is corrected, and the coding standard takes the rule (section 5,
   rule 59).

**Performance.** On main `1d8a39512` (the commits were first gated
on `ff9c61ce0`, with the same verdicts). Tier 1 on the release kernel:
23 of the 26 rows in band on the first boot and 24 on the isolated
rerun; the row out of band on every boot, `op_clock_gettime_avg_ns`,
read 107 to 114 ns here and 110 to 116 ns on main's kernel taken by
turns on the same quiet host. Tier 2 beside main's release kernel,
four pairs of boards taken one after the other: `p1_null` 0.050 against 0.050 µs,
`p1_clock` 0.060 against 0.060 µs, `p2_ctxsw` 0.155 against 0.168 µs,
`p4_fork_exit` 40.495 against 40.210 µs, `p4_fork_exec` 72.805 against
72.690 µs, `p6_stat` 0.351 against 0.351 µs, `p6_openclose` 0.661
against 0.661 µs, `p6_getdents` 31.839 against 31.804 µs,
`p6_read_cached` 0.892 against 0.897 µs, `p6_write_fsync` 6242
against 6124 µs, `p6_append` 0.761 against 0.761 µs, `p6_mkdrmdir`
62.757 against 65.247 µs, `p6_unlink` 20.668 against 21.175 µs,
`p7_sleep1ms` 4.240 against 4.240 µs. The change adds no code to the
path of a system call that is not an ioctl on the two files, and one
comparison of the file's operations table to poll.

**The gate.** Builds of x86_64 (debug and release), riscv64 and
aarch64; the minimal system at 2G, 4G and 8G; the riscv64 boot check;
the `hdfsvc` probe three times (32 checks); the unit suites: x86_64
3479 passed, riscv64 3580 passed, aarch64 3318 passed and 3 failed
(the `kprobe` argument capture tests that fail on main); the full LTP
list 1144 PASS, 163 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 5 WARN, 2
POISON, 449 TCONF against main's 1147, 162, 26, 3, 3, 5, 0, 449
(the two stalls are on main's kernel as well: run alone on fresh boots, 11 of 11 passes here, one stall of 11 there); Tier 1 twice; Tier 2 in four interleaved pairs; thirty
boots of the stock OH image, 30 of 30 at the lock screen.

## Persistent-log flush round (2026-12-23): the log thread allocates
## nowhere under the ring's reader lock (fmtfix lane)

Evidence: the kernel's log of the stock OH image on the debug kernel
before and after (one boot of the unmodified kernel on 2026-12-12
against eight boots of the fixed kernel from 2026-12-12 to 2026-12-23);
the unit suites of the three architectures; the LTP full list; the
gate. Logs: `rux-agents/fmtfix/run/oh-pkbase-serial.log` and
`oh-{pkfix1,pf1,pf2,pf3,gk1,gk2,gk3,gk2}-serial.log` in the same
directory.

1. **The allocator runs in no section that holds a spin lock with
   interrupts off, a kernel thread's section included** (`e6f98e737`).
   The thread that flushes the printk ring to `/var/log/kmsg` every
   30 s staged up to 512 records inside the ring's reader lock: with
   interrupts off it rendered every record into a freshly grown vector
   and pushed the vectors onto another, thousands of allocations while
   holding the lock. Before, on the unmodified kernel (2026-12-12):
   `DEADLOCK: spinlock stuck cpu=2 lock=0xffffffff80873da0` at 70 s,
   then `BUG: hard lockup - CPU#5 stuck for 10s!` at 105 s with
   `PID: 303 Comm: klogd`, the instruction pointer in
   `RawSpinlock::lock`, the lock `0xffffffff80873da0` (the page
   cache's write lock), and the call trace
   `PageCache::shrink <- kmalloc <- RawVecInner::reserve <-
   for_each_prefixed_line::<flush_once>`. The allocation had entered
   the slab path's synchronous reclaim, which then took a lock of its
   own. After, on the fixed kernel: eight boots and no hard lockup
   report (one of the eight, on 2026-12-12, reported another lock
   stuck, `0xffffffff80873620` at 72 s, which this round does not
   touch; the other seven reported none). The flush now holds the
   reader lock for one bounded copy of a record's fields and its
   fixed-size text array (`copy_record_raw`) and renders and allocates
   outside the lock (`collect_lines`), the way the syslog readers in
   the same file already did. The slab side has refused reclaim from
   every context that cannot sleep since `2f5fbe347`. The coding
   standard's section 3, rule 2, takes the incident. The unit test is
   `kernel/src/tests/printk_flush.rs`: the collected lines against an
   independent rendering of every record, oldest first, the window
   closed at the bottom and open at the top, an unpublished sequence
   skipped.

**Verification.** Unit suites on the committed tree: x86_64 3498 of
3498, riscv64 3600 of 3600, aarch64 3338 of 3341 (the three are the
kprobe failures main carries). LTP, the full list of 1,795 tests on
x86_64 with KVM: 1144 PASS, 165 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL,
4 WARN, 1 POISON, 449 TCONF against main's 1144, 163, 26, 3, 3, 5, 2,
449; three tests better, three worse, and every worse one rerun alone
on both kernels: getrusage04 and kill02 pass two of two on each (host
load), ftest01 stops without a report in one of five runs on each
kernel, the same stall on main.

**Performance.** Tier 1 on the release kernel, three boots: all rows
in band on the first and on the third; the second read
`op_write_avg_ns` at 91 (band 68.5 ± 13.7) and `fork_per_s` at 0.10
(band 0.07 ± 0.01). Across the three the write row read 63, 91 and 64
with the 99th percentile at 1000 ns each time and one write of 208,
385 and 333 ms; the first boot overlapped another virtual machine and
the other two none. The flush runs once in 30 s and is on the path of
no system call.

## Sleeping-mutex round (2026-12-23): the hand-made hand-off of the
## sleeping mutex could lose a wake, and tasks slept behind a free
## lock; the mutex has the reference's shape (stack16 lane)

Evidence: the LTP ftest slice on the debug kernel before and after
(about 7 stalls in 230 boots before, 0 in 150 after); the full LTP
list, in which ftest02 and ftest05 passed in the scan after each had
stopped it once on main's kernel; the model's step-by-step strand of
the old protocol beside the same steps of the new one; loom at
preemption bound 3 with no timer (twelve scenarios) and kani (four
proofs) on the kernel's steps; the unit suites of the three
architectures; the gate. Report:
`docs/test/2026-12-19-sleep-mutex-handoff.md`.

1. **A release of the sleeping mutex wakes through the wait list, so
   no step leaves the lock free with nobody owing a wake**
   (`f1eca6756`). The hand-off protocol of R84/R85 (a wake token per
   waiter, a count of waiters as the gate for newcomers, a hand-off
   epoch) woke the first waiter at every nesting level. Woken while
   the owner still held the lock, that waiter spent its token, failed
   and left the queue; an outer release running in that moment found
   the queue empty and dropped its wake. The woken waiter registering
   again and a newcomer then parked behind a free lock. A 5 s
   self-wake timer bounded the stall until `155c173ca` removed it
   (2026-12-11); from then on the stall was permanent, in about 3
   boots of 100 of the LTP ftest slice: the file system's big lock
   free, five or six waiters in state D, every later user of the file
   system behind them. The mutex now has the reference's shape
   (`kernel/locking/mutex.c`): one owner word with the waiters,
   hand-off and pick-up bits; a FIFO wait list under one spinlock,
   each waiter's node on its own stack (INV-SY-9); an unlock that
   frees the word and then wakes the first waiter under the wait
   lock, or makes that waiter the owner when the hand-off is
   demanded. A waiter is on the list with its sleep state set before
   it tries the lock, so the release finds it there. Bug class
   closed: the lost hand-off (a liveness defect of safe code), closed
   by construction and not by a timer.
2. **A guard dropped by a task that does not own the lock panics at
   the use site** (`SLEEPMUTEX-RELEASE-NOT-OWNER`), on every path:
   also on the nested release, and also when there is no nesting
   level (`ed14c5524`). The panic names the guard (who took it,
   where) beside the owner word. The old code subtracted one from the
   nesting level whatever task dropped the guard.
3. **A verification model carries exactly the mechanisms of its
   kernel, and its sync check is a gate** (`e63b0c344`,
   `fc8048bd0`). The model had kept the timer the kernel lost, so it
   stayed green while the kernel could strand;
   `scripts/verify_sync_check.py` reported the model out of sync on
   main for eleven days. The model now carries the kernel's four pure
   steps, compared textually (INV-M0 to INV-M6); the old protocol
   stays in it as the planted bug (`legacy::TokenMutexState`), and
   its loom scenario ends with the strand. The coding standard takes
   the rules (section 3, rule 25; section 9, rule 19).
4. **A hand-over of the sleeping mutex runs only while the owner word
   still names the releasing task** (`43c2b8f97`). The first day of
   the reference shape handed an rt lock over to the RT-class waiter
   it had picked also after the release exchange; a caller that took
   the free lock in between was made a second owner of the ext4 big
   lock. 9 of 20 boots of the OpenHarmony image stopped at the release
   check (2026-12-23). Evidence: the loom scenario with an RT-class
   waiter and a caller at the lock passes on the fix, and the old
   shape ends with `two owners` (a take finds another task's guard);
   the unit suite's rt hand-over check (300 rounds); the gate's
   series of the final kernel, 30 of 30 boots at the lock screen and
   no panic.
   Bug class closed: two owners after a hand-over, a state no word of
   the lock can show once it has happened, closed by construction,
   with checks at the hand-off and at the release. The model had left
   RT mode out ("it only changes which waiter"); it carries the mode's
   control flow now (section 9, rule 19).

**Performance.** On the release kernel of the tree of the nine commits
(gated as `773fd4f7a`, landed as `ed14c5524` with the same kernel
tree), beside main's release kernel of the HDF round
(`bzImage-hdf3-rel`) on the same host. Tier 1: 25 of the 26 rows in band on each of two boots;
the one out of band, `op_clock_gettime_avg_ns` (106 and 115 ns against
85.5 ± 17.1), reads 108 and 112 on main's kernel of the day and 109
on the kernel before the fix in the same hour: the row has two levels
on this host, 78 to 94 and 107 to 116 ns, whatever the kernel (the
report lists the readings since 2026-12-12). Null 63 and 66 ns (56 and
59 on main's kernel in the comparison), read 387 and 384 ns, write 67
and 69 ns. Tier 2 beside main's board, one board each in the same gate
run: every row within 20 percent or better, the widest `p6_unlink`
7.5 percent higher and `p6_append` 12 percent lower; `p6_mkdrmdir`
35.54 against 36.79, `p6_write_fsync` 5996 against 5911.

The gate before the hand-over fix (the tree of 2026-12-22,
`run/gate-mutex.d/perf.log`): Tier 1
24 of the 26 rows in band. The two out of band, `syscalls_per_s` 5515
(floor 5654) and `fork_per_s` 0.03 (band 0.07 ± 0.01), read 5606 and
0.03 on main's kernel in the last accepted gate; `op_clock_gettime_avg_ns`,
out of band there at 107 ns, is 80 ns here; null 65 ns, read 388 ns,
write 70 ns, nanosleep-1ms p99 1.045 ms. Tier 2 (microseconds):
`p1_null` 0.040 against 0.050, `p1_clock` 0.060 against 0.060,
`p2_ctxsw` 0.150 against 0.150, `p4_fork_exit` 42.05 against 41.13,
`p4_fork_exec` 75.39 against 74.40, `p5a_pipe` 0.311 against 0.280,
`p6_stat` 0.361 against 0.361, `p6_openclose` 0.661 against 0.681,
`p6_getdents` 31.47 against 31.88, `p6_mkdrmdir` 44.06 against 37.99,
`p6_unlink` 9.95 against 9.59, `p6_append` 0.561 against 0.671,
`p6_write_fsync` 6556 against 7054, `p7_sleep1ms` 3.332 against
3.308. Every row is within 20 percent of main's board or better; the
rows that take the file system's big lock by name (`p6_mkdrmdir`,
`p6_unlink`) read 16 and 4 percent higher on this one pair, which
single boards do not resolve.
## Wakeup preemption, pid width, kprobe context and image records
## round (2026-12-19): a wakee held back by its measured wait, a pid
## read in 64 bits, a kprobe context that lost its first argument on
## aarch64, and an exec image whose records the fault could not read
## (ltp-starve, ltp-small and ltp-exec lanes)

Evidence: LTP starvation and the scheduler and sleep families (120
tests) alone, twice each, on main, on the kernel with the wakeup gate
removed and on the kernel with the reference's rule in its place; the
probe `sigrate`; six Tier 2 boards, two per kernel, on a host without
another session's virtual machine; LTP sched_getparam03, sched_setparam04
and sched_rr_get_interval03 alone; the probe `selfdiscard` on the host
kernel, on main and on the kernel of this round; the exec, fork, clone,
mmap, madvise, mprotect, mremap, mincore, msync, brk, ptrace and mlock
families (195 tests); the unit suites of the three architectures, the
three kprobe tests of aarch64 failing on main and passing here; six
boots of the stock OH image beside six of main; the gate. Report:
`docs/test/2026-12-19-wakeup-preemption-pid-width-kprobe-and-image-records.md`.

1. **A wakeup is decided by the comparison of the wakee with the tasks
   it may displace (`95a1ff594`).** A wakee that had last run less than
   one wakeup granularity earlier was never poked in on a busy CPU and
   ran only when its incumbent reached a scheduling point in its
   favor: a parent and the child that signals it, pinned on one CPU,
   exchanged 40 signals a second and 73,766 with the comparison alone;
   LTP starvation was killed by its time limit on every run and passes.
   The reference's present rule was measured in the same experiment
   and not taken: `p2_ctxsw` 0.195 µs against 0.155 and 0.165 µs,
   `p5a_pipe` 0.330 and 0.381 µs against 0.301 µs, on two boards each.
   Divergence D-14 is closed.
2. **A fixed-width argument is read at its width (`72ecef46e`).** The
   negative-pid check of seven scheduler syscalls read the 64-bit
   register; -1 passed zero-extended by a raw `syscall()` was taken as
   pid 4294967295 and answered ESRCH where the reference answers EINVAL
   (LTP sched_getparam03, sched_setparam04, sched_rr_get_interval03).
3. **A table of offsets into the trap frame is checked against the
   frame (`8f0766bb9`).** The kprobe context of aarch64 put the pc in
   the slot of `sp`, and a static fire handed its builder the entries
   of the arguments it was not given as (0, 0), which is `x0` on
   aarch64: every program attached to a static site read 0 as its
   first argument, and the unit tests, which read the argument at
   the offset of another architecture, failed three rows on aarch64
   from the day the port landed. The table is now compared with
   `offset_of!` on `PtRegs` of each architecture and a program reads
   back the pc and two arguments of one fire.
4. **A record of a mapping names where its pages are read
   (`c95174443`, `e8dc39e1d`).** One file record covered a whole
   segment of an exec image, and the fault paths read a file record
   only through a descriptor number, which an exec image does not
   carry: a page of the program's own image dropped by
   madvise(MADV_DONTNEED) came back as a zero page, and the next call
   into a discarded text page faulted (probe `selfdiscard`). The
   segment is a file record over its file data and an anonymous record
   over the rest, as the reference's `elf_map` and `set_brk`; the fault
   reads the file record through the file it keeps. The probe's four
   checks print the same on this kernel as on the host kernel.

**Performance.** Tier 1 on the default release kernel, 26 of 26 rows in
band: tick 100.0 a second, syscalls 8104 a second, null call 68 ns,
clock_gettime 83 ns, read 393 ns, write 67 ns, nanosleep of 1 ms p99
1.065 ms. Tier 2, pbench medians in µs against main `98626ae93` in
three interleaved pairs with `p1_null` and `p1_clock` equal: no row
slower in two pairs (`p2_ctxsw` 0.155, 0.165 and 0.150 against 0.155,
0.175 and 0.165; fork and exec 77.9, 76.9 and 74.9 against 77.5, 73.8
and 75.0; write and fsync 6326, 6332 and 6748 against 5831, 6141 and
5902). Same-rig A/B of the wakeup rule on one CPU holding both sides
of a signal round trip (`sigrate`): 40 signals a second with the gate,
73,766 with the comparison alone. The gate was taken twice more
after main moved by kernel changes of other lanes; on the last base,
`45b2e3222`, in six interleaved pairs with the kernel of that main:
`p2_ctxsw` 0.140 to 0.165 against 0.170 to 0.180 µs, fork and exec 72.7
to 77.6 against 73.0 to 83.4 µs, no row slower in two pairs.

**The gate.** Builds of the three architectures; the unit suites x86_64
3500 of 3500, riscv64 3601 of 3601, aarch64 3330 of 3330; the probe
`selfdiscard` on the debug and on the release kernel; the full LTP list
1148 PASS, 161 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 4 WARN, 1 POISON,
449 TCONF against round 7's 1147, 162, 26, 3, 3, 5, 0, 449; Tier 1 and
Tier 2 as above; six boots of the stock OH image beside six of main,
12 of 12 at the lit screen. On the last base, `45b2e3222`, the tree
merged: the unit suites x86_64 3529 of 3529, riscv64 3630 of 3630,
aarch64 3359 of 3359; the full LTP list 1151 PASS, 150 FAIL, 26 CRASH,
2 TIMEOUT, 3 EXECFAIL, 4 WARN, 0 POISON, 459 TCONF against main's own
scan of the same main (1147, 163, 26, 3, 3, 4, 0, 449), nothing worse;
Tier 1 26 of 26 on the rerun (clock_gettime 82 ns; 107 ns on the first
boot); nine boots of the stock OH image beside nine of main's kernel,
8 and 9 at the lit screen, the one other boot of the class the OH
stability patrol works on (a boot that stays at the logo); over the
three passes of the gate, 21 boots beside 21, 20 and 21.

## Open with O_DIRECTORY on a link, the rounding of a pipe size, an
## appending pwrite and the check at syscall entry round (2026-12-23):
## three differences of the syscall interface found by LTP, and a check
## that reported a task which had only moved to another CPU (ltp-small
## and ltp-exec lanes)

Evidence: the probe `nofollow` on the host kernel and on the kernel of
this round; the open, fcntl, pipe, pwrite and link families of LTP
(117 tests) alone, twice on each kernel, in turn; LTP dio_sparse alone,
eleven boots per kernel in turn, for the check; the unit suites of the
three architectures; the gate; 88 Tier 2 boards in turn over seven
kernels of one tree for the null call. Report:
`docs/test/2026-12-23-open-nofollow-pipe-size-pwrite-append-and-entry-check.md`.

1. **A call that takes its own lookup path carries the flags of the
   call.** `file_opendir` looked the name up without O_NOFOLLOW:
   `open(link, O_DIRECTORY | O_NOFOLLOW)` on a link to a directory
   opened the directory, where the reference answers ENOTDIR (`do_open`
   with LOOKUP_DIRECTORY). The removal of a directory tree tells a
   directory from a link to one with this call (the `rmobj` of the LTP
   library): LTP lchown03, mknod07 and mknodat02 walked through a link
   looping into its parent directory and left the tree behind. The
   probe `nofollow` gives the same nine answers on the host kernel and
   this one.
2. **A size the ABI rounds is rounded by the reference's rule.**
   F_SETPIPE_SZ answered EINVAL for a request below one page and
   rounded the rest up to a multiple of the page size; the reference's
   `round_pipe_size` grants one page to a request below one page and a
   power of two above it. LTP pipe2_04 passes.
3. **A rule that governs a write is applied before the position is
   chosen.** pwrite64 handed the caller's offset to the buffered and the
   direct ext4 paths before the appending rule of `File::write_at`
   could apply: a write at offset 0 on a descriptor opened with
   O_APPEND overwrote the start of the file. The ext4 backend is given
   the sentinel `u64::MAX` and resolves the end of the file under its
   own lock, as the plain write does. LTP pwrite04 and pwrite04_64
   pass.
4. **A check that runs with interrupts enabled compares two quantities
   a preemption cannot part.** The check of the identity at syscall
   entry (`CURRENT-LIE`) read the CPU number and indexed that CPU's
   rows in two later steps; a task preempted between them and resumed
   on the other CPU read the first CPU's record after that CPU had
   moved on, and reported itself: eighteen false lines in eleven runs
   of dio_sparse, no task under a foreign identity in sixteen stops
   under gdb. The check reads the running task with the one-instruction
   load of the slot and compares the entry frame with that task's own
   kernel stack, two quantities that move with the task: none in
   eleven runs taken in turn.

**Performance.** The gate read the null call (`pbench p1_null`) at
0.040 µs on main's kernel and 0.050 on this one, three pairs the same,
about 3 ns a call. The 3 ns are not the price of the check. Eight
boards of each of eight kernels of one tree, in turn: main 0.0440 to
0.0446 µs a call (mean of the million calls), this tree with the old
check 0.0441 and 0.0444; the check of this round 0.0476, the same check
without its load of the task's stack bottom 0.0473, two other forms
that keep the old check's loads 0.0467 and 0.0478; the old check once
more, with 80 bytes of a function nobody calls placed in front of
`schedule_mode`,
0.0462 µs and 54.1 ns of wall, 2 ns above the
same tree without those bytes. The symbol tables say what the six slower builds share:
`schedule_mode` is 80 bytes longer (one code generation unit and LTO:
the new line the report prints changes what is inlined there) and the
3,587 functions after it, the whole of the syscall body, sit 80 bytes
further. The null call of this kernel depends on where its code sits; that is
left open and is counted as a finding, not as a cost of this round. The
1 ns that remains is the change itself. The check under a pin
(`percpu::pin()`) costs 9 ns a call and was let go of.

**The gate.** Tree `d9967a567`. Builds of the three architectures rc
0; the minimal image boots with 2G, the riscv64 regression boot is
clean. Unit suites x86_64 3573 of 3573, riscv64 3674 of 3674, aarch64
3403 of 3403. LTP over the full list: 1158 PASS, 157 FAIL, 26 CRASH, 3
TIMEOUT, 3 EXECFAIL, 1 WARN, 0 POISON, 447 TCONF, against 1151, 150,
26, 2, 3, 4, 0, 459 on main `4c7ea6a03`: eight rows pass that did not
(the six of this round, `rename11` and `renameat01`), the rows that
look worse pass alone on both kernels (one precision row, nine rows
behind a test the runner stops at its time limit). Tier 1: 24 of 26
rows in band on the first boot and on the isolated rerun, each time
the host's two-level `op_clock_gettime` row or two rows that move
between boots of one kernel. Tier 2, three pairs: the rows outside
20% are the null call above and rows that eight later boards of the
same kernel read at main's value. The stock OH image: three boots of
each kernel, six at the lock screen.

## The order of the checks of a call that sets the clock, and the
## ioctls of the random device nodes round (2026-12-23): two
## differences of the ABI found by LTP (ltp-exec and ltp-small lanes)

Evidence: the host table of the round before (the static LTP binaries
of the image run on the host kernel: both tests pass there); the
reference source; the unit suites of the three architectures; the
time, timer, ioctl and polling families of LTP (57 tests), nine runs
on each kernel, in turn; the gate. Report:
`docs/test/2026-12-23-settimeofday-order-and-random-device-ioctls.md`.

1. **A call answers its arguments before it asks for a capability.**
   `clock_settime` and `settimeofday` asked for CAP_SYS_TIME before
   they looked at the time: a caller without the capability that
   passed a second before the epoch was answered EPERM, where the
   reference's `do_sys_settimeofday64` answers EINVAL. The order is
   the reference's now, the range of the time too (the epoch to
   TIME_SETTOD_SEC_MAX) and the range of the zone (fifteen hours west
   or east); the checks are one function. LTP settimeofday02 passes.
2. **A request of the ABI is answered by the node it names.** The
   random device nodes left every request to the other handlers of the
   ioctl, and `/proc/sys/kernel/random/entropy_avail` did not exist.
   The nodes answer the requests of the reference's `random_ioctl`,
   and the count and the file are one constant (256 bits). LTP ioctl07
   passes.

**Performance.** Nothing of the round is on a path that a load repeats: the two
entries that set the clock run once per call that sets it, the
requests of the random nodes once per request, and the ioctl gets one
comparison of the file's operations after its dispatch by access token.
The probes nearest to the change read the same on the two kernels.
Tier 2, three pairs, six boards: `p1_clock` (clock_gettime, in the file
of the change) 0.060 µs at the median on all six boards (means over the
million calls 0.067 on main, 0.066 here) and `p1_null` 0.050 on all six
(means 0.048 and 0.049 on main, 0.047 here). Tier 1:
`op_clock_gettime` 120 ns on the first boot, 107 against 103 on main in
the interleaved rerun of the same evening, both at the upper of the two
levels the row has on this host; `op_null` 58 against 59.

**The gate.** Tree `4b554c44c`. Builds of the three architectures rc 0; the
minimal image boots with 2G, the riscv64 regression boot is clean. Unit
suites x86_64 3610 of 3610, riscv64 3711 of 3711, aarch64 3440 of
3440. LTP over the full list: 1161 PASS, 143 FAIL, 26 CRASH, 3 TIMEOUT,
3 EXECFAIL, 2 WARN, 0 POISON, 457 TCONF, against 1158, 157, 26, 3, 3,
1, 0, 447 on main `439f52581`: four rows pass that did not (the two of
this round, and `clock_gettime01` and `send02`, two rows that change
between scans of one kernel), and nine `fanotify` rows reach the TCONF
of their class. Three rows look worse by class: `sigwaitinfo01` from
FAIL to TIMEOUT, the same kill at the 30 s limit in both scans (killed
on the host kernel too); `msgstress01` from PASS to WARN, its own
runtime running out while it forked, alone twice on each kernel it
passes twice here and passes once and warns once on main; `fanotify13`
from TIMEOUT to TCONF, it reached its TCONF. Tier 1: 25 of 26 rows in
band, `op_clock_gettime` 120 ns (the row has two levels on this host);
in the interleaved rerun main read 103 and this tree 107. Tier 2, three
pairs: the rows outside 20% are in single pairs (`p5b_dgram_recv_peek`,
`p5c3_stream_wrecv`, `p5a_pipe`, `p5c_stream_write`, and `p6_mkdrmdir`,
faster); no row is slower in two pairs. The stock OH image: three boots
of each kernel, six at the lock screen, no panic.

## Eight differences of the ABI found by LTP in one round: the descriptor
## of mmap, the directory of a link and of a rename, the one inode behind
## the names of a file, the dentry of a memfd, the name of an interface
## by its index, the seals of a punch hole, the layout of a direct
## request (2026-12-24) (ltp-exec and ltp-small lanes)

Evidence: the host table of the round before (the static LTP binaries
of the image run on the host kernel: the five tests pass there); the
reference source; the unit suites of the three architectures (50 rows
new, each test run once without its change); the guest probes `link05q`,
`mfdopen` and `diolayout`; the families of this round (516 tests), three
runs on each kernel in turn; the gate, twice. Report:
`docs/test/2026-12-24-mmap-descriptor-link-directory-one-inode-memfd-dentry-ifname-seals-and-direct-layout.md`.

1. **A call takes its descriptor where the reference takes it.** `mmap`
   answered EINVAL for a length of zero before it looked at the
   descriptor, where `ksys_mmap_pgoff` reads the descriptor first (EBADF
   for a closed one and for one opened with O_PATH). LTP mmap08 passes.
2. **The cached inode of a directory is refreshed after every entry
   brought into it.** link refreshed the target's only and rename
   neither of its two; a directory that grew with the entry kept its old
   size in the cache, and the lookup of every name past the first block
   answered ENOENT. LTP link05 passes (on the kernel of main every one
   of its 999 stats failed).
3. **One object per on-disk inode.** A lookup that missed the dentry
   cache made a new VFS inode for a number the inode cache held, and
   the names of one file showed link counts of their own:
   INV-ICACHE-IDENTITY was written down and not kept. `ext4_iget` gives
   back the inode the cache holds.
4. **A file the ABI names through `/proc/<pid>/fd` carries a dentry.**
   A memfd had none, and the open through the magic link went on to
   create a file under procfs. LTP memfd_create01 passes.
5. **The rules of a call with several modes are asked where the
   reference asks each.** `fallocate` on tmpfs asked the seals before
   the mode; the reference refuses a punch hole under the write seals
   and grants a plain allocation under them.
6. **A request of the ABI is answered.** SIOCGIFNAME was ENOTTY; the
   name of the interface of an index goes back as `dev_ifname` sends
   it. LTP in6_02 passes.
7. **A direct request off the blocks of the device is EINVAL.** The
   staged path served a read of one byte and a buffer off the boundary
   as plain I/O; the eight entries ask the rule before the first
   transfer. LTP diotest4 passes.

**Performance.** The round puts one flag test on the read and the write
path (the layout rule), one lookup of the inode cache on a lookup that
misses the dentry cache, and one refresh of a directory's cached inode
on a link and on a rename. The first form of the flag test read the
file position before it looked at the flag, and Tier 1 read `op_write`
at 86 ns against a band that ends at 82.2; with the flag tested first
the gate reads it at 68 and the boot taken alone after the gate at 67.
Tier 2, three pairs, six boards: `p1_null` 0.050 µs at the median on
all six (means over the million calls 0.048, 0.047 and 0.049 on main,
0.048, 0.049 and 0.048 here) and `p1_clock` 0.060 on all six (means
0.066, 0.067 and 0.067 on main, 0.067, 0.068 and 0.067 here). The rows
outside 20%: `p5b_dgram_send` slower in one pair (0.681 against 0.561,
where main's other boards read 0.661 and 0.681) and `p6_mkdrmdir`
faster in two (25.9 and 26.2 against 47.3 and 33.6 µs). Tier 1 on the
boot taken alone: `op_null` 63 ns, `op_clock_gettime` 79, `op_read`
389, `op_write` 67.

**The gate.** Tree `197d2aec5`, the second run of the round (the first
read `op_write` out of band). Builds of the three architectures rc 0;
the minimal image boots with 2G, the riscv64 regression boot is clean.
Unit suites x86_64 3660 of 3660, riscv64 3761 of 3761, aarch64 3490 of
3490. The families of the round (516 tests), three runs on each kernel
in turn: `link05`, `memfd_create01`, `in6_02` and `diotest4` from FAIL
to PASS in all three pairs, and no other row different between the
kernels in any pair. LTP over the full list: 1166 PASS, 139 FAIL, 26
CRASH, 2 TIMEOUT, 3 EXECFAIL, 2 WARN, 0 POISON, 457 TCONF, against
1161, 143, 26, 3, 3, 2, 0, 457 on main `7b0a629dd`: five rows pass that
did not, the five of this round; `sigwaitinfo01` from TIMEOUT to FAIL,
the same kill at the 30 s limit in both scans. `dio_truncate` passes in
this scan and fails in two of the three family runs of this tree and
alone on both kernels: a direct read against a truncate, a defect of
main that this round does not touch (the report's Still open). Tier 1:
25 of 26 rows in band, `syscalls_per_s` 5333 against 7067 ± 1413 with a
foreign VM up at the start of the step; taken again alone right after
the gate, 26 of 26 (7413). Tier 2: no row slower in two pairs. The
stock OH image: three boots of each kernel in each of the two runs,
twelve at the lock screen, no panic.

## A direct read against a truncate: the blocks it resolved changed hands
## under the request; and a pty answers the requests that send a break
## (2026-12-24) (ltp-exec lane)

Evidence: LTP dio_truncate alone, on the debug kernels of this tree and
of the rounds before; the guest probes `diogrow` (a growing direct
writer and no truncate) and the thirty-two-reader form of the same
test; the unit suites of the three architectures (20 rows new, each
test run once without its change); the gate. Report:
`docs/test/2026-12-24-direct-read-against-truncate-and-pty-break.md`.

1. **A change that frees the blocks of an inode waits for the direct
   reads that hold them.** A direct read resolves its blocks without the
   ext4 big lock and reads them from the device; a truncate took the
   lock, freed the blocks and returned, a second file took the blocks
   and wrote them, and the reader was handed the bytes of the second
   file (LTP dio_truncate, with sixteen readers: three of four runs
   alone on the kernels of the rounds before; thirty-two readers fail
   at 256 KiB on the first run). The reference counts its direct
   requests (`i_dio_count`) and its truncate waits for the count
   (`inode_dio_wait`) before a block goes. The inode counts on one word
   (`fs/dio.rs`): a read counts itself before it reads the size and
   resolves a block; a truncate or a punch hole holds the gate of the
   inode, waits for the count, frees, and lifts the gate. The wait is
   taken before the big lock because a counted read may sleep on that
   lock (INV-LOCK-16).
2. **The requests that send a break to a pty answer 0.** `tcsendbreak`
   asks with TCSBRKP and `tcdrain` with TCSBRK; the ioctl of a pty left
   both unanswered, where the reference's `send_break` answers 0 when
   the driver has no `break_ctl`, as a pty has not. LTP ptem01 passes.

**Performance.** A direct read pays two atomics on the word of its
inode: one before it reads the size, one when the device has delivered.
A truncate or a punch hole pays one compare-and-swap for the gate, one
load for the count and no wake when nothing was in flight, which is the
usual case. The buffered read and write paths do not touch the word.
Tier 1 on the boot taken alone on a quiet host: `op_null` 67 ns,
`op_clock_gettime` 85, `op_read` 395, `op_write` 72, `syscalls_per_s`
7908. Tier 2, three pairs with the calibration equal in each: no row
slower in two pairs (the first pair has six rows slower and one faster,
the third one slower and one faster; the boards of one kernel alone
cover those rows, the report lists them).

**The gate.** Tree `76db683ea`. Builds of the three architectures rc
0; the minimal image boots with 2G, the riscv64 regression boot is
clean. Unit suites x86_64 3680 of 3680, riscv64 3781 of 3781, aarch64
3510 of 3510. The families of path, descriptor and direct I/O (516
tests), three runs on each kernel in turn: no row different between
the kernels in any pair. LTP over the full list: 1166 PASS, 149 FAIL,
26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 1 WARN, 447 TCONF against 1166, 139,
26, 2, 3, 2, 457 on main: `ptem01` from FAIL to PASS; the twelve rows
that read worse in the scan were taken alone twice and read as in the
scan of main (`fanotify13` spent its 30 s formatting a loop device
while the host swapped; the report's The gate). Tier 1: 25 of 26 rows
in band in the gate, `fork_per_s` 0.13 against 0.07 ± 0.01; alone on a
quiet host 25 of 26 rows in band (7908 syscalls per second,
`op_write` 72 ns), `fork_per_s` 0.10. The kernel of round 11, taken
alone the same way right after, reads 0.07. The row counts the tasks
the guest creates in the window, threads included: a trace of the
window (`sched:sched_process_fork`, two boots of each kernel in turn)
finds only threads that the FFRT worker pool of the OH userspace
starts, two and six on the kernel of round 11 and two and four on
this one. Tier 2, three pairs, no row slower in two pairs. The stock
OH image: three boots of each kernel, six at the lock screen, no
panic.

## Memory controller interface round (2026-12-23): a service of the image
## could not start, and every boot paid 3.6 s before its first
## application (irqstack lane)

Evidence: in every boot the application manager's first load task sat
3.6 s in its queue (queued at 2.46 s, run at 6.12 s). Its init thread
was inside a synchronous call to the I18n ability, whose start retried
its call to the memory manager service three times, 1.2 s a try; the
service had failed its init on three files the kernel did not have,
had published nothing, and every lookup of it timed out. Report:
`docs/test/2026-12-23-memcg-reclaim-interface.md`.

What is fixed, the commits `07b20908e` and `88fd6508e` on main `928b833cb`:

1. **The files are there, with the reference's rules.**
   `memory.app_score`, `memory.zswapd_single_memcg_param` and, in the
   root cgroup alone, `memory.avail_buffers` (fs/cgroup.rs, the values
   in sched/cgroup.rs): the score an unsigned number up to 1000 read
   with `kstrtoull(text, 0)`; the ratios three numbers up to 100 each,
   read as the reference's `sscanf` reads them; the buffers four
   numbers that may not cross. The service's init writes them and
   reads the first two back; it failed before on ENOENT
   (`MemMgrService::OnStart init failed`). The values are stored and
   reported; the reference's reclaim daemon that acts on them is in
   the gap register of section 5.
2. **The attribute table of the control files has a slot per kind of
   file.** The last file's kind is the number of files; the chmod and
   chown of `memory.pressure_level` were answered 0 and dropped.

Neither is a memory-corruption defect. The property added is one of
the interface: a service of the image comes up because every path it
opens in its init exists and answers as the reference answers. What
goes away is a fixed wait of 3.6 s before the first application of a
boot.

Measured after the round, the kernel before it in brackets; the kernel
before is main `4c7ea6a03`, built in a worktree of its own and run in
the same hour on the same stock OH image (x86_64, KVM): from the
request for the first application to SystemUI's `onCreate` 0.164 s in
one instrumented boot (6.089 and 6.129 s in two before); the lock
screen at 8.0 s in 10 of 12 boots, at 8.1 s in one and at 9.1 s in
one (main: 10.1 s in 7 of 12, 9.0 s in 4, 13.1 s in one).

The gate of 2026-12-23 (logs `run/gate-memcg.log`,
`run/gate-memcg-ab.log`, `run/gate-memcg-ab3.log`): builds of the three
architectures rc=0; the suites 3538 of 3538, 3639 of 3639 and 3368 of
3368; the full LTP list 1150 PASS against 1147 and 151 FAIL against
163, its one worse test (select02) a timing test that fails on main as
well (the round after this one has the cause); Tier 1 in four boots in
turn inside the bands, except clock_gettime at 108 to 111 ns against a
band of 85.5 +-17.1, on both kernels alike; Tier 2 in six pairs with
no row 20 percent slower in the median; the boot series of the same
hour 12 of 12 at the lock screen against 12 of 12 (8.0 s in 10 against
10.1 s in 7). The minimal boot check at 4 GB read rc=1: the boot
reached its end and the line the driver waits for was not captured.

## Timer grid round (2026-12-24): a tick of the timer ran no sweep now
## and then, and a timeout that slept in ticks woke one tick late
## (irqstack lane)

Evidence: LTP select02 ("slept for too long") failed in some boots and
passed in others, on the kernel before as well (eight runs from the
shell: 1 failed in one boot, 2 in another). The probe `slov` sleeps the
list of its durations: a late wake of the 25 ms sleep ended on a tick's
grid point 14 to 68 us after it, and a trace with
`timer:timer_expire_entry` showed ticks with a jiffy timer pending and
no expiry (9 of 1190 in one boot). The jiffy column of the trace put
the origin of that boot 11.5 us after the multiple of the period.
Report: `docs/test/2026-12-24-tick-jiffy-grid-origin.md`.

What is fixed, the commit `d10a7faad` on main `928b833cb`:

1. **The jiffy grid and the tick grid are one grid.** The timer
   interrupt is armed for the multiples of the period of the clock and
   jiffies are derived from the clock, `(now - origin) / period`. The
   origin was the clock reading of the first call, a different point
   inside the period in every boot, so a jiffy ended a few
   microseconds after every tick's point; a tick handler that read the
   clock inside those microseconds saw the old jiffy, ran no tick duty
   and swept no timer. The origin is now the period's multiple at or
   before the first call (`timer::jiffy_grid_origin`, the three timer
   drivers), as the reference's `tick_init_jiffy_update` aligns its
   first jiffy.
2. **The tick is forwarded from the interrupt's own time** (x86_64).
   The interrupt notes the reading of its entry and the re-arm at its
   exit names the grid point after it (`set_next_trigger_at`), as
   `tick_nohz_handler` forwards its tick with `hrtimer_forward`: an
   interrupt delivered before its point gets that point again, and a
   handler that overran the next point gets it at once. The number of
   clock readings a tick costs is unchanged.

Neither is a memory-corruption defect. The property added is one of
timing: every tick runs its sweep, in every boot, so a timeout that
sleeps in ticks is late by no tick. What goes away is a tick lost at a
rate that changed from boot to boot.

Measured after the round, the kernel before it in brackets (main
`4c7ea6a03`, release kernels, the LTP image, one boot after the other;
`run/slovtable.py`): sleeps of 25 ms that ended 0.5 to 10 ms late on a
tick's grid point, 0 of 17000 in four boots [74 of 6150, 117 of 6150,
133 of 3000 and 2 of 450]; ticks with a jiffy timer pending and no
expiry in the trace of a 25 ms loop, 0 of 2500 [9 of 1190]; select02
eight times from the shell, 8 runs passed [6]. A boot that ran while
another lane built a kernel on the host read 75 late wakes of another
class (0.5 to 19 ms late, none on a grid point).

The merge gate (2026-12-27, the landing tree against the kernel of main
`928b833cb`, one virtual machine at a time, the performance boards on a
host without a virtual machine of another lane): builds of the three
architectures rc=0; the suites x86_64 3699 of 3699, riscv64 3796 of
3796, aarch64 3525 of 3525; the LTP full list 1167 PASS, 147 FAIL, 26
CRASH, 3 TIMEOUT, 3 EXECFAIL, 2 WARN, 447 TCONF against 1167, 148, 26,
3, 3, 1, 447 on main (select02 and pselect01_64 pass on both; the row
that reads worse is msgstress01, the one that reads better send02); the
stock OH image twelve boots at the lock screen at 8.0 s (main: 10.1 s in
5, 9.0 in 6, 8.0 in 1); Tier 1 25 of 26 rows in band, the one out
(`op_clock_gettime` 106 ns) at the same value on the board of main taken
right after; taken once more alone right after the gate, that row reads
77 ns and the row out of band is `syscalls_per_s` 8484, four over its
upper edge; Tier 2 eight pairs, the median ratio of every row
between 0.95 and 1.04 (`p4_fork_exit` 1.007, `p4_fork_exec` 1.007,
`p7_sleep1ms` 1.003).
Found on the way (report, "Found on the way"): with the origin on the
multiple every tick runs the scheduler tick, where main skipped the
tick of an interrupt that came earlier than the first one. LTP
msgstress01, which the scan's runner gives four seconds to fork 29,860
processes, ended them inside the four seconds in 2 of 4 boots on main
and in 0 of 4 on the tree; the half of this commit that moves the
origin alone reads 0 of 4, the half that re-arms from the interrupt's
time alone 2 of 4. In the other boots the forking parent is starved by
the wake storm of the pairs a preemption separated, on main as on the
tree. Not fixed in this round; the scheduler under such a load is the
next round.

## Inode identity round (2026-12-24): the insert side of one inode per
## on-disk inode, and the writes of the kernel to a file visible by
## path (irqstack lane)

Evidence: on the LTP image the file read once at 65 s read 1380 bytes
at every later read and neither of two later lines was seen, and under
the gdb stub on the release kernel of before the first open by path
added a second in-memory inode for the inode number the cache held,
the close of that file sent the cache's inode out, and the nine flushes
of the log thread that followed found nothing to refresh. The lookup
half was landed the same day from LTP link05 (the round "Eight differences of the ABI found by LTP in one
round", item 3: `ext4_iget` gives back the inode the cache holds).
Report:
`docs/test/2026-12-24-kernel-write-iget-identity.md`.

What this round adds, the commit `3ef25c132` on main `928b833cb`:

1. **The insert goes through the cache.** After the lookup half, what
   `ext4_iget` reads from the disk was still added with a plain add,
   which leaves the cache as it is when the number is there. Two
   lookups that miss the same directory entry together both read the
   disk and build an inode: the first is entered, the second is not and
   its caller goes on with it, and the walk replaces a same-name child,
   so the directory entry can hold an inode that is not in the cache.
   `icache_get_or_insert` hands an arrival back the inode the cache
   holds from now on: the reference's `inode_insert5` failing a taken
   key, with `iget5_locked` keeping the inode that is there. An inode
   whose last link went away keeps its number until it leaves the cache,
   and an arrival under it keeps its own, as the plain add left it.
   The race is read from the code (the walk's miss arm is not
   serialized); it was not reproduced.
2. **A test of the kernel-side writer.** `kernel_write_visible`: on the
   root filesystem, through the entries the log thread uses, a line, an
   open by path with its close, a second line, then the size by path
   and the bytes of a second open. Three of its checks fail on the tree
   before the lookup half.

Neither is a memory-corruption defect: the second inode was a sound
object that nothing updated any more. The property is one of
coherence: after any open by path, a write of the kernel to the file
is visible to the next open.

Measured after the round, the kernel before it in brackets (the LTP
image, a line to `/dev/kmsg` at 65 s and at 101 s): the size `stat`
reports at 65, 101 and 135 s, 1380, 1411 and 1442 bytes when the
file was read once at 65 s [1380, 1380, 1380], and 1411 and 1442
bytes when it was not read before the first line [1411, 1411]
(2026-12-27, the merge gate).

The merge gate (2026-12-27): the suites of the three architectures carry
the test; link05 passes in the full list on both kernels; the log file
sequence on the landing tree reads both lines.

## Exec image round (2026-12-27): the program of an exec is read in
## pieces, not in one block the size of the file (irqstack lane)

Evidence: in the first run of the 72-hour soak (the kernel of main
`bc473b51c`) every boot lost its commands inside two minutes. The heap
had 467 to 632 MB free and its largest block was 256 KB or 512 KB; the
stress program is 538624 bytes and a buddy block is a power of two (a
whole megabyte); `ALLOCTHROW -> SIGKILL current task` came 8542 times
in the boot that hung and 2444, 5206, 2398 and 2872 times in the four
that lost their heartbeat, the last ones for the shell's own commands
(`SOAK-HB 40 up= cpu=? procs=`). Report:
`docs/test/2026-12-27-exec-image-in-pieces.md`.

What this round adds, the commits `cf71e4a6e` and `94cd2c4cc` on main
`bc473b51c`:

1. **The largest allocation of an exec is one piece.**
   `kernel/src/fs/file_image.rs` holds the program and its interpreter
   as rows of pieces of at most 32 KB, each reserved fallibly. A piece
   that cannot be allocated is ENOMEM, the error the caller reports,
   not a killed task. The reference reads a file through the page cache
   and never needs it contiguous.
2. **A file of no bytes is ENOEXEC.** The first gate of the change read
   ENOMEM in LTP execve03: the empty buffer of the raw readers was
   taken for a failed allocation. Alone on each kernel three times:
   main PASS three times and the tree FAIL three times; PASS three
   times after the fix.
3. **Nine unit tests** of the group `file-image`: the bytes across the
   ends of pieces, a header table that straddles two pieces, a file of
   three pieces read through the real reader, an empty file, an empty
   buffer.

Neither defect is a memory-corruption defect: the failed allocation was
answered by the error path of the allocator. The property is one of
availability: a kernel heap that cannot be kept unfragmented does not
take the machine's commands away.

Measured after the round, the kernel before it in brackets (the soak,
the first boot): the first heartbeat with complete numbers at 93.4 s [a
heartbeat without numbers from 40 s on]; no failed allocation of an
exec up to 162 s, where that boot ended on the UDP datagram of the next
round [8542 failures and more].

**The gate.** Tree `5460dd13b` (the exec image in pieces on the landing
tree together with the blocks of the next round): builds of the three
architectures rc 0; the minimal rootfs with 2G, 4G and 8G rc 0; the
suites x86_64 3719, riscv64 3816, aarch64 3545, all passed; the LTP
full list 1166 PASS, 148 FAIL against main's 1167, 147 (the one test
is send02, PASS six times of six alone on each kernel); twelve boots of
the OH image at the lock screen at 8.0 s; Tier 1: 26 of 26 rows in
band; Tier 2: no median farther from main's than 8 percent (`p4_fork_exec`
70.41 against 72.15 us). Report: "The merge gate" of
`2026-12-27-heap-blocks-from-the-page-allocator.md`.

## Heap block round (2026-12-27): a block the heap has no room for
## comes from the page allocator, nothing is allocated under the UDP
## table lock, and the zone lock saves the interrupts (irqstack lane)

Evidence: on the kernel with the exec image in pieces two boots of the
soak ended at 162 s and 210 s, `ALLOCTHROW size=37826` and `57910`,
`comm=soak:udp`, with the heap at 122 MB and 218 MB free and no block
above 32 KB (`blocks[o0..]=17824 1263 324 1113 0 0 0 0`), in
`PANIC: Allocation error` under the socket table lock. Report:
`docs/test/2026-12-27-heap-blocks-from-the-page-allocator.md`.

What this round adds, five commits on main `bc473b51c`:

1. **Blocks from the page allocator, with a credential for their
   free** (`3ba608427`, `kernel/src/mm/page_block.rs`, safe code). A
   layout the slab does not take and the heap has no block for is taken
   from the page allocator, as the reference's kmalloc above its
   largest slab object is. The first frame of the block carries the
   page type `PageBlock`: a free hands the page allocator only a
   pointer whose frame says so, and the type goes back to Normal before
   the block is returned. A pointer that belongs to nobody is left
   alone, as before.
2. **Nothing is allocated under the UDP table lock**
   (`420a24445`). The copy of a datagram is made before the lock and
   fallibly; a datagram without memory is dropped and recorded
   (`net:pkt_drop`, reason 9). The ring of the receive queue is
   reserved when the socket is made (128 datagrams at most). The
   allocation of an skb head answers None to its caller instead of the
   allocation error path.
3. **The zone lock saves the interrupts** (`5460dd13b`): the reference's
   `spin_lock_irqsave(&zone->lock)`. With (1) the NetRx softirq takes
   that lock, and a softirq that `irq_exit` runs inline on a CPU
   holding it waited for itself: three boots of the soak in a row,
   `spinlock stuck ... locked=0x03`, the word naming the waiting CPU.
4. **The pointer screens know the class** (`2ba2adf9c`): the R64 screen
   of the context switch, the stack bottom screen of
   `free_kernel_stack` and the heap-or-static class of a task take a
   block of the page allocator beside the heap window, the boot stacks
   and the vmap arena. The first boot on (1) alone panicked on a stack
   top outside the window.
5. **The census print of a failure** (`cbb21a962`): eight times in
   full, then once in five seconds (about one failure a second on the
   fragmented heap before).
6. **Eleven unit tests** of the group `page-block`, on the state made
   for real: every block of the heap that could hold 64 KB is taken
   through the buddy's own allocation, and the blocks of 64 KB and of a
   megabyte, the growth, the three free paths, the refused second free
   and the told-apart pointer are checked against the counts around
   each step.

The first two defects are ones of availability where the reference
drops or answers; the third is a deadlock, a hang class. None is a
memory-corruption defect. The property the round lands: a failed
allocation is the caller's answer in every context that can reach the
allocation error path with the interrupts off, and the heap's
fragmentation no longer decides what the kernel can allocate.

Measured in the soak (the same workload, the kernel of each step): the
page allocator gave the heap 20795 blocks in the first 155 s of a boot
(about 134 a second; 29 live, 4.0 MB, at that moment) and 39089 in the
first 250 s, 4550595 in 42.9 minutes (305 live, 13.5 MB, at the end);
the nineteen modes of the workload read no error from 60 s to the end
of that boot, apart from the five reports of `trunc`, which is its own
check (a store into a page past the end of a cut file raises SIGBUS),
where the kernel before lost its commands.

**The gate.** Tree `5460dd13b`: builds of the three architectures rc
0; the minimal rootfs with 2G, 4G and 8G rc 0; the suites x86_64 3719,
riscv64 3816, aarch64 3545, all passed; the LTP full list 1166 PASS,
148 FAIL against main's 1167, 147 (send02, alone PASS six times of
six on each kernel); twelve boots of the OH image at the lock screen
at 8.0 s. Tier 1: 26 of 26 rows in band on this tree (reclaim 0.00 per
second, MemFree 1598 MB, TERM 8, REFUSED 0, tick 100 per second, null
66 against main's 64 ns, clock_gettime 90 against 81, read 390 against
386, write 70 against 72, nanosleep at the 99th percentile 1.039
against 1.044 ms); main's board of the same morning has `fork_per_s`
out of band, the host's noise row. Tier 2, eight pairs in turn: no
median farther from main's than 8 percent (`p2_ctxsw` 0.155 against
0.160 us, `p4_fork_exec` 70.41 against 72.15, `p4_fork_exit` 40.64
against 40.35, `p5a_pipe` 0.300 against 0.320, `p5b_dgram_send` 0.661
against 0.671, `p6_mkdrmdir` 44.59 against 41.17, `p6_unlink` 12.06
against 11.64, `p6_write_fsync` 6252 against 6270). Report: "The
merge gate" of `2026-12-27-heap-blocks-from-the-page-allocator.md`.

## A blocking open of a FIFO counts its end first; the debug registers of a
## traced task; an attach to a stopped task waits for the trace stop; a moved
## mount takes its row; /proc/[pid]/pagemap (2026-12-27) (ltp-exec lane)

Evidence: LTP pipeio, ptrace08, ptrace09, ptrace10, mount06 and mmap12
alone on the debug kernels of this tree and of the round before; the
guest probes `fifoprobe`, `ptraceprobe` and `pagemapprobe`; the unit
suites of the three architectures (16 rows new, the FIFO rows run once
without their change); the gate. Report:
`docs/test/2026-12-27-fifo-open-debug-registers-attach-stop-moved-mount-pagemap.md`.

1. **A waiter that needs a partner is counted before it waits.** A blocking
   open of a FIFO waited for the other end and counted its own end after it:
   two blocking opens of one FIFO waited for each other for good (LTP pipeio,
   killed at the time limit of the runner in every scan), and a writer that
   did not block found no reader (ENXIO). The reference's `fifo_open` raises
   its counters, wakes the partners, and then waits for a counter of the other
   end (`wait_for_partner`), which moves when a partner opens even if it
   closes again at once. The open here follows that order (`fs/fifo.rs`).
2. **The debug registers of a traced task are read and written.** The request
   arms answered EIO past the register set; LTP ptrace09 was broken at its
   first write of DR0. Eight words on the task hold `u_debugreg[0..8]`; a
   kernel address is EINVAL, DR7 is decoded without its reserved bits, DR4 and
   DR5 are EIO (`process/ptrace.rs`). They are not loaded into the processor.
3. **An attach to a task that is stopped returns once the task is stopped for
   its tracer.** The attach returned at once and the next request of the
   tracer answered ESRCH (LTP ptrace08, ptrace10). The reference's
   `JOBCTL_TRAP_STOP` and `JOBCTL_TRAPPING`: a request on the task is taken by
   its signal path whatever the mask holds, `ptrace_stop` clears it and wakes
   the tracer's queue, a continue, a fatal signal, the tracer's death or a
   resume request withdraws it.
4. **A moved mount takes its row.** The legacy MS_MOVE path left the row of
   the old mountpoint in `/proc/mounts`, and its unmount answered EINVAL (LTP
   mount06).
5. **`/proc/[pid]/pagemap`** answers the entries of a task under the
   reference's rules (`pagemap_read`, `mem_lseek`); the frame number is for an
   opener with CAP_SYS_ADMIN (LTP mmap12).

**Performance.** None of the five changes is on a path a load repeats: the
FIFO open pays two more atomics, a task carries eight more words and a flag
for the debug registers and the request, the attach sleeps only for a task
that was stopped already, the mount row and the pagemap file are off every hot
path. Tier 1 on two boots taken alone: 24 of the 26 bands pass in both (census 7
to 8 and 0, tick 100/s, the null syscall 62 ns, context switches 3161 to
3275/s, 1599 MB free); the two others are rates of what the image does in
the window, and they take two values on every kernel, the kernel of main
included. Tier 2, five boards of this kernel against four of the kernel of
main, the calibration equal on all: the mean of every row is between 0.87
and 1.15 of the kernel of main, and the six rows that step out of 20 percent
in single pairs differ by more than that between two boards of one kernel.

**The gate.** Tree `afe14a5cf`. Three builds, the three unit suites (3696,
3825 and 3554 rows), the regression boot, Tier 1 with 24 of its 26 bands on
two boots (the two others are rates that take two values on every kernel),
Tier 2 with nine boards of the two kernels and three of the commits between,
no row off by more than 15 percent on the mean, the full list with 1171 rows
passing against 1166 and the row that got worse passing alone twice on each
kernel, and six boots of the OpenHarmony image without a panic. The report
has the numbers.
