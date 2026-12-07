# Code Review Ledger — December 2025 comprehensive review

Status: OPEN campaign. Scope (user directive): EVERY module, every
line, driven by the post-refactor Ubuntu boot failure. Each finding
gets an id, the evidence, the module, and the disposition. This
document grows until every module in the inventory carries a
reviewed/entry.

Repro anchor: x86_64 Ubuntu 24.04 (q35, 2G, SMP1, ub2404.img, bzImage
@ current main). Boot log: run/ub-boot-fail.log, run/ub-boot-fail2.log.

## P0-U1 (open): intermittent slab-128 spinlock deadlock at udev
## coldplug — Ubuntu boot dies 1-in-2 boots

Captured live twice-class: after
`systemd-udev-trigger.service ... Coldplug All udev Devices`:

```
DEADLOCK: spinlock stuck cpu=0 lock=0xffff88807d270310
          ra=RawSpinlock::lock+0x15  locked=0x01
LOCK-OBJ: slab c4-128 base=0xffff88807d270310
```

- SMP=1: a spinlock deadlock on ONE cpu means the holder was
  INTERRUPTED and the interrupt/softirq context re-took the same lock
  — the spinlock-vs-IRQ self-deadlock class (the KSTACK_BLOCKS fix,
  60b743dce, is the precedent; this is another lock of that class).
- The lock lives inside a 128-byte slab object taken during the udev
  coldplug storm (heavy open/close/epoll/file work). Candidates: any
  per-file/per-epoll/per-dentry struct whose spinlock section runs in
  both task and softirq context with a plain (non-irqsave) lock.
- Rate: 1-in-2 boots in the first sample (boot 1 dead at coldplug,
  boot 2 past it in 120 s). Race, not deterministic.
- Regression frame (user report): Ubuntu booted on this flow before
  the refactoring rounds; the failure appeared after.

Review actions: enumerate every Spinlock field on slab-allocated
structs touched from softirq/task both; audit each for irqsave
discipline (coding-standards.md §3 rule 2/6); symbolize the holder by
adding the deadlock watchdog's holder-stack dump (it currently prints
only the spinner — the same gap noted in F4/F5).

## G1 (fixed): owner-managed memory mapped into user space with no
## mapping reference — the DRM GEM wild-write engine

