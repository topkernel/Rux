# Rux Kernel Lock Ordering

This document defines the lock acquisition hierarchy for the Rux kernel.
All code paths that acquire multiple locks must follow this order to prevent deadlocks.

## Lock Hierarchy

Locks must be acquired in order from Level 0 (outermost) to Level 4 (innermost).
Release order is the reverse.

```
Level 0 (outermost): IRQ disable (irq_save / save_and_disable_irq)
  |
  +-- Level 1: preempt_disable (preempt_count_add(PREEMPT_OFFSET))
        |
        +-- Level 2a: GRQ lock (kernel/src/sched/sched.rs: GlobalRunQueue.lock)
        |     |
        |     +-- Level 3a: per-zone lock (kernel/src/mm/zone.rs)
        |     |
        |     +-- Level 3b: futex hash bucket lock (kernel/src/sync/futex.rs: HASH_HEADS[i])
        |           |
        |           +-- Level 4: waiter slot lock (kernel/src/sync/futex.rs: WAITER_POOL[i])
        |
        +-- Level 2b: process tree lock (kernel/src/process/task.rs)
        |
        +-- Level 2c: inode lock (kernel/src/fs/)
        |
        +-- Level 2d: dentry cache lock (kernel/src/fs/)
```

## Sleeping mutexes (outside the spinlock hierarchy)

`SleepMutex` (kernel/src/sync/mutex.rs) is the coarse-lock primitive
for locks that may be held across blocking I/O (reference rule 0: such
a lock is a mutex, never a spinlock). It does not disable preemption
while held, so it sits OUTSIDE the preempt/spinlock hierarchy above:
it is taken in task context, its holder may sleep in virtio I/O, and
its waiters park on the lock's FIFO wait list (since 2026-12-22 in the
reference mutex's shape: one owner word with the waiters, hand-off and
pick-up bits, each waiter's node on its own stack; before, a hand-made
token protocol that could lose a wake,
`docs/test/2026-12-19-sleep-mutex-handoff.md`). Its only spinlock is
the internal `wait_lock`, which guards the list and the hand-off; it
is held for a few instructions and never across I/O.

Instances and their sanctioned nesting (outer → inner):

```
VFS_MUTATION_LOCK (fs/vfs.rs) -> EXT4_BIG_LOCK (fs/ext4/mod.rs) -> I/O
```

Rules (INV-LOCK-8):

1. A SleepMutex must never be taken while holding any spinlock or with
   preemption disabled — the waiter must be able to call schedule()
   (interrupt context is forbidden outright).
2. SleepMutexes may nest inside each other ONLY in the order above
   (VFS_MUTATION_LOCK before EXT4_BIG_LOCK); both are task-recursive
   (owner pid + depth), so same-task re-entry is legal.
3. Spin-family locks (Spinlock/RwSpinlock) NEVER sleep and never call
   schedule() anywhere in their acquire — sections must stay short by
   construction. A lock whose holder can block must be a SleepMutex,
   not a spinlock (the historical yielding-spinlock divergence and its
   lost-park wedge were exactly this violation; deleted 2026-11,
   sync-realign lane).
4. Exit-path hygiene: do_exit force-drops both statics via
   release_if_owner (RAII never runs through do_exit).

Below EXT4_BIG_LOCK sits the ext4 entry mutex, `ENTRY_MUTEX`
(fs/ext4/namei.rs; a binary semaphore, so it has no owner and is not
re-entrant). It serializes directory-entry mutations and is held across
the journal bracket, so the journal and buffer locks are taken inside it
(INV-LOCK-9):

```
VFS_MUTATION_LOCK -> EXT4_BIG_LOCK -> ENTRY_MUTEX -> journal/buffer
```

## Key Nesting Paths

### Path 1: Spinlock (any variant)

```
irq_save -> preempt_disable -> spinlock::lock -> ... -> unlock -> preempt_enable -> irq_restore
```

Source: `kernel/src/sync/spinlock.rs` `lock_irqsave()` (line 192) and `Drop` (line 329).

### Path 2: GRQ lock (scheduler)

