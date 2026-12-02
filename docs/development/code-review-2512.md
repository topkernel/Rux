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
| 9 | mm | mm/* | NOT STARTED | |
| 10 | net | net/* | NOT STARTED | UDP loopback hang pending |
| 11 | ipc | ipc/* | PARTIAL (K4 setpgid) | sysv/msg/sem/shm full walk pending |
| 12 | drivers/virtio | drivers/virtio/* | NOT STARTED | |
| 13 | arch/x86_64 | arch/x86_64/*, arch/unsafe.rs x86 parts | PARTIAL (CSD) | entry/exit asm walk pending |
| 14 | arch/riscv64 | arch/riscv64/* | PARTIAL (CSD) | |
| 15 | arch/aarch64 | arch/aarch64/* | PARTIAL (CSD) | |
| 16 | syscall layer | syscall/*.rs | PARTIAL (setpgid, epoll) | per-call walk pending |
| 17 | trace/debug | trace/, debug/ | NOT STARTED | |
| 18 | timer | timer/* | NOT STARTED | pid-keyed wake + nohz kick audited in F4 round |
| 19 | drivers/intc | drivers/intc/* | PARTIAL (resched guard 2cdac2cdb) | |
| 20 | ipc/binder | ipc/binder.rs | NOT STARTED | |

## Findings index

- P0-U1: intermittent slab-128 spinlock-vs-IRQ deadlock, udev coldplug,
  Ubuntu boot 1-in-2. OPEN.
- F4: riscv64 fsfuzz sleeping park, fdreap retire-cycle correlation.
  OPEN (race-class; see the F4/F5 doc for the full trail).
- p2_ctxsw residual: 1.51-1.59 vs anchor 1.242 on post-wedge trees.
  OPEN (attribution pending clean post-wedge measurement).
- send_ipi offline-hart: FIXED 2cdac2cdb.
- KSTACK_BLOCKS wedge: FIXED 60b743dce.
- F3 epoll wake-shard UAF: FIXED (repr(C) + pins).
- K4 setpgid session-leader rule: FIXED 4994ae9cc.