Trigger for this round: the OpenHarmony image (x86_64, KVM, 8 cpus / 8G)
panicked in 4 of 5 boots once the display stack started creating
buffers (three faces: a pid-hash chain node with `hash_next = 0x10093`;
a thread-group member with a NULL children head in the wait4 walk; the
access-token registry's BTreeMap root non-canonical). In two of the
dumps `r13 = 0xffff89004ed00000` — the smashed HPET base the
wildwrite-hunt archive records. The hunt's load never reached this
point of the boot, which is why its 64 rounds stayed clean.

Audit of every path that installs kernel-owned pages into a user
address space (the "VMA does not hold a reference" class):

| mapping | backing | mapping holds | verdict |
|---|---|---|---|
| DRM GEM (prime fd, MAP_DUMB) | kernel-heap block, Device VMA | nothing | **G1 — fixed**: `vm_ops` + private word per VMA record, `VmaManager` open/close (INV-VMA-5), release at zero |
| DRM prime fd mmap offset | — | — | **fixed with G1**: the offset was added to the physical base unchecked (any guest memory mappable) |
| framebuffer `/dev/fb0` | kernel-heap block, Device VMA | nothing | G2 (latent): the device static is never replaced today; the mmap offset is ignored and the length bounded to the framebuffer (no arbitrary physical mapping) |
| binder buffer zone | `alloc_pages` block | page refcount per PTE | fine |
| io_uring rings | `alloc_pages` blocks | page refcount per PTE | fine |
| perf ring | order-0 pages | page refcount per PTE | fine |
| ashmem | page pool | page refcount per PTE | fine |
| SysV shm | page pool | page refcount per PTE + nattch | fine |
| memfd, regular files, devfs files | none (fault copies file bytes into a private anon page) | n/a | fine |
| vDSO | kernel image | n/a (static) | fine |

PTE-walker check (every path that releases or re-targets a leaf, on all
three architectures): `munmap` fast and slow walkers, the single-leaf
zap, and the exit teardown skip foreign frames
(`is_foreign_user_frame`; riscv64's `is_framebuffer_frame` includes
it); the fork copy takes no reference on them and never COW-marks them,
so the COW fault never sees one; vmscan and compaction pick victims from
the LRU anonymous list only, which such frames never join. Two walkers
did act on a leaf without identifying it — G6 and G7 below.

The first cut of the G1 fix was itself holed four times: four paths
rebuilt the VMA record field by field (`Vma::new` plus setters) and so
dropped `vm_ops` — a partial `munmap` (the munmap loops of all three
architectures), `mprotect`, `mlock`/`munlock`, and fork's VMA replay
(all three architectures: the child's GEM mapping had no reference).
Closed by rule: `Vma::slice` is the only way to derive a record (fork
hands the whole record over), and the piece surgery goes through
`VmaManager::replace`, which opens the pieces before the old record
closes, so the owner's count cannot read zero in between. With that,
`GEM_CLOSE` no longer releases at close time at all: it marks the entry
and `gem_retire_pending` releases it once no mapping has shown it for
100 ms and no other holder is left. Tests: `tests/vma_vmops.rs`
(counting `VmaOps` through add/remove/merge/split/replace/clear/drop/
fork copy; the GEM protocol at the table level; a hooked mapping of the
test task driven through the real partial munmap, mprotect and
mlock/munlock).

Other arms of the same class, census only (not closed here):

- **G2 (latent)**: `VirtioGpuDevice::drop` frees the framebuffer block
  while `/dev/fb0` mappings show it. Safe today only because
  `GPU_DEVICE` is set once at boot and never replaced
  (`drivers/gpu/mod.rs`). A re-probe path would make it G1 again.
- **G3**: the DRM handle table is global, not per open file: an
  importer's GEM_CLOSE can retire the exporter's handle once no other
  holder is left, and closing the device fd never closes its handles
  (leak). Retirements are driven by DRM ioctls, `munmap` and prime fd
  closes only — a process that closes its last handle and exits leaves
  the entry until the next such call anywhere. Functional, not
  memory-safety.
- **G4 (open, memory corruption)**: with G1 fixed the OH boot still
  corrupts a Task struct at 47–62 s (boot f5: `OS_DfxWatchdog` thread
  of audio_server, `pk=66798`, `ticks`/`cgroup_ptr` holding user-range
  values, preceded by `W3-FROZEN-EXEC-SLOT pid=340` lines). Kernel-side
  writes through a stale `*mut Task`, not a user mapping. Census: 106
  `find_task_by_pid`/`pid_hash_lookup` sites take no reference (26 use
  the pinned variant); the documented contract ("short read: the reaper
  cannot run on THIS cpu") is not an argument under preemption — the
  reaper runs on another cpu, and 30 of the 106 sites write through the
  pointer (sched_setscheduler/setparam/setattr, PI futex owner walks,
  kill/tgkill, setpgid, rt_sigqueueinfo, ioprio_set, cgroup attach).
  The reference shapes these as refcounted task references; the
  `TaskRef` type already exists — the conversion is the fix.
- **G5**: 106 `task.address_space()` borrows are unpinned; the MmStruct
  drop waits a grace period for them (the #GP-in-btree-navigate
  history). Same class as G4, softer failure.
- **G6 (fixed)**: `mm/gup.rs` `pin_user_pages` took a descriptor
  reference on ANY writable leaf, owner-managed frames included. A
  direct-I/O request into a GEM mapping, with the mapping unmapped and
  the handle closed before completion, kept DMAing into a released
  kernel-heap block. The reference refuses GUP on such mappings; the
  page is now a hole and the staged path serves it.
- **G7 (fixed)**: `mm/compact.rs` `remap_page` installed the migrated
  frame into EVERY task whose anonymous VMA covered the source's
  numeric address — `leaf_pte_install` never looked at the leaf — and
  the saved permission bits came from whichever task's leaf was walked
  first. Another process with a heap page at the same address had it
  replaced (its frame leaked; its later unmap dropped a reference it
  never took). Trigger: any order>0 allocation failure reaching
  compaction (`page_alloc.rs` slowpath). Fix: `leaf_pte_install`
  requires the migration marker on all three architectures; remap walks
  the source's index address plus its alternate slots and transfers
  those slots to the destination; flags come from the leaf that maps the
  source. Test: `tests/mm_compaction_remap.rs`. Residuals: a page with
  more than four aliases (alternate-slot overflow) keeps unmigrated
  aliases after a migration, and a migration that fails after the unmap
  leaves markers behind (the page re-faults as zeros).
- **G8 (functional, safe)**: `mremap` of a driver mapping copies page
  contents into fresh pages instead of moving the mapping; the moved
  range is a private copy that no longer reaches the object.
- Virtio request-structure lifetime (device still referencing a freed
  buffer) was NOT audited in this round — inventory row 12.

## G9 (fixed): the user SIGSEGV forensics parked one CPU per boot

Found 2026-12-03 reading the serial logs of six OH boots (f6, f7, f8,
f9, c6, c7): every one carried the line `trap: user_segv_forensics
re-entered; halting cpu=N` three seconds in. `user_segv_forensics`
(x86_64 trap path) guarded its dump with one global "entered" flag, and
the budget-exhausted exit (`USEGV-L`, reached on the third NULL
dereference of the image's usb_host) returned without clearing it. The
fourth user segfault of the boot, on whichever CPU it landed, was
misread as a fault inside the dump and parked that CPU with interrupts
off for the rest of the boot, its queued tasks stranded. A segfault on
another CPU while a dump was in flight would have parked that CPU as
well (f8 parked two).

Fix, in two parts. The printers (KERNPANIC raw dumps, this forensics,
the oops report) serialize with the report lock instead,
`debug::oops::die_lock_enter` / `die_lock_exit` — the reference
`oops_begin` / `oops_end` protocol: one CPU prints at a time, only the
owner CPU entering again is the nested case (port-fixes bb2d8725b, from
the Ubuntu 24.04 avahi-daemon twin segfault). This round adds the
missing half: the budget-exhausted return releases the lock too. Left
as it was on that branch, the third NULL dereference kept the lock
taken for good and the next faulting CPU spun in `die_lock_enter` for
the rest of the boot — or parked, on the owner CPU. Test:
`tests/segv_forensics_lock.rs` (four calls through the NULL-deref
budget, lock checked after each). Boot evidence, measured with a
per-CPU latch cut of the same fix — stock OH image, 8 cores, 8 GB,
240 s, serial line counts:

| line | f6 | f7 | f8 | f9 | g1 (fixed) |
|---|---|---|---|---|---|
| forensics halt | 1 | 1 | 2 | 1 | 0 |
| frozen exec slot (appspawn) | 39 | 0 | 33 | 0 | 0 |
| binder transaction over 2 s | 34 | 22 | 40 | 22 | 1 |
| stranded-task dump | 11 | 9 | 4 | 10 | 0 |
| double fault | 0 | 5 | 0 | 0 | 0 |
| kernel panic | 0 | 0 | 0 | 0 | 0 |

With all eight CPUs alive the screen reaches the lock screen at 40 s
(before: black after the first page flip). Not fixed by this: the
memory-corruption crashes (f7 double faults at 181 s; c6 at 85 s; c7
paging faults in the buddy allocator from the timer tick and in the
syscost dump on an IRQ stack; c9 a #GP on the `ret` that ends
`schedule` — a clobbered return address; p1 a #GP in `FdTable::get_file`
on a non-canonical slot pointer) — G4/G5 stay open. Residual: a genuine
nested fault still parks the CPU instead of dying with the registers on
the serial line (the reference oopses).

## Review inventory and status

Method: per module, walk the diff-since-the-refactor-rebase first
(highest regression density), then the full file against
docs/development/coding-standards.md sections 1-6 (layout, ownership,
locks, lifecycle, ABI, panics). Findings append here; fixes land as
their own commits referencing the finding id.

| # | module | files | status | findings |
|---|--------|-------|--------|----------|
| 1 | sync/spinlock | sync/spinlock.rs, sync/semaphore.rs | DONE (F4 round) | semaphore clean; spinlock irqsave API gap = P0-U1 class |
| 2 | sched core | sched/sched.rs | DONE (K1-b round) | rescue-machine fixes a241436ea/52ea1469b |
| 3 | process/exit+task | process/exit.rs, task.rs | DONE (K1 round + this round) | stack locks irqsave 60b743dce |
| 4 | fs/epoll | syscall/misc.rs, fs/event_notify.rs | DONE (F3+F4 round) | pin-under-shard-lock a3eb64e66; P0-U1 shares the slab-128 class — recheck here first |
| 5 | fs/devfs | fs/devfs/mod.rs | PARTIAL | fallible growth landed; full walk pending |
| 6 | fs/rootfs | fs/rootfs.rs | PARTIAL | fallible growth landed; path-cache walk pending (F1 family) |
| 7 | fs/ext4 | fs/ext4/* | PARTIAL (ftruncate/handle arms) | full walk pending |
| 8 | fs/jbd2 | fs/jbd2/* | PARTIAL (K2 drain) | full walk pending |
| 9 | mm | mm/* | PARTIAL (G1: vma.rs vm_ops refs, slice/replace; G6 gup; G7 compact remap) | G4 Task borrows census; full walk pending |
| 10 | net | net/* | NOT STARTED | UDP loopback hang pending |
| 11 | ipc | ipc/* | PARTIAL (K4 setpgid) | sysv/msg/sem/shm full walk pending |
| 12 | drivers/virtio | drivers/virtio/* | NOT STARTED | |
| 13 | arch/x86_64 | arch/x86_64/*, arch/unsafe.rs x86 parts | PARTIAL (CSD, G9) | G9 fixed; entry/exit asm walk pending |
| 14 | arch/riscv64 | arch/riscv64/* | PARTIAL (CSD) | |
| 15 | arch/aarch64 | arch/aarch64/* | PARTIAL (CSD) | |
| 16 | syscall layer | syscall/*.rs | PARTIAL (setpgid, epoll) | per-call walk pending |
| 17 | trace/debug | trace/, debug/ | NOT STARTED | |
| 18 | timer | timer/* | NOT STARTED | pid-keyed wake + nohz kick audited in F4 round |
| 19 | drivers/intc | drivers/intc/* | PARTIAL (resched guard 2cdac2cdb) | |
| 20 | ipc/binder | ipc/binder.rs | NOT STARTED | |
| 21 | drivers/drm, drivers/gpu, mmap handlers | drivers/drm/mod.rs, drivers/gpu/*, mm/vma.rs, syscall/memory.rs mmap | DONE (G1 round) | G1 fixed; G2 latent; G3 open; G8 functional |

## Findings index

- P0-U1: intermittent slab-128 spinlock-vs-IRQ deadlock, udev coldplug,
  Ubuntu boot 1-in-2. OPEN.
- G1: DRM GEM kernel-heap backing freed under live user mappings
  (wild-write engine), including the four VMA-derivation paths that
  dropped the mapping reference. FIXED (INV-VMA-5).
- G2: framebuffer block freed in VirtioGpuDevice::drop under /dev/fb0
  mappings; latent (device static never replaced). OPEN.
- G3: DRM global handle table (importer close retires exporter's
  handle; device fd close leaks handles). OPEN.
- G4: Task raw-pointer borrows without a reference — 106 unpinned
  lookup sites, 30 writing through the pointer; OH boot still corrupts
  a Task struct at 47-62 s after G1. OPEN (memory corruption).
- G5: MmStruct unpinned borrows (106 address_space() sites), grace
  wait at drop. OPEN.
- G6: pin_user_pages pinned owner-managed frames (DMA into a released
  GEM block). FIXED.
- G7: compaction remap overwrote unrelated tasks' leaf PTEs. FIXED;
  alias-overflow and failed-migration residuals OPEN.
- G8: mremap of a driver mapping copies instead of moving. OPEN
  (functional).
- G9: user SIGSEGV forensics — one global "entered" flag, left set by
  the budget-exhausted exit; one CPU parked three seconds into every OH
  boot. FIXED (report lock, port-fixes bb2d8725b; lock released on the
  budget return, this round).
- F4: riscv64 fsfuzz sleeping park, fdreap retire-cycle correlation.
  OPEN (race-class; see the F4/F5 doc for the full trail).
- p2_ctxsw residual: 1.51-1.59 vs anchor 1.242 on post-wedge trees.
  OPEN (attribution pending clean post-wedge measurement).
- send_ipi offline-hart: FIXED 2cdac2cdb.
- KSTACK_BLOCKS wedge: FIXED 60b743dce.
- F3 epoll wake-shard UAF: FIXED (repr(C) + pins).
- K4 setpgid session-leader rule: FIXED 4994ae9cc.

## Stress campaign (2026-12-03): stress24 runner live

run/stress24.sh: alternating fsfuzz windows + 16-way monkey rounds,
findings dropped to run/stress24/findings.log. Round 1 triage:

- fz#1: the F4 park signature — CLOSED same round: the s10 anti-park
  clamp targeted nr 22 (dup) instead of nr 21 (epoll_pwait), so the
  raw pool's leaked-epoll infinite wait parked the fuzz loop. Clamp
  corrected (probes + fleet image rebuilt).
- P0-U1 (Ubuntu x86 boot deadlock): FIXED ca4552a21 —
  EpollFile.entries sections were plain-locked while the notify
  trampoline takes them from SOFTIRQ (unix-socket enqueue); on the
  SMP1 Ubuntu boot the coldplug storm self-deadlocked on a slab-128
  object. 3/3 verification boots clean past udevd.
- mk#1 CLEAN=3 WEDGE=13 — LOAD-CONTAMINATED (concurrent Ubuntu
  verification boots + kernel builds during the round). Wedge
  signatures: mkfifo-on-ext4 stalls x5, klogd "ext4 write error" x5,
  one sleep stall. Quiet-host mk#2 pending before these count as
  kernel findings.

## P0-U2 (open): x86_64 SMP8 boot crashes — preempt count corrupted by a
## stale retired-slot writer (post dualslot-elim)

The unified boot (q35 kvm 8cpu 8G, current main) brings APs 1-8 up,
then dies at D-Bus start in a boot-crash loop (5+ KERNPANICs, 593
failed units, PREEMPT-UNDERFLOW storm):

```
PREEMPT-UNDERFLOW pid=154 count_was=81e07892 sub=1
  at sync/spinlock.rs:335 (unlock_irqretain -> preempt_enable)
KERNPANIC pfault rip=0xffffffff80593211
  = alloc::collections::btree::search::find_key_index<KthreadInfo>
SCHEDULE-ATOMIC (reference __schedule_bug parity)
```

count_was 0x81e07892 is the HIGH HALF of a heap pointer
(0xffffffd6_81e07892 shape): something wrote a 64-bit pointer at a
4-mod-8 offset over the Task's preempt word — or at the coordinates
of the RETIRED arch identity slot. dualslot-elim retired the x86 arch
slot into reserved padding and re-pointed consumers; the SMP1/2 boots
survive because the corrupted field only collides on the AP per-cpu
path (AP entry asm / per-cpu init) that SMP8 exercises. Boot-crash
loop confirmed: the log carries 5+ iPXE restart rounds.

Next: grep the x86 asm + per-cpu init for the RETIRED arch-slot offset
constants (the dualslot-elim commit names the field), verify no stale
writer remains on the AP path; check the Task field adjacency
(preempt vs the retired slot) for an overlapping write; boot SMP2 vs
SMP8 A/B to pin the CPU-count dependence.

## P0-U2 sharpened (2026-12-03): the corrupting value IS a pointer into
## PREEMPT_WORDS itself

0xffffffff81e07892 resolves INSIDE PREEMPT_WORDS (base
0xffffffff81e07740; +0x152 = row 5 + 18) — the writer stored a
pointer INTO the preempt-words array into a row's cnt word, not a
foreign struct pointer. IRQ_PAIR_TASK (the adjacent suspect) is
bounds-guarded and leakhunt-gated — exonerated. The underflow clamp
worked (cnt restored to 0, the print fired); the boot-loop crash is
the same writer corrupting BTreeMap nodes elsewhere — a stale/garbage
base pointer whose value lands in the per-CPU .bss range, i.e. the
post-dualslot stale-pointer family, not a preempt-subsystem bug.

The x86 SMP8 trigger remains CPU-count specific while SMP1/2 boot
clean. Next: boot SMP2 vs SMP4 vs SMP8 on the current tree to pin the
CPU-count threshold, dump the parked vcpu register state at the
KERNPANIC (HMP), and walk the dualslot-elim x86 diffs
(51cf2373f/96dbf9936) for per-cpu or slot writes whose index can
exceed the online count.

## Tree re-baseline (2026-12-04): the rcu-tree + heal-purge line

Main moved to the rcu-tree integration (d97b0b9a8): the RCU rewrite
(0c1ae554e/4cec6d017, reference tree.c port), the self-heal purge
(round 22+, the magic-heal deletion fee0cb51d), the GS shadow-write
fix (53b644c92), the NMI entry rewrite family (2b1cc7404 and
follow-ups), and the stack-align integration (13e4ed0ad). Every open
finding above is re-baselined against THIS tree:

- F4 (riscv fsfuzz park): still reproduces on the re-based tree
  (stress24 fz#2, beats=1). The fdreap grace interaction it captured
  predates the RCU rewrite — re-adjudicate on the new RCU
  implementation before the next hunt step.
- P0-U2 (x86 SMP8 preempt corruption): the parallel stack-align lane
  holds SMP8 console-init reset as a known OPEN face (owned by the
  fix lane); this ledger's preempt-corruption capture may be the same
  face or a sibling — the SMP2/4/8 ladder re-runs on the re-based
  tree decide. The GS shadow-write fix (53b644c92) landed after the
  original capture and is a candidate closure.
- P0-U1 (epoll entries irqsave): fix stands (ca4552a21); the Ubuntu
  leg in the runner re-verifies each cycle (nr_cpus=4 pinned — the
  SMP8 console-reset face is owned by the fix lane).

The stress24 runner rotates fsfuzz -> monkey x1 -> x86 Ubuntu at one
QEMU at a time (user directive 12-04) and re-files findings per cycle.

## P0-U3 (open): the console/tty write path spins forever in core::fmt
## integer formatting — the F4 park's true face (2026-12-04)

The sysrq-l NMI backtrace (standard tool, landed f5be6193f) captured
the parked fuzzer live — CPU1, pid=1, on_cpu=1, idle=false:

```
CPU1: pid=1 state=0x0 on_cpu=1 idle=false
  sp=0xffffffd602838840 text:
    0xffffffff8046d198  core::fmt Display::fmt (log crate ctx)
    0xffffffff80584a30  core::fmt::num::imp Display for i32::fmt
    0xffffffff8046d234  core::fmt Display::fmt
    0xffffffff805862b2  core::fmt::num LowerHex::fmt
    0xffffffff8057bf50  core::fmt::num::imp Display::fmt
```

The park is the FUZZER'S OWN trace write (dprintf → write → the
console/tty path) spinning forever inside core::fmt integer/hex
formatting — under the print flood. Every syscall-level suspect
(ftruncate / epoll_pwait / io_getevents / the masks) is exonerated:
the masks were ineffective because the park rides on the trace writes
themselves. The earlier "deterministic nr=45" and the retraction were
both shadows of this: the flood of trace writes is what parks.

Kernel next: the tty/console write path's formatting loop (who calls
core::fmt per byte/integer under a console write, and what length is
unbounded there — the UART driver's hex-debug printer family).
Immediate mitigation for the fleet: the fuzzer's trace writes move to
a file (already proven to change the shape) and the per-draw prints
are dropped.

## P0-U3 next-round instrument (2026-12-04): HMP sp capture at park

The NMI backtrace printed only the leaf 5 frames (all core::fmt
integer/hex formatting); the caller chain above is the hunt target.
The capture also yields the spinning sp (0xffffffd602838840 class) —
the next boot adds `-monitor unix:/home/william/rux-agents/soakline/
hmp.sock,server,nowait`, triggers sysrq-l via /proc/sysrq-trigger
(port-fixes' hmpread.py pattern), then reads x/64gx at the printed sp
IN THE SAME park window (the spin is stable) and symbolizes the full
frame chain with ksym.py. The tty console output layer is pure byte
passthrough (write_output_raw -> puts_bytes) — the fmt spin lives in
a caller above the captured leaf frames.

## P0-U4 (open, data-corruption class): page-table pages double-allocated
## live on the x86 Ubuntu boot (2026-12-03/04)

SMP2 boot of ub2404 on current main (rcu-tree + heal-purge integrated):

```
PTLEDGER: DOUBLE-ALLOC ppn=0x27e262 by pid=336 (still live)
PTLEDGER: DOUBLE-ALLOC ppn=0x27e261 by pid=336 (still live)
  -> ledger poison_table quarantine fired by design
KERNPANIC pfault addr=0x10 rip=[ext4::file::stamp_write]
KERNPANIC re-entered / control-flow corruption (rip=data addresses)
```

The ledger's poison quarantine contained the double-tracked frames and
the follow-on crashes are the designed loud containment — but the root
is REAL: the allocator handed out page-table frames whose ledger live
bit was still set, i.e. a free path released them without the ledger
clear (or cleared the wrong frame). Consecutive ppns = one teardown
run. This invalidates the 11-11 "rig artifact" verdict for the live
Ubuntu configuration — the double-allocation is live now.

Prime suspect: the rcu-tree mm-exit rework (12a6c83ca — the mm drop
path dropped its synchronous grace for call_rcu; the task-storage
call_rcu conversion is flagged VERIFICATION-IN-PROGRESS in the lane
notes): if the deferred PT-page free skips the ledger clear (or the
ledger clear races the re-allocation under SMP), the ledger's live bit
goes stale exactly as captured.

Next: walk the mm drop/free path for the ledger clear call
(set_live_bit(ppn,false)); boot SMP2 repeatedly to bound the rate;
check whether the ledger clear site runs before or after the actual
buddy free under the new call_rcu deferral.

## P0-U4 sharpened (2026-12-04): the unchecked free_page_table variant

free_user_page_tables' table frees go through free_page_table_checked
(which does the ledger take). free_page_table — the UNCHECKED variant —
skips the ledger take entirely (its comment says the take "used to live
here" and was removed as a duplicate) AND early-returns when
alloc_stage != Late. Any PT frame freed through the unchecked variant
(skipped take) leaves the ledger live bit set -> the next allocation of
that frame is a convicted DOUBLE-ALLOC, exactly P0-U4. Enumerate every
free_page_table (unchecked) caller and route PT-classified frames
through the checked variant.

## P0-U4 final sharpening (2026-12-04): the walk's free_pages data-frees

set_live_bit uses fetch_or/fetch_and (atomic) — the bitmap RMW race is
excluded. The mm drop walk frees LEAF pages via generic free_pages at
three sites (mmu_init.rs walk lines ~161/237/350 absolute): a leaf
page misclassified as data (level confusion — a table frame reaching a
PTE-level branch, e.g. a split-huge-page remnant) gets free_pages'd
WITHOUT the ledger take -> its live bit goes stale -> the next
allocation is the convicted DOUBLE-ALLOC. The captured pair
(0x27e261/0x27e262, consecutive) fits adjacent table pages freed as a
data run. Audit the three free_pages sites' level classification
(what guards separate data leaves from table frames there) against
the extent/huge-page shapes the fuzzer's draws produce.

## P0-U5 (open, hardening): CR4.SMAP arming blocked by an early U=1
## kernel mapping (2026-12-04)

The boot-log warning is real: CPUID says SMAP is available, CR4 bit 21
is 0. Arming was deliberately disabled (sec-r1, 2026-11-02): every
tested pre-IDT arming point (arch_init, fpu_init) triple-faulted on
the FIRST kernel data access after the CR4 store — the early page
tables map at least one kernel structure (prime suspect: the boot
stack or a per-CPU slot) with the USER bit set, so SMAP=1 makes that
kernel deref fault.

Fix shape (reference head_64.S parity): the reference arms SMAP in
the earliest CR4 setup because its early kernel mappings are
kernel-only. Hunt = find the early boot.S/pagetable mapping that
carries the USER flag on a kernel range, clear it, then arm SMAP
(enable_smap with the CPUID.7.0:EBX[20] guard, setting SMAP_ENABLED)
at arch_init after the fix. Verification: the WARNING disappears,
live CR4 bit 21 = 1, and the full Ubuntu boot passes udevd (SMAP on
exercises every uaccess STAC window).

## P0-U5 VERIFIED + two new later-stage panics (2026-12-04)

P0-U5 FIXED: the kernel/user table-link split (new_table drops US;
new_table_user for user-mm links) + late SMAP arming in smap_report.
Verified on SMP2 Ubuntu: live CR4 bit 21 = 1 (0x350620), the
NOT-armed warning is gone, 117 OK units (the boot reaches deep into
systemd with SMAP enforcing — zero SMAP violations during boot).

Two NEW later-stage panics the deeper boot exposed (next round):
- SEED-ALLOC-BAD-POP pfn=2616472 from order=3 (want 0): the allocator
  popped a page from the WRONG order freelist (refcount=1) — an
  order-tracking bug in the seed allocator's pop path.
- KERNPANIC pfault addr=0x1f08 / 0x1f80 after "Freezing execution."
  (systemd freeze stage) — NULL+0x1f08 dereferences, same region,
  likely the first corruption's follow-on.

dev-mqueue.mount keeps failing (the mount_setattr -22 family) — also
queued.

## P0-U4/U5/U6 round MERGED (2026-12-05)

P0-U5 LANDED: the kernel/user table-link split (new_table drops US —
the reference's _KERNPG_TABLE; new_table_user for user-mm links —
_USER_PGTABLE, U set at EVERY level or user walks fault) + late SMAP
arming in smap_report. copy_page_table_cow and the huge-page mapping
paths switched to new_table_user for user trees.

P0-U4 LANDED: RAW-FREE-OF-LIVE-TABLE refusal on the page_alloc::
free_pages PCP fast path. The zone-side watchpoint (mmforensics
2026-11-15) never ran on exactly the frees mm teardown produces —
every leaf and table free is order 0, and the order-0/ZoneNormal
branch handed frames to pcp::free_order0 BEFORE Zone::free_pages, so
a live-stamped frame re-entered circulation with its ledger bit stale
(the "PTLEDGER: DOUBLE-ALLOC (still live)" engine behind the x86_64
Ubuntu crash-loop). Same contract as the zone side: report (first 6,
with stack), deep capture, poison, leak. driftwatch counter
free_refused_livetable added.

P0-U6 LANDED (SEED-ALLOC-BAD-POP containment): the pop side now
REFUSES a block carrying a live refcount instead of printing and
handing it out — the handout WAS the two-owner collision (the
producer: a free of a frame some owner still holds — allocated-frame
re-free or a table/data run freed through the raw path — relinking it
into the buddy; the cascade ended in the NULL+0x1f08 dereferences
after the freeze stage). Refusal sites: alloc_from_order (returns
None; alloc_pages_locked falls through to the next higher order
instead of failing), the order-0 bulk drain (frame leaks, list and
free_pages/nr_free accounting stay consistent), the shatter source
(block leaks whole, members never circulate). Plus a free-side
refusal: Zone::free_pages refuses blocks with refcount > 1 (R15-3
discipline — taint + MULTIREF_FREE_COUNT, no console traffic under
the zone lock); refcount==1 frees stay exempt because multiple
legitimate caller disciplines (page-table frames via
free_page_table, compaction, vmap stacks) arrive at exactly 1 — the
put-first unification (reference __free_pages decrement semantics)
is the open root work below.

Verification (SMP2 KVM, ub2404, release): CR4.SMAP armed (bit 21 = 1,
0x350620), zero PTLEDGER lines, zero RAW-FREE refusals, zero
SEED-ALLOC-BAD-POP refusals, boot reaches nss-lookup.target with
systemd services up (same depth as the pre-round boots). riscv64
unit suite green (U6 guards compiled in; skip count matches the
morning baseline).

## P0-U6 root work still open (2026-12-05)

The pop-side refusal CONTAINS the two-owner class (leak beats
corruption); the producer remains open: WHICH caller frees a frame
another owner still holds. Captured instance pfn=2616472 from
order=3 fits the U4 final-sharpening shape (adjacent table pages
freed as a data run — the walk's free_pages data-leaf classification,
mmu_init.rs walk lines ~161/237/350); the U4 PCP guard may already
have removed that producer family. The full fix is the free-side
discipline unification: make the funnel decrement-then-free-on-zero
(the reference __free_pages semantics) and sweep the ~50 raw callers
(compact/vmap_stack/binder arrive at rc==1 by design today). Queued
behind the corruption P0s.

Boot-stage #DF (16 KiB task stacks, landed 2026-12-05 4b2c253c9):
reap_fn double-faults dropping the kthread-registry guard once the
boot reaches the systemd services stage — the reaper unmaps a stack
a zombie task is still executing on. Owned by the stack-align line:
the uncommitted reference-shaped fix (free_thread_stack → call_rcu
grace-period delay, CONFIG_VMAP_STACK parity) is under its boot
series. Not part of this round.

dev-mqueue mount_setattr -22 stays queued (mount feature gap, not
corruption class).

## P0-U2 re-adjudication ladder (2026-12-05): preempt face closed,
## wake-guard panic face fixed, GRQ-holder wedge is the new face

The SMP2/4/8 ladder re-ran on the current tree (the GS shadow-write
fix 53b644c92 and everything since; SMP8 as the discriminating run,
SMP2 already proven by the round boots):

- The ORIGINAL P0-U2 face (PREEMPT-UNDERFLOW storm, boot-crash loop
  at D-Bus start): ZERO recurrence on SMP8 — the preempt-corruption
  capture does not reproduce on the re-based tree; face closed as
  superseded/candidate-closed by the landed fixes (the ledger's own
  re-baseline named 53b644c92 as the candidate closure).
- Face 2, FOUND AND FIXED the same round: the boot died one stage
  later on the WQ layer's post-hoc panic —
  WQ-WAKE-REFUSED-SLEEPING (wait.rs) fired with pid=442 state=0x1.
  The panic re-read the target's state AFTER the unlocked return:
  every true sleeping-refusal already panics INSIDE the funnel under
  the GRQ hold (W2-ENQ-REFUSED-SLEEPING), so a false return reaching
  the WQ layer is the benign already-awake drop (the reference's
  state-mismatch return 0), and the target can re-park before any
  unlocked re-read reads it (the task.rs ubx151 shape) — the re-read
  proves nothing about wake-time state. Fixed: count the drop
  (driftwatch wq_wake_dropped), never panic on post-hoc evidence;
  the reference's autoremove_wake_function ignores the return value
  entirely. Verified: the SMP8 boot with the fix passes the old
  death point and reaches gdm start — the deepest SMP8 boot on
  record.
- Face 3, NEW, open: with the panic gone the SMP8 boot wedges at the
  gdm stage — multiple CPUs (1,2,4,5,6 observed) spin forever on the
  GRQ lock word (sched::edges::GRQ+0x6e8, waiters in
  wake_up_enqueue_opt and schedule, lock word 0x08); the holder is a
  non-waiting CPU (0/3/7) and never releases. Same wedge FAMILY as
  the OH stop-shape (timer-delivery wedge, self-held lock word).
  Next round: HMP-instrumented boot driver (monitor socket) to read
  the holder CPU's stack in the wedge window, plus the GRQ
  owner-word decode (locked=0x08 semantics).

Side evidence from the same boot, for the roaming-corruptor hunt
(stack16 lane): the fatal-path mm_ops forensic ring printed an
impossible entry — mremap(old_addr=0x5, old_size=0x7) recorded as
SUCCESS (rc=0) — while sys_mremap_inner has rejected non-page-aligned
old_addr since March (6da297574). A ring word pair was overwritten
between the syscall write and the crash dump: the Task-adjacent heap
corruption reaches the per-task forensic rings too.

## Face 3 adjudicated by HMP (2026-12-05): the GRQ wedge is the
## strand panic's containment shape — handed to the strand lane

The wedge reproduced on the next SMP8 boot (fixed kernel; gdm
stage) and the HMP monitor socket captured the live machine state
per vCPU:

```
cpu 1/2/4/6/7: RawSpinlock::lock+0x4ef, HLT=0 — spinning on the GRQ
               lock word (RBX=0xffffffff813bea28 = sched::edges::GRQ)
cpu 5:         panic_policy::apply+0x3c1, HLT=1 — the panicking CPU,
               halted by the panic= policy WHILE HOLDING THE GRQ
cpu 0/3:       irq_arm_i+0x112, HLT=1 — idle
```

The trigger printed before the freeze:

```
PANIC: PICK-STRAND-LIVE: RUNNING pid=304 comm=ksoftirqd/0 aff=0x1
  by-cpu=5 idle_mask=0x0 refused-strand why=3 qword=oncpu=false
  claim=-1 pk=1
```

Verdict: the panic handler's containment ALREADY matches the
reference (the smp_send_stop loop is the first thing panic() does,
before the first report byte). The wedge mechanism is inherent to the
shape: the Stop IPI is maskable, and the CPUs that would need to take
it are spinning inside RawSpinlock::lock with IF=0, so they never see
it — the same limitation the reference's smp_send_stop has; a panic
while holding a global runqueue lock leaves the reference's other
CPUs spinning the same way. The REAL upstream event is the strand
itself: PICK-STRAND-LIVE fired on cpu5 for ksoftirqd/0 (RUNNING,
owned by nobody, why=3) — the pick-strand invariant family
(cf2731881 + the report-convergence series) that its own lane is
actively hunting. The HMP capture, the lock-word values (locked=0x06
this boot, 0x08 the previous one — the word encodes more than a
boolean), and the full panic line above are the hand-off evidence.

Boots and tools from this round (all under
rux-agents/p0-merge/run/): boot-ub-smpn.sh (SMP-variable boot driver
with an HMP monitor socket), hmp-cpus.py (per-vCPU RIP/RSP/HLT dump).

## PICK-STRAND-LIVE fast reproducer (2026-12-05, for the strand lane)

The strand shape from the x86 SMP8 wedge reproduces in ~30 SECONDS on
riscv64: boot the fsfuzz fleet image (fsfuzz flooding dmesg as a
background child) on `-M virt -accel tcg -smp 4` and the pick-strand
invariant fires on essentially every boot:

```
PANIC: PICK-STRAND-LIVE: RUNNING pid=306 comm=ksoftirqd/3 aff=0x8
  by-cpu=1 idle_mask=0x0 refused-strand why=3 qword=oncpu=false
  claim=-1 pk=1
```

Same shape as the x86 SMP8 capture (ksoftirqd/N, pinned, RUNNING,
on_cpu=0, claim=-1, PICK_LIVE, aged >50 jiffies, zero idle CPUs in
the mask) on a second arch — arch-generic, load-timing-driven (the
flood drives ksoftirqd into the window), and fast enough to iterate
on. Detector logic adjudicated correct as-is (the shape is
pathological; the 0.5 s aging gate excludes legitimate busy-CPU
holds). The open question stays upstream: WHO leaves ksoftirqd/N in
this shape for 0.5 s while its pinned CPU never picks it (cpu3 busy
the whole window — a long GRQ-held section on the pinned CPU is the
prime suspect).

Reproducer rig (rux-agents/p0-merge/run/): boot-fsfuzz.sh
(fleet image + PCI virtio-blk + HMP socket), sysrql.c (static-ELF
init: spawns /test/fsfuzz, loops sysrq-l into /proc/sysrq-trigger
every 30 s — the fsfuzz image ships with it as /test/sysrql; note
the init loader accepts ELF only, shebang scripts fail as
"not found"). The panic=5 reboot-cycle variant keeps the rig alive
across strand panics for the parallel fmt-spin park hunt (P0-U3).

## Frozen-machine HMP capture of the strand (2026-12-05): the pinned
## CPU was spinning AT the GRQ when the strand aged out

The strand panic froze the machine (panic= policy, default Halt) and
the HMP monitor captured all four vCPUs at the strand moment — the
riscv64 reproducer boot (ksoftirqd/2, aff=0x4, by-cpu=1, idle_mask=
0x0, why=3), addresses symbolized against the booted debug ELF with
addr2line:

```
cpu 0: ipi_stop_handler (unsafe.rs:1169)            — took the stop
        IPI, parked in the containment loop (smp_send_stop worked)
cpu 1: handle_software_ipi (riscv64/ipi.rs:139)     — the panic
        reporter ("by-cpu=1"), now servicing an IPI
cpu 2: software-interrupt trap; ra chain = panic_policy::apply:78
        (atomic load inlined) — a CPU inside the panic-policy loop
cpu 3: RawSpinlock::lock:318 <- grq_site_mark_at (sched.rs:674),
        s1 = 0xffffffff81395d68 = the GRQ lock word — THE PINNED CPU
        (ksoftirqd/2's own cpu) was spinning AT the GRQ
cpu 2 and cpu 3 both spin on that same GRQ word (cpus 2/3 s1 equal).
```

Mechanism reading (evidence, not yet conviction): during the strand
window the pinned CPU sat in grq_site_mark_at waiting for the GRQ —
a CPU that cannot get the GRQ cannot pick, so its own pinned
ksoftirqd strands past the 50-jiffy gate while every other CPU
legally refuses it on affinity. Whoever held the GRQ through that
window is the producer; this capture is POST-panic so the original
holder is not directly visible — the next capture wants a sysrq-l
landing INSIDE the 0.5 s strand window (the sysrql helper fires
every 30 s; the panic=5 cycling rig keeps sampling) or a pick-time
refusal trace. Hand-off evidence complete for the strand lane:
the reproducer, two arch captures, the frozen-machine vCPU state,
and the grq_site_mark_at waiter identity.

CORRECTION (same day): the DEADLOCK watchdog's `locked=` field is
the HOLDER bitmap (1 << owner cpu): 0x02 on the riscv64 SMP4 boot =
cpu1 — the panic reporter held the GRQ (the pick walk runs under
the GRQ, so the detector's own panic fires with it held — the
containment shape, not the producer). With that decode the u3e
frozen capture's cpu3 grq_site_mark_at spin is POST-panic downstream
(cpu1 held the GRQ into the apply loop; cpu3 arrived at the lock
after), NOT the strand-window state. The pre-panic GRQ holder is
still uncaptured; the strand window analysis above is accordingly
downgraded to open.

## The roaming corruptor, live bytes captured (2026-12-05, for the
## heapaudit lane): one qword of "/run/systemd/journal" text on the
## softirq stack

The merged main (rcu reaper fix landed) boots PAST the reaper wedge
and now dies at the corruptor strike the stack-align commit
predicted: GPF at rcu_softirq_handler+0x2a2, "Fatal exception in
interrupt" (x86 SMP2, services stage — observed twice back-to-back).
HMP memory read at the faulting CPU's stack (mqueue-a boot, machine
kept alive post-panic):

```
ffffca000006a4d8: 0x756f6a2f646d6574   = ASCII "temd/jou"
```

One qword of ASCII path text sits mid-stack in the softirq frame —
bytes 7..14 of "/run/systemd/journal/..." (the journald control
socket path; systemd is hammering /run/systemd/journal/socket at
exactly this boot stage). Everything around it is coherent stack
data (user pointers 0x2aaaab0a5330, frame links), so a SINGLE
8-byte chunk of a sun_path-style string landed where it does not
belong — the AF_UNIX path-copy family (sockaddr sun_path handling in
bind/connect/sendmsg) is the prime producer suspect: a copy that
targets kernel memory where the reference copies to user (or a
length/source mixup writing past its buffer). This matches the
corruptor's other faces: the rcu callback func overwritten with path
text (stack-align boot), the impossible mm_ops ring entry (mremap
addr=0x5 recorded as success — Task-adjacent scratch), and the
SEED-ALLOC-BAD-POP producer family.

Hand-off: the heapaudit round owns the hunt (stack-align lane). The
per-boot strike is deterministic enough to bisect: the text content
names journald's control socket as the path in flight at every
observed strike.

## The time-box interim's wedge, located (2026-12-05, for the stack
## align lane): Arc<VFS object> final drop takes VFS_STATE in softirq

The time-box build (7e6f9514c) wedges at the services stage with a
SOFTIRQ-STUCK storm (225 watchdog reports, no panic). HMP on the
frozen machine:

```
cpu0/cpu1 both spinning in RawSpinlock::lock,
  RBX = 0xffffffff80745fa8 = fs::vfs::VFS_STATE
  callers: alloc::rcs::Arc drop paths (+0x1ee / +0x31d) — an
  Arc<VFS object> final-ref drop
  DEADLOCK reports: locked=0x01 = holder bitmap bit0 = cpu0 —
  but cpu0 itself is IN the spin loop: self-held (the softirq
  interrupted a task context holding VFS_STATE, and the softirq's
  own Arc drop asks for the same lock on the same CPU)
```

Chain: the time-box zombie delay releases stacks from the timer
softirq context → the release cascade drops the last Arc references
to VFS objects → the object Drop takes VFS_STATE → self-deadlock
against the interrupted task context. This is the exact context
problem the reference's dput solves with trylock + defer-to-
process-context (dentry_kill never spins on the parent locks from
atomic context — it defers). The reaper-process-context shape of the
first RCU-delay fix had this right; the interim time box moved the
release back into atomic context and reintroduced the face. Hand-off:
the lane iterating the interim has the full anatomy; the durable
shape is the reference's (deferral, not a longer/shorter delay).

## The corruptor's poison value decoded (2026-12-05): pointer-shaped,
## not text — the sun_path suspect is dead, "misrouted pointer store"
## is the family

The INT-CTX regs instrument (7b605776a) caught its first strike on
the second deterministic-strike boot: at the rcu_softirq list-unlink
GPF, the trap frame's rax = **0x0025C0832D5AB500** — the poisoned
list-entry pointer. Non-canonical (bits 63:48 = 0x0025, bit 47 = 0).
Not ASCII: the "path-text writer" hypothesis is withdrawn — the
value is pointer-SHAPED (low bytes look like an address tail, the
top 3 bytes are foreign), i.e. a PARTIALLY-overwritten or misrouted
pointer store. Producer family: a stale/dangling pointer written
back into a list (use-after-free of an rcu_head's neighborhood), not
a string copy. (One sample; the shape stability check continues on
future strikes — the instrument prints rax on every one.)

## Six-boot verdict distribution (2026-12-05, the same release build)

strike-collector ran six sequential SMP2 Ubuntu boots and classified
each: 1x corruptor GPF (rax decoded above), 1x kernel #DF at 59 KB
(the deepest run; DF: overflow-detect miss, cr2 = user-pattern
0x2aaaac614000, task stack in the direct map — the stack16 wp5
face), 1x PICK-STRAND-LIVE (nmiwd/1 — the NMI watchdog thread also
strands; the strand family is not ksoftirqd-specific), and 3x the
SAME deterministic silent freeze:

```
[OK] Reached target nss-lookup.target
SCHEDULE-HOLDOUT caller=kernel/src/sched/sched.rs:7981 pid=0 base=0x1 (clamped)
<serial silence>
```

SCHEDULE-HOLDOUT = schedule() entry with a nonzero PREEMPT_MASK base:
ONE preempt_disable() leaked (never re-enabled) on the idle task's
schedule path, 3 of 6 boots, always at the same stage. The gate
comment names the standard instrument: the rux:leakhunt event arms
the acquire-site dump — the next boots run with
trace_event=rux:leakhunt so the leaking preempt_disable site names
itself. (Classifier note: the collector's 420 s timeout kills
healthy-but-slow boots; the "quiet death" label needs the raw-log
check that this analysis did — the three quiet boots are the
SCHEDULE-HOLDOUT face, not timeouts.)

## The strike vector is the tasklet softirq (2026-12-05): both
## rcu_softirq strikes inlined into tasklet_hi_action, same vector as
## the SOFTIRQ-STUCK face — the softirq-context release is the poison
## vector

Symbolizing around the two strikes puts both INSIDE the tasklet
softirq function (the rcu core is raised and processed on the
tasklet vector, vec=9 — the same vector the time-box interim's
stack-release callbacks run on):

- strike 1: +0x2a2 `mov 0x8(%rax),%rdx` — callback-list unlink,
  rax = poisoned entry (non-canonical, pointer-shaped)
- strike 2: +0x265 `mov (%rdi),%rax` — callback-list walk, rdi =
  poisoned node (NOT captured by the 4-register print; the
  five-register and now full-show_regs versions carry it)
- the SOFTIRQ-STUCK-WINDOW reports on the time-box build: vec=9,
  rip = RawSpinlock::lock — softirq-context lock acquisition against
  interrupted holders (the VFS_STATE self-deadlock already handed
  over)

Timeline correlation: the strikes widened when the stack release
moved onto call_rcu (the reverted RCU-delay fix added kstack-release
callbacks to exactly this vector) and changed shape again with the
revert. rcu_do_batch's own list discipline is reference-shaped
(extract under irqsave, invoke from the private copy) — the
corruption vector is the CONTEXT the releases run in: the interim
pulls allocator/VFS/GP-machinery locks and object drops into the
tasklet softirq, where they collide with interrupted holders
(self-deadlocks) and with the callback machinery's own state. The
reference's discipline is unambiguous: vfree from atomic context is
illegal — the final release defers to process context (a worker /
kthread), which the first RCU-delay fix's reaper shape had right.
Hand-off unchanged: the durable fix is deferral-to-process-context,
not a longer delay.

## Verification update (2026-12-05): both faces quiet on current main

The nine-boot dual hunt (six corruptor-sample boots + three
leakhunt-armed boots) on the current main: ZERO corruptor GPF
strikes (the face collapsed after the RCU-delay revert and the
vmap_stack fixes), and ZERO SCHEDULE-HOLDOUT recurrences (the
3-of-6 deterministic face stopped reproducing as the stack-align
lane's fixes landed — the leakhunt instrument stays one boot-flag
away if it returns). The dominant face left on these boots is
PICK-STRAND-LIVE (2 of 6; merge-bf's lane has the reproducer and
the captures). The show_regs full-frame capture and the leakhunt
flag remain the standing instruments: whichever face returns names
itself on the console.

## The strand's sharpest capture yet (2026-12-05): the pinned cpu was
## idle AND mid-pick — its own walk refuses the candidate 50+ times

Frozen machine on the newest strand panic (ksoftirqd/1, aff=0x2,
by-cpu=0, idle_mask=0x0), HMP + physical reads of the idle-protocol
statics:

- cpu0: panic_policy::apply (the panicking pick walk, GRQ held)
- cpu1: idle halt (irq_arm_i+0x112, HLT) — WW_IDLE_PHASE[1] = 1
  ("about to enter schedule"), POLLING_IDLE[0..1] = 0 (out of the
  poll window)
- why=3 decoded: the AFFINITY refusal (cpu_allowed false) — correct
  for cpu0 (aff=0x2 names cpu1 only)

The contradiction that IS the bug: idle_mask read 0x0 (no idle cpus)
while cpu1 was factually idle-halted — and cpu1's own idle pick runs
every 10 ms tick, walks the same timeline the detector found the
task in, affinity-clean for cpu1 — yet it refused/missed
ksoftirqd/1 for 50+ ticks. The refusal is therefore NOT affinity
(cpu1 passes) but one of the walk's OTHER gates (ownership_ok /
throttle / the timeline key the walk matches under). The strand is:
a task whose qword reads {RUNNING, on_cpu=0, claim=-1, LIVE} is
refused by EVERY cpu's pick — including the idle cpu the affinity
names. The gate that rejects it under those exact qword values is
the producer; instrument the per-cpu pick's skip decision
(note_pick_skip already records it per walk — arm the report on the
aged candidate) and the refusing gate names itself.
Hand-off: merge-bf's strand lane (active); captures complete —
reproducer, two frozen machines, the idle-protocol statics, and the
why=3 decode.

## The flood face (2026-12-05): the corruptor live on current main,
## diagnostic values printed as garbage

The panic=5 cycling boot on current main caught the corruptor in its
flood face: ~30 KB/s of console output with NO panic — the
PARAM-STALL printer (pid1's stall detector) re-firing endlessly,
its unix-fd inventory rows printing the template with EMPTY/garbage
values; the EPREBIND/P1PWAIT/socksnap diagnostics likewise printing
empty templates and binary fragments; the PARAM-STALL "trace-tail
begin/end" block EMPTY between the markers; the post-panic reboot
wedge (panic_reboot never completes). cpu0 sat in
Uart::puts_batch driving the flood; cpu1 looped in
handle_page_fault.

Reading: the diagnostic TEMPLATES (rodata) print intact — the
VALUES are garbage: the objects the diagnostics read (pid1's
fdtable/socket state, the trace-tail record ring) are scribbled.
This is the broadest observed face of the roaming corruptor on the
current main (previously: rcu callback list, Task fields, mm_ops
ring, softirq stack text). The flood face is a live reproduction
vehicle for the hunt: every PARAM-STALL pass prints the corrupted
values on the console — the value distribution across passes
characterizes the writer. The show_regs full-frame capture remains
armed for the strike face; the flood face adds the value-capture
channel (the serial log of a flooded boot IS the sample set).

CORRECTION (log analysis): the flood is ONE formatter invocation in
an infinite loop, not thousands of printer passes — the whole 9.8 MB
contains a single `unix fd=` line, identical at head and tail
(template + the same rodata fragments: "32bpp framebuffer",
"kernel/src/process/pid.rs"). The format machinery's argument walk
was poisoned: it walked past its argument array into adjacent
rodata descriptors and kept appending fragments forever; cpu0 sat in
Uart::puts_batch flushing the unbounded staging buffer. The poison
therefore landed in the fmt call's own stack state (the argument
array/index of the PARAM-STALL pr_warn) — one write event, one
infinite symptom. The next flood occurrence read LIVE via HMP at the
formatter frame names the poisoned slot precisely.

## Facility gap for the next session: the APIC error vector (ESR) is
## not implemented — the INIT-face sender cannot self-report

The silent-face boots (register reads failing from the HMP while the
machine is alive = a vcpu parked in INIT/SIPI-wait) point at a
corrupted ICR write self-delivering an INIT. The reference's
standard self-report for exactly this is the APIC error vector — and
Rux has NONE: no LVT ERR programming, no ESR read, no error vector
handler anywhere in the tree.

The reference shape is captured (apic.c sysvec_error_interrupt):
tickle the ESR first (write 0, Pentium erratum 3AP), read APIC_ESR,
EOI, then "APIC error on CPU%d: %02x" with the decoded
reason table (Send/Receive CS error, Send/Receive accept error,
Redirectable IPI, Send illegal vector, Received illegal vector,
Illegal register address). Wiring plan for this tree: vector 0xE6
next to the 0xE0-0xE5 APIC family (declare stub_230, extend the
apic_stubs array, route it next to irq_arm_ipi — a small ESR arm
with NO stop-capture), program LVT ERR (xAPIC 0x370 / x2APIC 0x83F)
to the vector in both apic init paths, and print with a rate cap
(the handler fires only when ESR != 0 — an error storm gets the
same budget discipline as every other report). Payoff: a corrupted
ICR write (the INIT-face candidate) fires the ESR on the SENDING
cpu and the console names it in the reference's own format.

## SKIP_HIST scan result (2026-12-05): the idle walk's refusals are
## outside the recording points

trace_event=rux:schedtrace arms (no "no such event" warning on the
boot log), the event gates are open — yet the SKIP_HIST table scans
EMPTY (all 256 slots zero) on the frozen strand machine. The
strand candidate's refusals flow through pick-walk branches that do
not reach note_pick_skip: the recording points cover the decision
path of one walk shape, and the IDLE walk's refusal path (the
50+ ticks that refused ksoftirqd/1 on its own pinned cpu) is outside
them. Next step: extend the recording to the idle walk's refusal
point (same note_pick_skip, same event gate — a coverage fix, not a
new instrument), re-run the reproducer, and the histogram names the
gate directly.

## The walk's refusal histogram is out (2026-12-05): the gate is
## CGROUP THROTTLED — two tasks refused 59,876 and 29,527 times

SKIP_HIST scanned on the frozen strand machine (schedtrace armed,
256-slot table read via the HMP physical window at 0x12e3d68):

```
slot88:  task=0xffff88807cc58000 n=2      foreign-claim=2
slot116: task=0xffff88807c474000 n=29527  throttled=29527
slot120: task=0xffff88807c478000 n=5      throttled=5
slot216: task=0xffff88807cfd8000 n=293    throttled=293
slot224: task=0xffff88807cfe0000 n=59876  throttled=59876
```

The dominant refusals are the CGROUP THROTTLED gate (task_cgroup_
throttled, skip_reason=4): two tasks refused ~30-60K times each.
A throttled task refused by the pick is normal WHILE the bandwidth
window is exhausted — 60K refusals means the replenish side never
opened the window for it (or the throttled bit is stuck). The panicking
strand (nmiwd/1, why=3 affinity) is a separate candidate shape; the
throttle-gate counts are the walk's real mass.

Next: identify the two tasks (pid/comm from the task addresses), read
their cgroup bandwidth state (quota/period/runtime), and check the
replenish timer (the reference's cfs_bandwidth slack_timer/start_
cfs_bandwidth_width path) — a lost replenish turns the throttle into
a permanent strand and, when the throttled set grows, the pick walk
spends its budget refusing it (the walk-cost face).

Method note: the SKIP_HIST physical-read scan works end to end
(skiphist-scan.py; the physical window 0x12e3d68 = VA-0xffffffff80000000).

## The ext4 deadlock identified (2026-12-05, user-confirmed): the
## journal stop waits for sibling handles under the VFS mutation mutex

The user identified the stall face as an ext4 deadlock. The cycle,
matching every capture this round:

- Task A (unlink/create/mkdir): takes VFS_MUTATION_LOCK (SleepMutex,
  the lookup+mutate window guard at vfs.rs:3787/3958) → the ext4
  inode op takes EXT4_BIG_LOCK → jbd2_journal_stop → the wait loop
  (transaction.rs 360-425) waits for txn.t_updates to drain.
- t_updates drains only when the SIBLING handles stop — and every
  sibling's journal_start/stop runs inside its OWN vfs_* mutation
  call, BLOCKED on the mutex A holds. The K2 comment (2026-11-30)
  documented this hostage family: the old 1M-iteration spin wedged
  the VFS lock for 45 minutes (12 instances).
- The K2 fix bounded the wait (600 schedule rounds, then spin_loop
  to the 30 s EIO deadline) — the wedges became 30-second whole-FS
  freezes instead of 45-minute ones. The hostage structure itself
  remains: A still holds BOTH locks through the entire wait.
- Downstream chain: the 30 s freezes stall services → systemd
  throttles their cgroups → the walk-refusal histogram's 30-60K
  throttled refusals (the SKIP_HIST capture above) → strand panics
  on the throttle-refused tasks' kin. The histogram counts are the
  systemd-side symptom of THIS deadlock.

The reference shape: journal stop waits on the transaction holding
NO namespace/VFS locks (the reference's VFS locks protect the
namespace window and are released before journal activity; journal
handles are per-filesystem and never need the namespace lock to
drain).

Fix plan (next session, with the per-caller restructure):
- The journal-stop wait loop must run with BOTH locks released —
  release VFS_MUTATION_LOCK + EXT4_BIG_LOCK for the wait rounds and
  reacquire after. SleepMutex has release_if_owner(pid) but the
  scoped guard's Drop would double-release — the release needs the
  guard-lifetime restructure at the vfs_* callers (the reference's
  own structure: namespace lock scope ends before journal activity)
  or a manual guard that tolerates mid-section release.
- Sanity: EXT4_BIG_LOCK still serializes the fs-side mutation; the
  VFS window's lookup already resolved. Interleaving another
  mutation during the wait is the reference's normal parallelism
  (per-inode i_rwsem there, no global VFS mutex at all).

## The journal fix VERIFIED + the next face captured (2026-12-05)

jbd2 deadlock fix (6abab5d4c) VERIFIED on the SMP2 Ubuntu boot: the
boot PASSED the previous death point (32-33 KB strand panics),
reached getty.target (login prompts) at 110 KB — the deepest run on
this flow — and kept going (146+ KB). Zero strand events. The
diagnostic VALUES all print correct (the flood face's garbage
templates did not reproduce): the journal deadlock was the feeding
ground for both the strand face and the flood face, and both went
quiet with it.

The NEXT face, captured live with the new instruments: at the
upower.service stage the box stalled with

- cpu1 stuck in sys_epoll_wait's wait-queue RawSpinlock (ra at the
  lock return), the lock held by cpu0 (holder bitmap 0x01)
- cpu0 running the stall-diagnostic suite (PARAM-STALL /
  PID1EPOLL-UNWATCHED / RWFRZ frames interleaving on the console —
  the values are all CORRECT now)
- the preempt-leak site self-named: SCHEDULE-HOLDOUT caller=kernel/
  src/syscall/misc.rs:3961 pid=337 base=0x1 (the epoll path leaked
  one preempt_disable)
- the NMI backtrace of cpu1 requested (output pending in the log)

The working hypothesis for this face: the stall-diagnostic pass on
cpu0 enumerates pid1's fdtable AND epoll interest set — the
enumeration takes the epoll wait-queue lock from cpu0's context
while cpu1's epoll_wait holds/is-waiting on it — the diagnostics
themselves are a deadlock party (the printer must not take the
wait-queue lock; pid1's interest-set snapshot has to read without
it, or the pass must run on a cpu that cannot hold it). Next: map
the diagnostic pass's lock set (PARAM-STALL/PID1EPOLL printers)
against the epoll wait-queue lock, and fix the printer's access
path (the reference's /proc/<pid>/fdinfo reads the epoll set under
the eventpoll's lock from a TASK context — a printer running in
timer/callback context needs the same lock or must defer).

## LOGIN REACHED (2026-12-05) + the post-login faces (next round)

The SMP2 Ubuntu boot on the journal-fix main REACHED THE LOGIN
PROMPT ("ub2404 login:" on the console) — the first run through the
full userspace bringup on this flow (previous boots died at
nss-lookup/upower). The journal deadlock fix plus the parallel
lanes' GS/GDT fixes closed the death zone.

Post-login faces for the next round (the machine survived them and
kept booting — gdm respawned workers, PrimeOff started):
1. hres-gate stuck on BOTH cpus (streak=100 each): the hres one-shot
   wheel stopped processing after login — timed wakes stall. The
   nohz re-arm rules (one-shot re-arm three precepts) are the first
   audit target.
2. handle_page_fault NULL+8 deref (rip=+0xfe4, pid=528
   gdm-session-wor, its first fault after exec — the worker died
   SIGSEGV, gdm respawned the next one). The full register file is
   in the serial log (the show_regs capture); "no reliable frames"
   from the walker — the faulting access inside the pf handler is
   the read target (likely a NULL mm/vma field on a fresh-execed
   task's first fault).
3. The SCHEDULE-HOLDOUT preempt leak (misc.rs:3961) fired once mid
   boot — the leakhunt boot names the acquire site when it returns.
4. modprobe jobs hang per-invocation (~90 s to the systemd timeout,
   five of them) — the modprobe task parks before/at its syscall;
   its trap frame names the syscall and the wait point.

## The hres-gate race scoped (2026-12-05): the add-path reprogram vs
## the idle-enter re-arm run unsynchronized

add_timer_wakeup_hres reprograms the calling cpu's LAPIC OUTSIDE the
table lock (deliberate — the clockevent write ordering comment), and
the nohz idle-enter re-arm/disarm on the same cpu reads the wheel
state WITHOUT synchronizing against that reprogram window. The race:
set_timer(fresh deadline) lands; the calling task sleeps; the cpu
enters nohz idle; idle-enter re-arms (or CANCELS) the LAPIC from a
stale view — the fresh deadline is disarmed into silence. Both cpus
idle at login → nobody fires → hres-gate stuck on both (streak=100).

The reference closes this with the clockevent base lock: the idle
reprogram decision and the hrtimer reprogram share it, so a deadline
landing during the idle transition either reprograms AFTER the idle
arm (visible) or the idle arm reads it. Fix shape for this tree: a
small hres-reprogram serialization (a dedicated irqsave spinlock
around both set_timer call sites — the add path and the idle-enter/
tick re-arm), so LAPIC reprogram decisions never interleave with
table updates. set_timer is called from hardirq too — the lock must
be irqsave and the call sites enumerated (add paths, idle enter,
tick re-arm, hrtimer inline expiry).

## The corruptor's producer found and fixed (2026-12-05, dcd3d3880):
## the kstack reaper requeued a DROPPED box — freed memory became the
## release path's own arguments

The OH-side strikes kept one fingerprint across every face: 8 bytes of
name/path text sitting in a pointer slot (the rcu callback func
"alinput."/"crypttest", the softirq stack qword "temd/jou", the
PARAM-STALL flood values, and this round the memset-dest GPFs —
RDI=RDX=R14=0x6f7365725f746567 = "get_reso" in an OS_FFRT_2_0 worker,
RIP memset+0x34; a prior strike on init decoded RDI/RDX/R14 =
0x6e61732f746effff = "\xff\xffnt/san" with RIP unreadable). "get_reso"
matches userspace JS-native function-registration names (system.img /
vendor.img content) — file text, not kernel rodata: the poisoned
pointer VALUES were file bytes, i.e. the writer freed a small heap
chunk and the reader consumed whatever reused it.

That reader was the kstack-reap drain itself (mm/vmap_stack.rs): on
the busy-PTE retry it dropped the KstackRcu box and then pushed the
now-dangling pointer back onto the FIFO. The next drain read
stamp/bottom out of the freed chunk — a name/path buffer by then —
and called free_stack() with that text as the stack bottom: the page
table walk unmapped and freed whatever frames the garbage VA hit, the
buddy handed those frames to a second owner, and file content landed
inside live kernel objects (rcu callback lists, Task fields, fdtables
— the whole flood face). The deterministic per-boot victim address,
per-boot name variation, and pointer-shaped AND text-shaped poison
samples are all one mechanism; the earlier "pointer-shaped, not text"
decode was a sample whose reused chunk held a stale pointer instead of
text.

Fix (dcd3d3880): the box is dropped only AFTER free_stack succeeds;
the busy path requeues the still-owned box. A/B: the buggy build
struck 1-in-1 verification boots on 6f797b573 (oh-tip-1, SMP2 OH);
the fixed build's series runs as oh-fix-*. The same free-then-read
shape should be screened in the RCU-callback era strikes' producer
(the RCU line owns that ledger page).

## hres-gate fix VERIFIED (2026-12-05): zero gate events through login
## with the serialization lock

The armed boot (hres_arm_lock wrapping the add-path reprogram and all
four nohz reprogram sites) reached the login prompt with ZERO
hres-gate events — the previous login run had the gate stuck on both
cpus at streak=100 immediately after login. The boot continued past
login (77 KB+, snapd failed non-blocking, the system live). The
post-login timer freeze face is closed.

Standing instruments: the show_regs full frame, the leakhunt flag,
the strike collector, and the SKIP_HIST scan all remain one boot-flag
away.
## The stack face after the first two hogs (2026-12-05): shallower
## spills on new victims, the frame census names the next three

The notify-scratch box (1,944 -> 184 B) and the lock-table insertion
pass (driftsort 4,152 B gone from F_SETLK) shrank the overflow: the
OS_FFRT ftruncate kill went 232 bytes past the guard (fix-boot 2,
abandoned locks, 304 DEADLOCK wedge) to 56/168-byte spills in NEW
victims on the same two chains (oh-v3-4: hilog in do_execve, survived
- kill without wedge, drm=144 to window end; oh-v3-5: device_manager
in the SAME ftruncate chain, kill from softirq context ->
SCHEDULE-ATOMIC panic at exit.rs:315). The per-frame census on the
fixed binary (objdump, push*8 + sub %rsp) names what is left on these
chains:

- handle_mm_fault 2,680 B - every nested demand-paging fault pays it
  (the exec chain's segment faults, the ftruncate chain's copy faults)
- tcp_timer timer_softirq_handler 4,312 B - runs on the interrupted
  task's stack (our softirqs do not switch stacks); a tick storm over
  any deep syscall chain carries this
- do_execve_elf 2,840 B + do_execve 1,192 B - the exec chain
  (hilog's spill)
- ext4_file_write_src 5,192 B - the write chain (known baseline entry)
- driftsort_main<T> 4,152 B PER INSTANTIATION - remaining: binder,
  memblock, TimerTable, x86_64 arch families (the RecordLock one is
  gone)

Also in this round: the WAKE-PID-MISS panic (fix-boot 3, timer.rs:901)
got the reference shape - add_timer_wakeup/_hres pin the target at arm
time for the self-sleep family (58be8f122); a fire after the sleeper's
exit now wakes a pinned refusing task instead of panicking on a
reaped pid.

Open policy face from oh-v3-5: the overflow kill ran do_exit from
softirq context (SCHEDULE-ATOMIC, exit.rs:315). The
handle_stack_overflow policy needs the same context gate the
reference uses (die in atomic = panic, not do_exit), or the kill must
defer to process context.

## The gdm/Xorg face (2026-12-05): /dev/dri/card0 EACCES — the logind
## chain gap

The journal-fixed main boots through the WHOLE userspace stack to
the GDM X session: Xorg exec'd via Xorg.wrap, the boot reached 180+
KB with all diagnostics printing correct values — and Xorg loops on
`open('/dev/dri/card0') -> EACCES (errno 13, pid 914)`.

The node EXISTS (devtmpfs created it — not ENOENT): the DENIAL is
permissions. The reference flow: Xorg.wrap asks systemd-logind (as
root) to open the device and pass the fd — and user@117.service (the
User Manager for UID 117/gdm) FAILED earlier in this boot, so the
logind path is down; the fallback direct-open runs as the dropped-
privilege gdm user and hits root:video 0660.

Fix candidates (next round, reference order):
1. user@117.service / the systemd --user manager gap (why it failed
   — its log this boot: needs the journal/user slice runtime) — the
   proper reference chain.
2. The device-node ACL: devtmpfs/static-nodes tmpfiles sets
   video:video 0660 + the udev uaccess tag; a boot-stage equivalent
   (mode 0666 on card0/renderD128 for the forensic boots) unblocks
   Xorg without logind.
3. Xorg.wrap's root-fallback flag (the reference's -configXorg.wrap
   needs-user flag path).

Also captured this boot: ERR-LATCH/ERR-WRITE sock recovery lines
(ECONNRESET handled — the unix socket reset/recovery working), zero
corruptor faces, zero strand events through 180+ KB.

## Next-round plan for the aggregate frames (2026-12-05, census-backed)

The two remaining trap/mm/exec monsters are NOT single-array frames:
do_execve_elf's explicit buffers are [u8;16]/[u8;8] plus heap Vecs,
and handle_mm_fault's 2,680 B is the compiler's layout of the whole
fault pipeline's locals. The treatment is function SPLITTING - break
each giant into noinline stages so one call chain never holds every
stage's locals (the ext4_file_write_src 5,192 B entry predates this
note and belongs to the same class). Each split is a perf-gate-domain
change (fs/mm/net+timer): measure before/after with the in-tree DFX
tools, same-rig A/B, before merging.

Candidates in census order:
1. tcp_timer tick 4,312 B - runs in softirq on the interrupted task's
   stack; a noinline split of manager tick / emit / wake legs takes
   ~3 KB off EVERY task stack the TCP softirq ever lands on.
2. do_execve_elf 2,840 B + do_execve 1,192 B - the exec chain
   (hilog's 56-byte spill sits here).
3. handle_mm_fault 2,680 B - every nested demand-paging fault.
4. ext4_file_write_src 5,192 B - the write chain.

Evidence base: run/frames-fix3.dis (post-hog-fix disassembly), the
oh-v3/v4 boot logs' overflow dumps (56/104/168/824-byte spills across
toybox/hilog/device_manager/foundation/OS_FFRT chains), and the
survival data (a process-context kill reaches full boot depth,
drm=144).

EACCES source correction: the node mode is NOT the issue — devfs
mknod carries 0o666 through new_char_device_with_mode (the P1 fix)
and the VFS permission check passes 0666 for any uid. The EACCES
comes from deeper in the char-node open path (the vfs layer's
device-open gate or the registry dispatch). The next boot arms the
fail printer with the failing LAYER (the vfs permission result vs
the registry dispatch result — two lines, same budget discipline)
and the layer names the fix site directly.