```
irq_save -> preempt_disable -> grq.lock -> enqueue/dequeue -> grq.unlock -> preempt_enable -> irq_restore
```

Source: `kernel/src/sched/sched.rs` `lock_irqsave()` (line 85) and `GrqGuard::Drop` (line 181).

### Path 3: Futex wait

```
irq_save -> preempt_disable -> bucket_lock -> waiter_slot_lock -> ...
  -> unlock_waiter_slot
  -> set_state(INTERRUPTIBLE) [under bucket_lock]
  -> unlock_bucket -> preempt_enable -> irq_restore
  -> schedule() [GRQ lock acquired independently]
```

Source: `kernel/src/sync/futex.rs` `futex_wait()` (line 253).

### Path 4: Futex wake (CRITICAL)

```
irq_save -> preempt_disable -> bucket_lock
  -> waiter_slot_lock -> unlock_waiter_slot
  -> Task::wake_up -> enqueue_task
    -> irq_save -> preempt_disable -> grq.lock  [NESTED: GRQ inside bucket]
    -> enqueue_task_locked
    -> grq.unlock -> preempt_enable -> irq_restore
  -> unlock_bucket -> preempt_enable -> irq_restore
```

Source: `kernel/src/sync/futex.rs` `futex_wake()` (line 317).

**INV-LOCK-5**: GRQ may nest inside futex bucket lock, but never the reverse.

### Path 5: Scheduler context switch

```
__schedule():
  irq_save -> preempt_disable -> grq.lock
  -> pick_next_task
  -> grq.unlock_irqretain() [unlock + preempt_enable, keep IRQ disabled]
  -> context_switch [runs with IRQ disabled]
  -> irq_restore
```

Source: `kernel/src/sched/sched.rs` `__schedule()` (line 556).

### Path 6: virtio-net device locks

```
VirtIONetDevice lock order (drivers/net/virtio_net.rs):

    {rx_queue | tx_queue} -> stats          (poll/xmit statistics update)
    rx_queue -> rx_last_used                (poll RX cursor)
    rx_queue -> rx_buffers                  (refill_rx_buffers)
    stats                                   (get_stats — never nested)

**INV-LOCK-6**: stats may nest inside rx_queue/tx_queue, never the
reverse — nothing may hold stats and then acquire a queue lock. The
poll() fast path once kept its stats guard alive across
recycle_rx_buffer() -> refill_rx_buffers() -> rx_queue (stats -> rx),
an AB-BA against another CPU's rx_queue -> stats; under sustained RX
(hdc file send) the watchdog flagged rx_queue (VIRTIO_NET+0x68) vs
stats (VIRTIO_NET+0xE8) spinning on both CPUs. The guard is now
block-scoped to the two counter updates.

## Invariants

| ID | Invariant | Enforcement |
|----|-----------|-------------|
| INV-LOCK-1 | preempt_disable must precede any spinlock acquire | Spinlock::lock() calls preempt_disable |
| INV-LOCK-2 | irq_save must precede preempt_disable when both needed | lock_irqsave() order: irq -> preempt -> lock |
| INV-LOCK-3 | Release order: unlock -> preempt_enable -> irq_restore | Guard Drop order |
| INV-LOCK-4 | No lock acquisition cycles (deadlock-free) | Hierarchy documented here, verified by SPIN |
| INV-LOCK-5 | GRQ nests inside bucket lock, never reverse | futex_wake path, verified by SPIN |
| INV-LOCK-6 | stats nests inside virtio-net queue locks, never reverse | virtio_net poll/xmit (drivers/net) |
| INV-LOCK-7 | leaf-PTE exclusion: vma_manager -> PTE section (global epoch + per-mm pte_lock) -> page_desc; global-epoch WRITE sections never nest inside ANY PTE section; per-mm PTE sections of the same mm never nest | mm/mm_struct.rs PteLock, arch mm_ops PTE_MODIFY_LOCK |
| INV-LOCK-8 | SleepMutex (sleeping mutex): never taken with a spinlock held or from IRQ context; nests only VFS_MUTATION_LOCK -> EXT4_BIG_LOCK; spin-family locks never sleep | kernel/src/sync/mutex.rs; see "Sleeping mutexes" above |
| INV-LOCK-9 | ext4 entry mutations (create, mkdir, mknod, symlink, link, unlink, rmdir, rename) are entered with EXT4_BIG_LOCK held by the caller; the entry mutex is taken under the big lock and every later take of the big lock inside the entry body is a re-entry | debug assertion at each entry (fs/ext4/namei.rs); suite test `kernel create under the big lock`; see "ext4 entry mutex" below |
| INV-LOCK-10 | The inode cache lock (ICACHE, fs/inode.rs) nests before the page cache's per-inode lock, and only as the read-only dirty probe of the eviction rule (`icache_entry_has_dirty_pages`); the page cache never takes ICACHE | kernel/src/fs/inode.rs; see "Inode cache" below |
| INV-LOCK-11 | The lock of the attributes map of an inode (`Inode.xattrs`) nests before the lock of its parsed access list (`Inode.acl_access`); the reader that has to parse the list from the map releases the lock of the list first, so the map is never taken under the list | kernel/src/fs/xattr.rs; see "Attributes of an inode" below |
| INV-LOCK-12 | The process tree lock (task.rs `PROCESS_TREE_LOCK`) is taken in task context only, never from a hardirq or a softirq; the threads parked in wait4/waitid sit on one queue of the thread group (`SignalStruct::wait_chldexit`), so waking them walks no ring and takes no tree lock | kernel/src/process/exit.rs `wake_group_chldexit`; the suite test `the child-exit wait queue of a thread group`; see "Process tree lock" below |
| INV-LOCK-13 | The loop device's binding lock (`LoopDev.file`, a spinlock) guards the binding alone; the three management ioctls run under EXT4_BIG_LOCK and nothing that can block (the reuse-row drop, the buffer-cache invalidate, the release of the backing file) runs with the binding lock held | kernel/src/drivers/loop_dev.rs `loop_set_fd`, `loop_clr_fd`, `loop_change_fd`; see "Loop device management" below |
| INV-LOCK-14 | No task waits for a write-back to end (`PageCache::wait_writeback_idle`, `wait_all_writeback_idle`) with a spinlock held, with preemption disabled, or with EXT4_BIG_LOCK held: the flush it waits for takes the big lock for its write | fs/page_cache.rs (`writeback_wait_possible`); fs/ext4/file.rs `ext4_write_and_wait_range`, `ext4_setattr`, `ext4_fallocate_on`; see "Waiting for write-back" below |
| INV-LOCK-15 | A walk of an extent tree that runs without EXT4_BIG_LOCK goes through `extent::tree_read` and may end by taking EXT4_BIG_LOCK; such a caller holds nothing but locks ordered before the big lock (VFS_MUTATION_LOCK, the lock of the file description, the loop device's I/O lock), and a caller that holds a spinlock or has preemption disabled never waits for a writer | kernel/src/fs/ext4/extent.rs `tree_read`, `TreeWrite`, `TREE_STATE`; see "Tree walks without the big lock" below |

## Typed lock keys (the hierarchy as types, 2026-10)

`kernel/src/sync/lockkey.rs` gives the ordering classes of the table
above a TYPE surface: each class is a zero-sized key
(`GrqKey`, `FutexBucketKey`, `NetQueueKey`, `NetStatsKey`) and a
permitted nesting is an explicit `impl CanNestInside<Outer> for Inner`.
Acquiring a keyed lock while another keyed lock is held goes through
`KeyedRawSpinlock::lock_nested(&outer_guard)`, which only compiles when
that impl exists — INV-LOCK-5's reverse order (bucket inside GRQ) and
same-level nesting are compile errors, not deadlocks:

```text
impl CanNestInside<FutexBucketKey> for GrqKey      // INV-LOCK-5 forward
impl CanNestInside<NetQueueKey> for NetStatsKey    // INV-LOCK-6 forward
// reverse and same-class impls DO NOT EXIST — that absence IS the
// invariant
```

Migration is opportunistic (the D-6/D-4 doctrine): unkeyed spinlocks
keep compiling; a pair adopts keys when its invariant is named here,
and the adoption must not widen the subsystem's public API. Adopted
so far: the GRQ lock itself (`GlobalRunQueue.lock:
KeyedRawSpinlock<GrqKey>`) and the futex `HASH_HEADS` buckets
(`KeyedSpinlock<FutexBucketKey, Option<usize>>`) — INV-LOCK-5's fence
is LOAD-BEARING end to end: a held guard mints a zero-sized `NestProof`
(guards are the only minters), futex_wake's R12-2 section calls
`Task::wake_up_in_futex_bucket(task, &head.proof())` ->
`wake_up_enqueue_nested` -> `lock_irqsave_nested(&proof)`, and every
hop of that chain demands the proof; the reverse direction (bucket
inside GRQ) still compiles nowhere because no impl exists, and the
same-class double-bucket acquire of FUTEX_REQUEUE (lo/hi, index
ordered) deliberately stays on the plain API — the keyed surface
fences ACROSS classes, not within one. Pending pairs: the INV-LOCK-6
stats/queue pair. The futex WAITER_POOL slot locks are keyed
(`WaiterSlotKey`, slot-inside-bucket impl): the wake-chain walk and
the diagnostic scan acquire proof-checked; the top-level allocator/
free paths stay plain, and the requeue relink window's same-class
double-slot holds stay plain by design. The unit group `lockkey` pins the
positive mechanics incl. the data-guard proof chain; the negative half
is a compile-time fact (snippets that must not build are documented in
the test).

The irqsave/preempt discipline (INV-LOCK-1/2/3) is deliberately NOT
keyed — that window is typed by CpuLocal's guard (divergence D-7); one
mechanism per concern.

## Per-mm PTE lock (leaf-PTE exclusion, 2026-10)

User-half leaf-PTE writers exclude through a two-level scheme that
replaces the former single global `PTE_MODIFY_LOCK` Spinlock (which
serialized every leaf-PTE write across ALL mms — the fork-walk CPU
monopoly of the SC-SESSIONS wall):

```
                    GlobalPteLock (arch mm_ops::PTE_MODIFY_LOCK,
                    RwSpinlock<()> — one static per build)
                   /                                       \
      SHARED (read): per-mm PTE sections        EXCLUSIVE (write): global
      = PteLock::lock() =                        = PTE_MODIFY_LOCK.lock()
        PTE_GLOBAL.read() + mm.pte_lock spin       the old single-lock
        (x86_64 split mode; cross-mm sections       semantics, whole-domain
        on different mms run CONCURRENTLY)          exclusion
```

Rules (INV-LOCK-7):

1. **x86_64 split mode**: every leaf-PTE writer that can reach the
   owning `MmStruct` takes `pte_lock_for(mm)` = the mm's `PteLock`
   (global epoch read + per-mm spin). Sites: demand/COW/swap faults,
   fork-walk parent chunks, brk/mmap/mprotect/mremap/mlock,
   rmap/compact (per-mm, one mm section at a time, mm Arc-pinned),
   ashmem, and mm teardown via the dying mm's own lock
   (uncontended by construction: last-Arc + synchronize_rcu drain).
2. **Global mode (sites without a reachable mm — all arches)**:
   `PTE_MODIFY_LOCK` (GlobalPteLock) held exclusive. Split mode went
   live on ALL architectures with the 2026-10-31 perf review
   (`PteLock::lock` in mm/mm_struct.rs, adopted by `pte_lock_for` on
   riscv64/x86_64/aarch64 alike) — per-mm PTE writers of different mms
   now run concurrently on every arch. The remaining direct global
   users are: ipc/binder.rs + ipc/sysv_shm.rs installs (IPC line's
   files — excluded against per-mm readers by the epoch, no code
   change needed there), `map_user_region`/kernel-root maps
   (exec/fresh-table/device cold paths), and the unpublished-tree
   teardown handle (`FRESH_TREE_PTE_LOCK`).
3. **Nesting**: global-epoch WRITE never nests inside any PTE
   section (write-inside-read is a self-deadlock; write-inside-write
   likewise). Two per-mm sections may only overlap when they hold
   DIFFERENT mms' spinlocks (both hold the epoch shared). A path may
   never hold two sections of the SAME mm. These rules transfer the
   old single-lock deadlock-freedom: any nesting edge forbidden above
   would also have self-deadlocked on the former global Spinlock.
4. **Ordering position unchanged**: the PTE section sits where the old
   `PTE_MODIFY_LOCK` sat — after `vma_manager` (RwSpinlock, read or
   write), before `page_desc` locks. No site may take a vma lock
   while holding a PTE section.
5. Kernel-half table writes (copy_kernel_mappings at mm creation,
   boot-time alias installs) touch only fresh/unpublished tables and
   take no PTE section; they must never be moved under a PTE section
   held by the same task (rule 3).

## preempt_count Bitfield

The `preempt_count` field (AtomicI32 in Task struct) tracks nesting depth:

```
bits [0:7]   PREEMPT_MASK  (0x000000FF)  preempt disable depth
bits [8:15]  SOFTIRQ_MASK  (0x0000FF00)  softirq nesting count
bits [16:19] HARDIRQ_MASK  (0x000F0000)  hard IRQ nesting count
bit  [20]    NMI_MASK      (0x00100000)  NMI count
bit  [26]    PREEMPT_ACTIVE (0x04000000)  actively preempting (reserved)
```

Source: `kernel/src/interrupt/preempt.rs` lines 7-40.

`preemptible()` returns `true` only when preempt_count == 0 (all fields zero).
Schedule is called only when preemptible (enforced in `trap.S` line 626 and `trap.rs` line 261).

## Known Concerns

1. **Futex wake GRQ nesting**: `bucket_lock -> GRQ_lock` is the deepest nesting path.
   If any code path acquires GRQ first and then tries bucket_lock, deadlock results.
   Currently no such path exists, but new code must be audited.

2. **Waiter slot lock nesting**: `bucket_lock -> waiter_slot_lock -> unlock -> [GRQ_lock]`
   The waiter slot lock is short-lived (acquire+release within bucket_lock), but
   the GRQ lock acquisition in wake_up happens while bucket_lock is still held.

3. **Multiple waiter slot locks**: In futex_wake, multiple waiter slots may be
   locked/unlocked sequentially within a single bucket_lock hold. Each is independent
   (no nesting between waiter slots).

## Verification

SPIN/Promela models verify these invariants:
- `kernel/verify/spin/futex_wait_wake.pml` — no lost wakeup (INV-FUTEX-1)
- `kernel/verify/spin/lock_ordering.pml` — no deadlock (INV-LOCK-4)
- `kernel/verify/spin/interrupt_preempt.pml` — preempt_count balance (INV-PREEMPT-1)
- `kernel/verify/spin/sched_enqueue_dequeue.pml` — nr_running consistency (INV-SCHED-1)

Run: `make spin`

---

### PI futex locks (2026-11-05, INV-LOCK-PI-1)

The PI futex engine (kernel/src/sync/futex_pi.rs) adds one lock class:
the per-hash PI bucket (PI_BUCKET_HEADS). Fixed order:

  plain futex hash bucket -> PI bucket -> PI pool slot

FUTEX_CMP_REQUEUE_PI is the only operation that holds a plain bucket
while taking PI locks, and it always takes them in that order; the PI
ops themselves take only PI bucket + pool slots. Task::wake_up runs
under the PI bucket lock (the plain side's C8 invariant, same rule).

---

### ext4 entry mutex (2026-12-07, INV-LOCK-9)

`ENTRY_MUTEX` (fs/ext4/namei.rs) guards every directory-entry mutation.
The bodies that take it also reach the block and inode allocators, which
take EXT4_BIG_LOCK again. That is legal only as a re-entry, so the rule
is: an entry body is entered with EXT4_BIG_LOCK already held by the
caller. The VFS wrappers (fs/ext4/mod.rs, `ext4_*_wrapper`) do that; so
does the one kernel-side caller, `ext4::create_file` (the persistent
printk log), since 2026-12-07.

The violation it closes: the persistent log thread called
`ext4::create_file` with no lock held, so its mkdir took ENTRY_MUTEX
first and then asked for EXT4_BIG_LOCK inside the block allocator. On
the VFS path a creator holds the big lock and queues on the entry
mutex. With both pending the two wait for each other for good, and as
the creator also holds VFS_MUTATION_LOCK every later file creation,
deletion and rename in the system parks behind them. Seen on two boots
out of two (uptime 33 s and 38 s, lock snapshot through the gdbstub):
appspawn (pid 340) held VFS_MUTATION_LOCK and EXT4_BIG_LOCK and was the
only waiter on the entry mutex (count 0); the log thread (pid 303) held
the entry mutex and was one of 24 waiters on the big lock; 14 waiters
on the VFS lock; all four CPUs idle.

Enforcement: `assert_entry_runs_under_big_lock()` runs before the entry
mutex is taken in each entry body (a debug assertion, so the suite,
which runs on a debug build, checks every path it covers); the suite
test `kernel create under the big lock` (kernel/src/tests/mkdir_unlink.rs)
drives `ext4::create_file` through the mkdir branch.

### Process tree lock (2026-12-10, INV-LOCK-12)

The process tree lock serializes the children lists, the thread rings
and the thread count. Its sections are short and every one of them runs
in task context: fork, exit, wait, the two signal calls that walk the
group (`kill` and `exit_group`). The lock is taken with interrupts on,
so a task holding it can be interrupted, and the rule above is what
keeps that safe: nothing a hardirq or a softirq runs may take it.

The rule was found by breaking it. The exit paths woke the threads
blocked in wait4 by walking the ring and waking each member's own
queue, one queue per task, under the tree lock. The RCU callback that
frees a task's storage re-arms the deferred parent notification
(`notify_parent_if_any`); that notification is stored in a per-CPU slot
and delivered at the next context switch on the CPU, and a notification
that finds the slot occupied is delivered at once — from the softirq.
A task interrupted while it held the tree lock then watched its own CPU
spin on the lock forever: `DEADLOCK: spinlock stuck ... locked=<the
holder CPU + 1>` on every other CPU, the waiter site
`wake_group_chldexit`, the holder the CPU the word names and the same
site waiting there (preempt count `0x103`: one lock held by the
interrupted task, one softirq layer on top). It took the login of the
Ubuntu desktop once in about six boots, and 18 s of a stress that
crashes multi-threaded processes while processes and threads churn.

The reference keeps the queue in the signal structure
(`signal->wait_chldexit`), one for the thread group: CLONE_THREAD
requires CLONE_SIGHAND, so every thread of a group reaches the same
queue, a fork's copy of the signal structure starts with an empty one,
and the exit paths wake it with no ring to walk. With that shape the
softirq takes no tree lock; the same stress ran 240 s without a
deadlock line. The suite test `the child-exit wait queue of a thread
group` pins the sharing.

### Inode cache (2026-12-08, INV-LOCK-10)

The inode cache (`fs/inode.rs`) is the identity map of the on-disk
inodes: a lookup that finds an entry gets the one VFS inode of that
on-disk inode, the object that every open file, cached dentry and
writeback of it share (INV-ICACHE-IDENTITY). An entry leaves the cache
only when nobody outside it holds the inode and it has no dirty
page-cache page. A bucket holds more than one entry only while a new
arrival finds every entry of the bucket still in use.

The dirty probe is the one nesting this adds. `icache_entry_evictable`
runs under ICACHE and asks the page cache whether the inode has dirty
pages (`dirty_extent_hint`: a claim-window probe and the per-inode
lock, both spin-family, read only). The page cache takes no ICACHE lock
anywhere, so the order is ICACHE -> page-cache per-inode lock, never
the reverse.

Why writeback needs that object: a buffered write keeps the bytes in
page-cache pages and the new file size in the VFS inode; writeback
writes the pages through the inode it finds in this cache, with that
size. An inode that was dropped from the cache while it still had dirty
pages is rebuilt from the disk inode, whose size lags.

The violation it closes: a bucket held one inode and a new arrival
overwrote the bucket whatever the occupant was. With 5000 sequential
inode numbers all 1024 buckets are in use and some hold five, so a
system start drops entries constantly. On the OH image the inode of an
open file was dropped while its dentry still held it; writeback built a
second VFS inode and wrote the blocks through that one; the next open by
path got the first object back from its dentry, whose cached block map
had no extent, and the file read as a hole. In the suite: 1000 written
bytes came back as 1000 zeros with the right bytes on the disk. On the
image: the files written at 2 s of uptime on the debug disk (three
probe outputs) read back as zeros at 100 s.

Enforcement: the suite test `writeback after inode cache pressure`
(kernel/src/tests/writeback_inode.rs) writes a file, closes it, adds
more inodes than buckets, runs the system-wide writeback, drops the
cached pages and reads the file back from the disk; `held inode keeps
its identity under pressure` (kernel/src/tests/icache.rs) checks that a
held inode is still the same object after the same pressure.

### Attributes of an inode (2026-12-09, INV-LOCK-11)

An inode keeps its extended attributes in a map (`Inode.xattrs`, a
spinlock over an optional `BTreeMap`, taken when one is read or
written) and its parsed access list of POSIX beside it
(`Inode.acl_access`, a spinlock over an optional `Arc<[Entry]>`). A
permission check reads the `Inode.has_acl` flag first, with no lock;
for an inode without a list, which is every inode a task has not given
one, that is the whole cost. An inode with a list takes the lock of the
list and clones the `Arc`.

The one nesting is the writer's: `put` and `load` in fs/xattr.rs hold
the lock of the map and then take the lock of the list, so that the
list and the attribute it is parsed from change together. The reader
that finds the list not parsed yet
(`access_list`) takes the lock of the list, finds it empty, releases
it, and reads the map: the lock of the list is never held while the
lock of the map is taken. The order is `xattrs` -> `acl_access`, never
the reverse.

Both are leaf locks. Nothing is taken under them but the allocation of
a map entry, and nothing sleeps under them.

### Loop device management (2026-12-17, INV-LOCK-13)

A loop device keeps its backing file behind a spinlock
(`LoopDev.file`), and the request path takes the device's I/O mutex
(`io_lock`, a SleepMutex) and then that spinlock for the moment it
clones the file. The management ioctls change the binding: LOOP_SET_FD,
LOOP_CLR_FD and LOOP_CHANGE_FD. Two of them also drop the reuse row of
the device's ext4 instance (`ext4::loop_instance_invalidate`), and
LOOP_CLR_FD drops the device's cached buffers and releases the backing
file.

The order is EXT4_BIG_LOCK -> (io_lock) -> binding lock. The three
management ioctls take the big lock for the whole call and the binding
lock for the change of the binding alone. The backing file is released
after both locks are gone: its close may sleep.

The violation it closes: LOOP_SET_FD and LOOP_CLR_FD called
`loop_instance_invalidate` with the binding lock held, and that call
took the big lock, a sleeping mutex acquired under a spinlock
(INV-LOCK-8 rule 1). The waiter cannot sleep there: `SleepMutex::
lock_inner` spins while the preempt count is non-zero. The flush of a
file on the stacked filesystem holds the big lock and issues the
device's request, which takes the binding lock for its clone; a detach
that ran meanwhile held the binding lock and spun for the big lock.
Neither ended. On the LTP device tests: `DEADLOCK: spinlock stuck` on
`LOOPS[0].file` with the lock word naming the other CPU, that CPU's
task reported as the monopolist in `SleepMutex::lock_inner`, and every
later request of the device behind them.

### Waiting for write-back (2026-12-17, INV-LOCK-14)

A flush takes a page's dirty bit when it collects the page, so a page
another flush carries is not dirty any more and a later flush does not
collect it. Callers that must see the file's bytes on the device (a
truncate, a punch hole, fsync, msync(MS_SYNC), sync_file_range's wait,
a direct read's pre-flush, sync(2)) wait for the flushes in flight
(`PageCache::wait_writeback_idle`, `wait_all_writeback_idle`). The
flush waited for takes EXT4_BIG_LOCK for its write, so the wait is
taken before the caller has that lock: `ext4_setattr` and
`ext4_fallocate_on` wait, then lock; `ext4_write_and_wait_range` is
called before `ext4_sync_file` locks; sync(2) waits between two passes
of `flush_all_dirty`, holding nothing. A caller that holds a spinlock
or has preemption disabled gets no wait (`writeback_wait_possible`).

### Tree walks without the big lock (2026-12-18, INV-LOCK-15)

The extent trees change under EXT4_BIG_LOCK: the extent engine's
editors, the indirect-block engine's, the publication of a root into
the cached copy of an inode, and the paths that hold a tree between two
edits of theirs (a punch, a truncate, fallocate, the removal of an
inode's blocks) each open a section (`extent::TreeWrite`) inside the
lock. Three kinds of reader walk a tree without the lock: a direct
read, the probe of an indexed directory, and the kernel's reader of a
file by path. The walk is validated against the sections
(`extent::tree_read`): its result is used only when no section ran
from the start of the walk to its end.

A reader that keeps meeting a writer waits for the big lock, which
every section's writer holds until its change is complete. So the
reader may take EXT4_BIG_LOCK, and it holds at that point one of three
things: nothing, VFS_MUTATION_LOCK, or the lock of the file description
it reads (`File::io_lock`; a loop request adds the loop device's I/O
lock in front of it). That is the order the cached read already keeps
when it takes the big lock on a miss, and nothing takes the lock of a
file description under the big lock: the lock is taken in the read,
write and fault-population entries only.

A caller that holds a spinlock, or runs with preemption disabled,
cannot sleep on the big lock and must not wait a writer out either:
the writer may be waiting for that spinlock inside its section. It
walks without the validation after a short spin, as every walk ran
before there was one. The callers of the walks found by reading the
code hold a sleeping lock or none; the branch is there for a caller
that holds a spinlock, which is the case the rule above is about.

The retry budget of a reader that may sleep is small (2000 attempts):
a section of an editor ends in microseconds, and a longer one belongs
to a task that holds the big lock until it is done, so the reader
sleeps there instead of spinning.

### Direct reads against a truncate (2026-12-24, INV-LOCK-16)

A direct read resolves its blocks without the big lock and reads them
from the device; a truncate or a punch hole frees blocks under it. The
blocks a read has resolved must stay the inode's until the device has
delivered them, so the change that frees waits for the read: the inode
counts its direct requests in flight (`Inode::dio_state`, the
reference's i_dio_count), and the change holds the gate of the inode
while it waits and frees (`fs::dio`). A read counts itself before it
reads the size and resolves a block, and stops when the device has
delivered; the gate stops the reads that come after the wait, so none
resolves a block the change is going to free.

Who sleeps holds nothing the other side needs:

1. The read waits for the gate before it takes the lock of its file
   description (`File::io_lock`) and before it touches a tree.
2. The change waits for the count before it takes EXT4_BIG_LOCK: a
   counted read may sleep on that lock (INV-LOCK-15), so nobody waits
   for a read while holding it. `ext4_setattr` takes the gate before
   its flush of the file; `vfs_fallocate` takes it for a punch hole
   before it calls into the filesystem.
3. The gate is held across the big lock section of the change and is
   lifted after the lock is released. A second change of the same inode
   waits for the gate, holding nothing.
4. A direct write needs no count: its whole core runs under
   EXT4_BIG_LOCK, as the change does.

A context that holds a spinlock, or is no task, spins instead of
sleeping (`fs::dio::can_wait`).

### The zone lock and a softirq (2026-12-27, INV-LOCK-17)

The page allocator's zone lock (`mm::zone::Zone::lock`) is taken with
the interrupts of the CPU saved at every one of its five places, as the
reference takes `zone->lock`. The NetRx softirq allocates from the page
allocator (the socket buffer of a datagram, once the kernel heap has no
block for it: `mm::page_block`), and `irq_exit` runs a softirq inline
on a CPU that has had no softirq window for twenty milliseconds,
whatever that CPU holds: a plain lock taken by the interrupted section
and again by the softirq waits for itself, and the lock word names the
waiting CPU (`spinlock stuck ... locked=0x03` on cpu 2, three boots of
the soak of 2026-12-27). The rule for every lock a softirq handler may
take is in the coding standard, section 3, rule 27.

**Document Version**: v1.8
**Last Updated**: 2026-12-27
