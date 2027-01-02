# Rux Coding Standards and Review Checklist

Status: binding. Grown from the project's actual bug history — every
rule below cites the incidents that produced it (commit hashes, doc
links). Maintained long-term: **every merged round that closes a new
bug class appends the class here in the same change** (same rule as the
safety-and-performance ledger). Reviewers walk the checklist per
section before approving; the "Review for" items are the pass/fail
questions.

Sources mined: all 3,358+ deduplicated commit subjects (the round-3
taxonomy sweep in `docs/architecture/safety-and-performance.md` §2.1
and its later rounds), the lane hunt ledgers, the stress-campaign
reports (`docs/test/stress-2026-11-30.md`, K1/K2/F1/F2/F3), the merge
gate policy (AGENTS.md), and the standing user directives.

Legend: each rule names its class; each checklist item is a question a
reviewer answers about the diff. "Reference" = the kernel we track for
external behavior.

---

## 1. Layout and ABI contracts

repr(Rust) reorders fields. Any code that ASSUMES field order (an
offset-0 container cast, a hand-computed byte offset, an asm literal)
is a latent corruption that no test catches until a field addition
flips the layout.

Incidents: F3 — the epoll wake-shard UAF, twice, under fsfuzz:
`offset_of!(EpollWakeNode, list) != 0` despite `list` being written
first; every container_of operated on biased pointers (unlinks wrote
the wrong allocation). The same-day sweep found two more biased casts
in the riscv64/aarch64 `smp_call_function` drains (`node as *mut
CallSingleData` with `list` as the THIRD field — working only by
layout luck; TLB shootdowns ride that path). Full audit recorded in
the ledger "Layout-contract round" (2026-12-02).

Rules:
1. A struct that feeds offset-based container_of (a pointer to its
   embedded link field is cast back to the container) must be
   `#[repr(C)]`, and its offset-0 assumption must be pinned by a
   compile-time `const _: () = assert!(offset_of!(T, field) == 0);`.
2. Everywhere else, container recovery uses computed offsets:
   `(field_ptr as *mut u8).sub(offset_of!(T, field)) as *mut T` —
   this is reorder-safe because `offset_of!` reflects the actual
   layout. The sched core (task_of_rt_list/task_of_node), the tasklet
   drain, and `ListHead::entry` all use this idiom; follow it.
3. UAPI structs (anything whose bytes cross the syscall boundary:
   siginfo, ucontext, shmid_ds, ipc_perm, epol_event, stat...) are
   `#[repr(C)]` with a comment naming the reference header they must
   match, and are populated FIELD BY FIELD from the kernel-internal
   struct — never raw-copied from a repr(Rust) internal type.
4. Structs touched by assembly consume layout only through
   `offset_of!`-derived constants (task_offsets::*, THREAD_*); asm
   never carries literal numeric offsets for Rust-owned structs.
5. `transmute`/`transmute_copy` only through the audited
   `safety_cast` edge (size-asserted, Copy, same-type round trip) or
   for usize/fn-pointer round trips. No struct-to-struct transmutes.
6. A trap entry that parks a register somewhere for the handler body's
   duration resets that place before the handler body runs, because
   the handler may switch context: the next task's first kernel-origin
   trap would read the stale value. riscv64: the entry swaps `tp` into
   `sscratch` and the reference's `handle_exception` stores zero there
   right after saving the context. History: 2026-12-03, 3 of 26
   riscv64 unit-test boots hit the `__schedule` identity BUG — a
   kernel-origin frame was handled with `sscratch` still holding the
   previous task's `tp`, the handler switched context (the irq-exit
   preemption's first call fell through into `schedule()`), the new
   task's next kernel-mode trap exchanged `tp` for the stale value and
   the saved frame fixed the wrong identity for good (2298cc53f,
   d559004c9).
7. The register set a tracer reads is a UAPI layout, not the kernel's
   trap frame. It is built field by field from the frame and the
   task's thread state, sized for the tracer's ABI, and written back
   through a checked copy of the frame's own size. A raw copy of the
   frame is right only where the two layouts agree field for field,
   and its length is never an ABI constant. History: 2026-12-07, `ptrace_read_gregset` copied
   256 bytes (the riscv64 `user_regs_struct`) out of the frame and
   `ptrace_write_gregset` / POKEUSR wrote up to byte 255 back into it
   on every architecture; the x86_64 frame is 168 bytes, so PTRACE_SETREGS,
   SETREGSET and POKEUSR at 216..255 stored up to 88 bytes past the
   frame into the tracee's kernel stack, under the tracer's control
   (2b26b32c6). The tracer's ABI also decides what else the request
   answers: on x86_64 PEEKUSR reads 0 for the rest of `struct user`,
   the debug registers included.
8. An `asm!` block that writes the flags register does not declare
   `preserves_flags`. The compiler may keep the result of a comparison
   in the flags register across an `asm!` block and place the
   conditional jump after it; when the block breaks the promise, the
   jump reads the flags of the block's last instruction. A locked
   instruction writes the flags like the unlocked one. History:
   2026-12-08, the x86_64 preempt count add (`lock add`, 7e95b1451)
   carried the option for two days. In the virtio-input probe the
   compiler emitted `testb $1, is_pointer; lock add; je`; the jump
   depended on the count wrapping to zero, so it was never taken, the
   keyboard was stored as the pointer and the tablet was dropped
   (5aa93fc26). `scripts/asm_flags_gate.py` reads every block that
   carries the option and fails on an instruction that writes EFLAGS or
   NZCV; it runs in `make verify` and in the smoke workflow, and its
   table is the reviewed list: a new instruction goes in by hand.
9. A value that a compatible format stores in parts is read and
   written as one value, in every part. The ext4 inode keeps the owner
   id and the group id in two 16-bit halves each (`i_uid`/`i_gid`, and
   `l_i_uid_high`/`l_i_gid_high` in osd2), as it keeps the block count,
   the size of a regular file and the ACL block number. The in-memory
   form holds the whole value; the conversion between the two forms is
   the only code that knows the halves, and nothing else casts an id to
   a narrower type on its way to or from the disk. Incident
   (2026-12-09, fs/ext4/inode.rs): the owner and the group id were read
   and written as the low half alone, and a new file took the low half
   of its creator's id. The applications of the OH image have ids of
   20000000 and above (the launcher: 100 x 200000 + 10013), so every
   file of theirs reported the owner 21533. The image's own logs named
   both ids (`fileStat.uid:21533, bundleInfo.uid:20010013`), and the
   bytes of the inode on the disk had the high half. The suite had no
   file with such an id. Suite test `ext4 owner ids above 65535`:
   the conversion, two inodes of the image as bytes, chown and create
   on the root filesystem with the inode table slot read back.
10. A constant that names the place of a field in a structure is
    derived from the structure or checked against it by a test that
    reads the structure's own type, on every architecture; and an
    entry that stands for "none" is not a place the structure uses.
    Incident (2026-12-19, `kernel/src/bpf/kprobe.rs`): the table of
    the kprobe context kept the program counter of aarch64 at
    `31 * 8`, the slot of the stack pointer in the trap frame, and a
    static fire handed the builder of the context six (offset,
    value) entries with the unused ones at (0, 0); offset 0 is `x0`
    on aarch64, so every program attached to a static site read 0
    as its first argument. The unit tests of the table repeated the
    offset of x86_64 and one offset for "the other architectures",
    and could see neither. The table is now compared with
    `offset_of!` on `PtRegs` of each architecture, and one fire is
    read back by a program for its pc and two arguments.

Review for:
- [ ] Does any diff add/modify a struct that feeds container_of? If
      yes: repr(C) + offset pin present?
- [ ] Any `as *mut Container` cast from a field pointer in the diff?
      Must be offset_of-computed (or the container pinned repr(C)).
- [ ] Any new UAPI struct or changed UAPI field layout? repr(C) +
      reference-header comment + field-by-field population?
- [ ] Any literal byte offset in comments/asm for a Rust-owned
      struct? Replace with the offset_of-derived const.
- [ ] Any new transmute? Must route through safety_cast with the
      size assert, or be a usize/fn-pointer round trip.
- [ ] Any change to a trap entry or exit: is every register the entry
      parks for the handler reset before the handler can reach the
      scheduler, on every origin (user and kernel)?
- [ ] Any path that copies frame bytes to or from a tracer: is the
      length the frame's size (per architecture) and the layout the
      tracer's ABI's?
- [ ] Any new or changed `asm!` block: when it carries
      `preserves_flags`, does no instruction in it write the flags
      register? Run `python3 scripts/asm_flags_gate.py`.
- [ ] Any code that moves a field of an on-disk or wire-format
      structure that the format splits (ext4 owner and group ids,
      block count, file size): does it go through the one conversion,
      and does a test use a value that needs every part?
- [ ] A constant that names a field's place in a structure: is it
      checked with `offset_of!` on the structure's type on every
      architecture, and is an entry that stands for none distinct
      from every place the structure uses (rule 10)?
- [ ] A table indexed by a kind that is also a list's
      position: is it sized by the kinds, not by the list (the first
      kind of a cgroup control file is 1, so the last is the number of
      files), and does a test write and read the last slot
      (2026-12-23, fs/cgroup.rs: the chmod of the last control file was
      dropped)?

## 2. Memory safety and ownership

The taxonomy (ledger §2.1) holds the full history: 23 corruption rows
live inside explicit unsafe/asm/unsafe-interior, 10 more were safe
code driving a trusted unsafe boundary. Corollary: review effort
concentrates on the unsafe boundary's CONTRACTS, not on general safe
code.

Incidents to internalize: kthread pt_regs zeroing overran 28 KB past
the frame (d047afad); x86 entry left EFLAGS.DF dirty so `rep movsb`
wrote N−1 bytes below destination (e7070224); buddy split left one
block unmarked → double allocation (016b3fa1); exec init early-return
dropped an RAII guard and freed init's live page tables (7350fc30);
`Arc::as_ptr` stored without an owning clone (69f45692); io_uring SQE
index from the shared ring used unchecked (5465735f); ext4
`from_raw_parts` length taken from on-disk desc_size over a 32-byte
struct (8bbb94fd).

Rules:
1. New unsafe goes only into the audited per-subsystem `unsafe.rs`
   files (machine gate: `scripts/gate_unsafe_mainline.py`; 401 files
   carry `#![forbid(unsafe_code)]`). A diff adding unsafe elsewhere
   fails review outright.
2. Every unsafe region is per-statement (E0133 granularity) — a block
   wider than the compiler demands is a review reject.
3. Every raw pointer crossing into unsafe carries its INV contract:
   what pins it, who frees it, under which lock. No bare
   `unsafe { &*ptr }` without the liveness argument in a comment.
4. Arc/raw duality: `as_ptr` without an owning clone is forbidden
   (devfs incident). If a raw pointer outlives the statement, name the
   owner that keeps it alive.
5. Indices/lengths from userspace or from disk are validated against
   the destination before any by-size API (the io_uring SQE and ext4
   desc_size class).
6. RAII guards on early-return paths: every `return`/`?` between
   guard creation and the protected operation must be checked for
   guard semantics (the exec init incident).
7. Refcount transitions: every decrement arm (including <= 0 and
   saturated arms) audited for double-release (the vmscan/page_cache
   double-free family).
8. Task/mm state split: process-wide state lives per-mm, thread state
   per-task. A brk/mm-counter on the wrong side corrupts sibling
   threads (the TRIMQ incident; break must be per-mm).
9. Owner-managed memory shown to user space: a mapping installed by
   physical address over kernel-owned backing (a Device VMA — DRM GEM
   buffers, the framebuffer) is foreign to the PTE walkers
   (`is_foreign_user_frame`: they neither count nor free such frames),
   so the owner must account the mapping itself. The VMA carries
   `vm_ops` plus a private word, `VmaManager` runs one `open` per record
   that comes to exist and one `close` per record that stops existing
   (INV-VMA-5, the `drm_gem_vm_open/close` shape), and the backing is
   released only when that count is zero. Incident: GEM_CLOSE freed a
   kernel-heap block while other processes still had the buffer mapped —
   their writes landed in whatever the allocator reused the block for
   (the wild-write family: ASCII bytes in pointer-bearing statics and
   Task structs; 4 panics in 5 OH boots once the display stack ran).
   The mmap offset of such a mapping is bounded to the object
   (the prime fd added it to the physical base unchecked).
   Two obligations follow. (a) A record derived from an existing one
   keeps `vm_ops` and its private word: cut it with `Vma::slice`, and
   let fork hand the whole record over — `Vma::new` plus setters drops
   the reference, which re-opened the same hole through a partial
   munmap, mprotect, mlock and fork's replay. (b) A record is never cut
   by remove-then-re-add: `VmaManager::replace` opens the pieces before
   the old record closes, so the owner's count cannot read zero between
   the two steps (a close racing that read releases the object under
   the pieces).
10. A PTE walker that installs or pins a frame identifies the leaf by
   its content, never by the address or the VMA type alone.
   `leaf_pte_install` requires the migration marker: compaction's remap
   installed the migrated frame into every unrelated task whose
   anonymous VMA covered the same numeric address, over that task's own
   page. `pin_user_pages` refuses owner-managed frames: a descriptor
   reference does not hold the owner's memory, and the DMA would outlive
   the owner's release (handle closed and unmapped while in flight).
11. Memory is released in the shape it was acquired, by the same
   granularity. A region built from separately allocated frames is
   released frame by frame; a block free is legitimate only over a
   block allocation. Incident: the vmap stack allocator built each task
   stack from order-0 frames (one `alloc_page` per page) and released it
   as one buddy block (`free_pages(first_frame_pa, log2(pages))`). The
   frames physically adjacent to the first one belonged to other owners:
   every stack release handed the buddy 31 live frames (3 at 16 KiB
   stacks), live page tables among them, and leaked the stack's own.
   Three OH boots: `RAW-FREE-OF-LIVE-TABLE`, three CPUs in #DF at once
   with `cr2 == rsp-8` on valid stack addresses (one PTE page of the
   stack arena gone), `SEED-ALLOC-BAD-POP ... refcount=1` then a page
   fault with a reserved bit set. The allocator's `free_pages` inspects
   only the head frame's state, so a block free over foreign frames
   raises nothing on the way in.
12. The task kernel stack is the reference THREAD_SIZE (16 KiB,
   `kernel_stack_size`), and a frame that does not fit is fixed at the
   source — growing the stack is not a fix (user directive 2026-12-04;
   the 80 KiB and 128 KiB values only hid the hogs below). Shapes
   convicted when the 16 KiB stack went in, with the frame before the
   fix:
   - a large structure built by value and then copied to its place
     (`Task::new() -> Self`, 14,848 bytes on the caller's frame):
     initialize at the final address (`Task::init_at`);
   - a large buffer on the stack: a 16 KiB file-read chunk in exec,
     twenty `[u8; PATH_MAX]` path buffers (`sys_mount` alone 9,032
     bytes), 8 KiB argv/envp staging, the 4 KiB buffers of clone3,
     openat2, inotify, keys, coredump and swap: heap-allocate
     (`syscall::file::path_buf()`);
   - batch state arrays (`[IoCompletion; 128]` with its bookkeeping:
     12 KiB in the ext4 read-ahead path; `WriteBatch`'s 32 inline slots
     on the write path; the pinned-pages write window's
     `[IoCompletion; 32]`, 4 KiB of a 5304-byte frame that every ext4
     write carried, 2026-12-16): heap-allocate;
   - a diagnostic function inlined into a hot path: the abort-reason
     dump's `[(u64, u64, usize); 1024]` (24 KiB) sat in `tkill`'s frame
     with the event unarmed: `#[inline(never)]`, and its table on the
     heap;
   - recursion with a large array per level: the epoll nesting check
     took 4 KiB per level over six levels: reserve outside the lock,
     push inside it.
   Measurement is part of the change: `python3
   scripts/gate_stack_frames.py` measures every function's frame from
   the release kernel's disassembly and fails on a function at or above
   1 KiB that is not in `scripts/stack_frames_baseline.txt`, or one
   whose frame grew. The check needs no boot. (Every build profile
   compiles optimized — `[profile.dev]` is opt-level 2, the reference
   builds everything -O2 — so dev frames sit at the release class and
   the same 16 KiB stack fits both; at opt-level 0 the dispatch frame
   alone measured 21 KiB, which is why unoptimized kernel builds are
   not used.)
13. No statement sits behind an unconditional `return`, `continue` or
   `break` in the same block. The compiler drops such a statement
   silently: the `unreachable_code` lint fires only on an expression
   that follows a `!`-typed operand, not on the statements of the block.
   Incident: the 2026-11-27 removal of an `unsafe` block from
   `fs::file::gather_append_user` (the writev(2) gather helper) closed
   the `if !copied_ok` arm one brace too late and left the length
   commit behind that arm's `return false`. The gathered Vec stayed
   empty for nine days: writev(2) on unix datagram and sequenced-packet
   sockets returned 0 and sent nothing, and every hilog record of the
   OH guest was lost (libhilog writes each record as one writev).
   Found by single-stepping one writev in the running guest (three
   iovecs copied at offset 0, the length word never written). The
   helper takes the copy-in as a closure now, so the commit is pinned by
   a kernel-context test (`kernel/src/tests/gather_append.rs`). A
   mechanical brace edit is reviewed as text: read the edited block
   after the edit, not the diff alone.
14. Memory a device may still address is not released on a guess. A wait
15. A shortcut taken in place of the full path proves that the full
   path would have been a no-op, on every copy of the state it writes.
   Name the copies (the word programs read, the cached one, the one on
   disk) and compare the shortcut's condition with each. Precedent
   (2026-12-09, `ext4 setattr`, ATTR_SIZE equal to the live size): the
   shortcut compared the requested size with the live word only, wrote
   the inode-table copy — which lags behind buffered writes that
   extended the file until writeback — back as it was, and stored its
   old size into the inode. The next flush took the pages past it for
   the discards of a truncate. Eight of eight runs lost the tail with
   every call returning 0; each WAL checkpoint of SQLite ends with
   such a truncate. The shortcut now needs all three sizes equal and
   leaves the size word alone (Suite test `ext4 truncate to the current
   size`).
   that gives up, or a request that fails, does not end the device's
   ownership: DMA memory (a request's data buffer, a header/response
   block) is released only against the chain's own completion evidence
   — its response byte, its used-ring entry — never against a ring
   index that merely differs from an expected value. Incident: the
   synchronous virtio-blk drain after a timeout took "used index !=
   expected" for "completed late", which an index still behind satisfies
   too. The header block went back to its pool while the chain named
   it, each retry and each later request rewrote its sector, and the
   stale chains wrote one buffer's content to five blocks of the test
   image (superblock, group descriptors, block bitmap, an inode-table
   block, the root directory); the request's data buffer was freed as
   well when the request failed. Reproduced in one boot by
   `scripts/test/virtio_blk_stall_repro.py` (writes throttled to
   4096 B/s), pinned by `kernel/src/tests/blkdev_request.rs`
   (15df8ae5b, 8c0e0ca21). A late-completion drain applies the same test
   the wait applies; a chain abandoned unfinished keeps its memory.
16. A typed view of a byte buffer (a reference to a packed on-disk
    structure, or to the fields read through it) is formed only after
    the buffer's address is checked against the strictest alignment of
    the types it will be read as. A buffer off that alignment is not a
    node, a header or an entry, and the caller gets the I/O error an
    unreadable buffer gets. Precedent (2026-12-17, `fs/ext4/extent.rs`
    `extent_node_step`): `node_header` formed a `&Ext4ExtentHeader` from
    a byte pointer. The debug build of the unit suite for aarch64 checks
    the alignment of a reference, and its extent tree walk test, which
    hands the walker a buffer shifted by one byte on purpose, stopped
    the whole suite there (`PANIC: misaligned pointer dereference`),
    with three failing tests hidden behind it. x86_64 and riscv64 read
    the same view without a word. Suite test `ext4 extent tree walk`.
17. A table that stands for the liveness of a kind of object has no
    fixed capacity, and a row leaves when its object does. Next to the
    table, say what is refused to the object that finds no row.
    Precedent (2026-12-17, `fs/ext4/mod.rs` `EXT4_INSTANCES`): eight
    rows for the ext4 instances the `sync(2)` resolvers look up. Every
    freshly formatted loop image that is mounted is a new instance and
    rows were never released, so the ninth and every later filesystem of
    a boot were refused by the resolvers, with a warning in the log up
    to 32 times in one chunk of the LTP list. No loss was reproduced;
    the table is a locked vector now. Suite test `ext4 instance
    registry`.

Review for:
- [ ] New unsafe? Right file, per-statement granularity, INV comment
      naming pin/owner/lock?
- [ ] Any pointer stored across statements without a named owner?
- [ ] Any length/count used before validation against the
      destination?
- [ ] All early returns between guard and protected op audited?
- [ ] Any state added to Task that is really per-mm (or vice versa)?
- [ ] Any VMA record rebuilt field by field, or cut by
      remove-then-re-add? Any PTE walker acting on a leaf it did not
      identify?
- [ ] Every refcount decrement arm double-release-audited?
- [ ] Any mapping of owner-managed memory: one reference held per VMA
      record, released only at zero, mmap offset bounded to the object?
- [ ] Every release in the same shape as its acquisition (per frame for
      per-frame allocations; block free only over a block allocation)?
- [ ] Any array or by-value structure of a few hundred bytes or more on
      the stack of a task, interrupt or softirq path? Was
      `scripts/gate_stack_frames.py` run on the release build?
- [ ] After any brace-level edit (a block added, removed or re-indented):
      does any statement of the edited block now follow an
      unconditional return, continue or break?
- [ ] A new shortcut: does its condition cover every copy of the state
      the full path writes, and is the no-op case covered by a test
      next to one where the copies disagree?
- [ ] Any memory a device may still address released after a timeout or
      a failed request? Released only against the chain's own completion
      evidence, with a late-completion drain applying the wait's own
      test?
- [ ] Any cache a caller can fill without bound (one entry per path
      looked up, per name, per connection): where does an entry leave
      while its object stays, and does a test drive the cache past the
      memory budget? The dentry tree kept one entry per looked-up path
      for the life of the boot; on the OH boot it held 113,626 inodes
      and the heap ran out (2026-12-12; since then a dentry nothing
      holds leaves its parent's map, fs/dentry.rs `shrink_unused_dentries`).
- [ ] Any push that runs under a lock: is the room for it found in the
      same critical section as the push? A count kept between a reserve
      outside the lock and the push under it is left behind by a task
      that dies in between (the dentry reclaim list reserved forever on
      an empty list, 2026-12-12).
- [ ] Any structure that grows with the load: does its growth ask for
      one contiguous block? The reclaim list as one doubling array
      asked for 4 MiB with 58 MiB free in blocks of at most 16 KiB
      (2026-12-12); it is chunks of 16 KiB now.
- [ ] A reference formed from a byte buffer: is the buffer's address
      checked against the alignment of the type before the reference
      exists, on every path that forms one, and does a test hand in a
      buffer off the alignment?
- [ ] A new table, cache or registry keyed by its objects: does a row
      leave when its object goes, and what is refused to the object that
      finds no row? Where a row is never released (objects that live for
      the life of the boot), does the table grow?

18. A deferred release hands the object over: the queue that carries it
    has no cap and drops nothing. Incident (2026-12-13 to 19,
    `kernel/src/mm/vmap_stack.rs`): a dead task's stack waited in a
    queue of at most 1024 entries, the oldest entry fell out when the
    queue was full, and with it the stack and its five pages. LTP fork13
    forks and reaps 17,000 times a second; the whole arena (43,691
    stacks, 854 MB) was gone in under three seconds and every later test
    of the list ran with 13 MB of free memory (ftest01, ftest05 and
    ftest07 read chunks of zeros). The reference frees the stack behind
    an RCU grace period (`free_thread_stack`, `thread_stack_delayed_free`,
    `thread_stack_free_rcu`) and counts nothing; the release here has
    the same shape. `kstackleak` is the reproducer: 60,000 forks,
    optionally paced (`ksl_rate=`).
- [ ] Any queue that carries an object to a later free or reuse: can an
      entry be dropped (a cap, a time box)? If the producer can outrun
      the consumer, does the release have the reference's shape
      (rule 18)?
19. A record of a mapping names where a fault reads its pages, and the
    fault paths take it from there. The segment of an exec image is two
    records, as the reference's `elf_map` and `set_brk` are: the pages
    that hold the segment's file data are a file record that keeps the
    file, the rest is an anonymous record. Incident (2026-12-19,
    `kernel/src/process/exec.rs`, `kernel/src/arch/unsafe.rs`): one
    file record covered the whole segment and was read through a
    descriptor number it did not carry, so a page of the program's own
    image dropped by madvise(MADV_DONTNEED) came back as a zero page,
    and the next call into a discarded text page faulted (probe
    `selfdiscard`).
- [ ] Any record typed as file-backed: does the fault find its file
      where the record keeps it, and is every part of a segment that is
      not file data an anonymous record (rule 19)?
20. A file's size is not an allocation's size. The bytes a path reads
    out of a file to serve one call are taken in bounded pieces, each
    fallible, never in one block of the file's size. Incident
    (2026-12-27, `kernel/src/syscall/process.rs`): exec read the whole
    program, and then its interpreter, into one allocation, and a buddy
    block is a power of two, so a program of 538624 bytes needed a
    whole megabyte of the kernel heap. The heap is a fixed region that
    nothing in it moves; two minutes into the 72-hour soak it had
    467 MB free and no block above 256 KB, every exec of the stress
    program failed, the allocation error path killed the task, and the
    shell's own commands failed the same way. The image is a row of
    pieces of at most 32 KB now (`kernel/src/fs/file_image.rs`), as the
    reference reads a file through the page cache.
21. A new source of kernel memory is entered in every screen that
    enumerates where a kernel object may live. Incident (2026-12-27,
    `kernel/src/arch/unsafe.rs`, the R64 screen of the context switch;
    `kernel/src/process/task.rs`): with the blocks from the page
    allocator a kernel stack was no longer always inside the heap
    window; the screen refused its top, the previous `rsp0` stayed, and
    the next entry from user mode ran on another stack (a panic two
    minutes into the first boot on the change). `page_block::holds` is
    the class the screens take beside the heap window, the boot stacks
    and the vmap arena. Before a new source lands, the code is read for
    every comparison of an object's address with the heap's bounds.
- [ ] Any new reader of a file's content for one call: what is the
      largest allocation it makes, and is that bound independent of the
      file's size (rule 20)?
- [ ] A new source of memory for kernel objects: which screens compare
      an object's address with the heap's bounds, and does each know the
      new class (rule 21)?

## 3. Concurrency and lock discipline

`docs/architecture/lock-ordering.md` holds the INV-LOCK-* invariants;
they are binding. History: the 115th allocation-under-lock round (a
Vec push inside an irqsave section took the small_alloc class lock and
300 ms of KVM time per window — every producer of that shard spun
IRQs-off around it); the K2 deadlock (jbd2_journal_stop spun 1M
iterations holding VFS_MUTATION_LOCK waiting for a sibling handle —
45-minute wedge, fixed by replacing the spin with a sleeping drain,
db139c996); the Geekbench MC double-run (a heal retired an open switch
marker and handed the task to a second CPU on the switcher's live
stack).

Rules:
1. Lock acquisition order follows lock-ordering.md; any new nesting is
   documented there in the same commit.
2. The allocator (alloc OR dealloc) never runs inside an irqsave
   section. Pre-allocate before the lock (the 115th discipline); if a
   container may grow, pre-reserve or use an intrusive/freelist shape.
   A kernel thread's section counts the same as an interrupt's: a
   thread that holds a spin lock with interrupts off can reach the
   allocator's synchronous reclaim, which takes locks of its own.
   Incident (2026-12-12, `kernel/src/printk.rs`): the thread that
   flushes the printk ring to `/var/log/kmsg` rendered up to 512
   records into freshly grown vectors while it held the ring's reader
   lock. An allocation entered the slab path's reclaim, the thread took
   the page-cache write lock with interrupts off and never returned
   (`hard lockup - CPU#5`, comm `klogd`, 105 s into a boot of the stock
   OH image; the same lock was reported stuck 35 s earlier). Since
   `2f5fbe347` the reclaim refuses every context that cannot sleep;
   `e6f98e737` moved the rendering out of the lock (a bounded copy per
   record under the lock, the rest outside). The unit test is
   `kernel/src/tests/printk_flush.rs`.
3. A lock held across a wait must use a sleeping wait (bounded,
   with a deadline), never a spin hint loop (the K2 discipline). If
   the holder can't make progress without the waiter releasing, the
   protocol is wrong — restructure, don't timeout.
4. Heuristic "heals" that write scheduler/state on suspicion are
   forbidden (user directive: fix the source; detectors stay as
   assertions, correction paths are deleted). A heal may clear a state
   only when its liveness proof is positive (the R57 positive-death
   pair discipline: the claim CPU's scheduler touch AND its IRQ count
   frozen ≥ 5 s).
5. Single-writer protocols: a field with multiple writers needs its
   serialization named (the resume-hunt dual-slot identity desync —
   arch slot vs sched slot, heal writers updated only one; fixed by
   publishing both slots paired, 96dbf9936).
6. Reset/teardown of shared state holds the SAME lock its writers
   hold; check all writer sites, not just the obvious one.
7. Flag-pair publication: a state bit and its index/owner word move as
   one observable unit where consumers require it (the ownership
   qword's single aligned 8-byte store discipline, R65/R67).
8. A crash-report printer runs under the report lock
   (`debug::oops::die_lock_enter` / `die_lock_exit`, the reference
   `oops_begin` / `oops_end` protocol): one CPU prints at a time, and
   only the owner CPU entering again is the nested case. Whoever takes
   the lock releases it on every exit — early returns and
   budget-exhausted returns included; keep one exit or a scope guard,
   and release before a park (a lock must not die with its owner).
   Incidents: each printer had one global "entered" flag that could not
   tell the owner from another CPU, so a second CPU faulting while a
   report was in flight was parked; and the user-SIGSEGV forensics'
   budget-exhausted return left the lock taken, so the third NULL
   dereference of a boot made the next faulting CPU spin in
   `die_lock_enter` for the rest of the boot (the OH usb_host storm,
   code-review-2512.md G9).
9. A grace period is the reference's protocol (docs/architecture/rcu.md):
   `synchronize_rcu()` returns only after every CPU has passed a
   quiescent state that followed the call, and `call_rcu()` callbacks
   run only after the grace period covering their queueing. No
   "bounded" or "snapshot" grace wait, and no timeout that proceeds to
   free: a CPU that has not reported is an RCU stall to print, never a
   reason to release the memory anyway. Incident: the pre-2026-12-03
   `synchronize_rcu()` compared each CPU's report against a counter
   that only moved after a callback batch, so it returned at once; the
   exit paths freed kernel stacks, `MmStruct`s and task storage on that
   strength and OH boots corrupted memory seconds after the lock
   screen (two `slub_debug=1` kernels died at the same pid-hash walk
   reading a freed task).
10. A CPU state that runs kernel code must be watched by RCU, and a
   state that runs none must be an extended quiescent state
   (`ct_irq_enter`/`ct_irq_exit`, `ct_idle_enter`/`ct_idle_exit`). A
   new place a CPU can idle or park marks itself with them: the kthread
   credits an unwatched CPU with a quiescent state it never took.
   Incidents: the secondaries' boot-complete park (the suite's first
   `synchronize_rcu()` never returned — fixed by marking the park);
   `pid_hash_lookup_pinned()` takes its reference after the read-side
   section ended (still open: the count is taken outside
   `rcu_read_lock()`, which the grace period does not cover).
11. A sleeping lock is never acquired with a raw spinlock or a
   preemption-disabled section held. A contended rwsem parks
   (`restore_irq` + `schedule`), and the woken task may resume on
   another CPU: the spinlock it still holds is then released by a
   non-holder, and everything the irqsave section was keeping out ran
   in the meantime. Take the sleeping lock first and keep the spinlock
   inside it, or drop the spinlock when the sleeping lock already
   serializes the same region. Incident: `sys_brk` took the per-mm
   `brk_lock` (`lock_irqsave`) and then the mm-surgery rwsem and the
   VMA write lock; a contended writer parked inside the section
   (`SCHEDULE-HOLDOUT caller=rwsem.rs`), resumed on another CPU and
   panicked with "spinlock released by non-holder: HOLDER-MIGRATED"
   (OH boot, pid 331). The rwsem was already the whole-call
   serialization the reference's mmap_lock provides, so the spinlock
   was removed.
12. A per-CPU value that is read or written in preemptible context is
    reached in ONE instruction (`%gs:`-relative on x86_64,
    INV-ARCH-SMP-27/28 in arch/unsafe.rs), or the whole access runs
    under `preempt_disable()` / an irqsave section. Reading the CPU
    number and using it as an array index in a later instruction is
    correct only inside such a section: between the two instructions
    an interrupt may schedule the task out and the global run queue
    mostly resumes it on another CPU (67.7% of switch-ins in a traced
    Ubuntu boot), and the index then names the OLD CPU's slot.
    Incident (2026-12-06): `sched::current()` and the preempt count
    had exactly that shape; a task read another CPU's `current` and
    the preempt count, which produced the SCHEDULE-ATOMIC and
    NSLPARK-DEAD-TIMER panics and a sleep state written onto the
    wrong task (0a4edb48d, 62fd124da).

    Second incident (2026-12-23, `kernel/src/syscall/dispatch.rs`): the
    check of the identity at syscall entry read the CPU number and
    passed it to two helpers that each read a row of that CPU. A task
    preempted between the two and resumed on the other CPU read the
    first CPU's row after that CPU had switched to its next task, and
    the check reported a task that ran under its own identity
    (eighteen false lines in eleven runs of LTP dio_sparse).
    `scripts/percpu_gate.py` did not see it: the indexing was inside
    the helpers. The check compares the entry frame with the running
    task's own kernel stack now; the running task comes from the
    one-instruction load of the slot, and the frame moves with the
    task, so no CPU number is carried from one read to the next. The
    rows of a CPU are read in the report alone, under a pin.

    The aggregated interface (INV-PCPU-1, docs/architecture/percpu.md):
    use `crate::percpu::pin()` / `pin_irqsave()` + `CpuPin::elem(&ARR)`
    (the reference's local_lock / get_cpu as a scoped guard), or a
    `percpu::CpuWord` token for the words the whole machine touches
    (one `%gs:` instruction per access on x86_64). `scripts/
    percpu_gate.py` fails when a captured `cpu_id()` indexes a per-CPU
    array outside its allowlist of context-verdict rows; the allowlist
    may only shrink. A pin must not span a context switch (the count
    bracket would split across two CPUs' words — `__schedule` drops
    its pin at the GRQ acquire) and must not be held across a sleep.
13. A spinlock that hardirq context also takes is taken with irqs
    saved at EVERY site — the reference's
    `spin_lock_irqsave(&sighand->siglock)` and
    `spin_lock_irqsave(&timr->it_lock)`. A plain `lock()` holder is
    interrupted on its own CPU by the handler that re-enters the same
    lock and spins on it at IF=0. When a shared structure is introduced,
    name its hardirq users; when one is added, convert every accessor
    with it. The container growth such a conversion exposes allocates
    outside the section (rule 2). Incident (2026-12-06): the per-task
    signal queue was a plain `Spinlock<VecDeque<SigInfo>>` in all ten
    accesses while a high-resolution timer expiring inside the clock
    interrupt (`timer::expire_hres_inline`) delivers its SIGEV_SIGNAL
    there; the stress fleet's timer storm (4 workers arming interval
    timers) wedged 4 of 8 boots with `DEADLOCK: spinlock stuck ...
    locked=0x02`, ra in `SigPending::add`. Fixed by `lock_irqsave()`
    everywhere plus `SigQueue::lock_with_room`, which grows the deque
    before the section. Softirq context counts the same way, and the
    cheaper answer can be to take the lock out of it. Incident
    (2026-12-10): the exit paths woke the waiters of wait4 by walking the
    thread ring under the process tree lock, one wait queue per task; the
    RCU callback that frees a task's storage re-arms the deferred parent
    notification, and the notification finding its per-CPU slot occupied
    was sent at once, from the softirq. A task interrupted while holding
    the lock then saw its own CPU spin on it until reboot
    (`DEADLOCK: ... locked=0x06` on every CPU, the waiter site
    `wake_group_chldexit`, the holder the CPU the word names; the login
    of the Ubuntu desktop once in about six, and 18 s of a crash-and-churn
    stress). The reference keeps one queue for the thread group in the
    signal structure (`signal->wait_chldexit`); with that the wake takes
    no tree lock at all and the stress ran 240 s clean.
14. A function body that an entry point runs under a sleeping lock is
    not called from anywhere else without that lock. The ext4 entry
    bodies (create, mkdir, mknod, symlink, link, unlink, rmdir,
    rename) take ENTRY_MUTEX and reach the allocators, which take
    EXT4_BIG_LOCK again; that is a re-entry only when the caller
    already holds the big lock, which is what the VFS wrappers
    arrange. The reference keeps the same rule one level up: the
    callers of a directory's ->mkdir/->create hold the parent's
    i_rwsem, and nothing calls the filesystem's method directly. When
    a kernel thread has to create a file, it enters through the same
    discipline (lock first, then the body), never the body alone.
    State the precondition at the body, as an assertion the suite can
    trip, and give the kernel-side caller a suite test of its own:
    the other tests exercise the VFS path only and stay green while a
    kernel-side path inverts the order. Incident (2026-12-07): the
    persistent printk log thread (`klogd`) resolved `/var/log/kmsg`
    through `ext4::create_file`, which ran the mkdir body with no
    lock held. With a VFS creator holding EXT4_BIG_LOCK and queued on
    ENTRY_MUTEX the two waited for each other for good, and since that
    creator also held VFS_MUTATION_LOCK, every file creation, deletion
    and rename in the system parked behind them (2 boots out of 2, at
    uptime 33 s and 38 s; the lock snapshot named appspawn pid 340 and
    the log thread pid 303). Fixed by taking EXT4_BIG_LOCK in the
    helper (INV-LOCK-9), an assertion at each entry body, and the
    suite test `kernel create under the big lock`.

15. A cache that stands for an object's identity drops an entry only
    when no holder and no state remain. The inode cache maps (fs, ino)
    to the one VFS inode of that on-disk inode; open files, cached
    dentries and writeback all go through that object, so its cached
    view (size, block map) is the file. The reference keeps the same
    rule: an in-memory inode stays in its hash until its last reference
    is dropped, and one with dirty pages is never put on the inode LRU
    (`__inode_add_lru`). A replacement policy written for a plain cache
    ("on a collision, replace the slot") forks the identity: the next
    lookup builds a second object, and the two copies' views diverge
    with every write through either. State the eviction rule in one
    predicate (`icache_entry_evictable`), use it at every place an
    entry can leave on the cache's own decision (replacement, table
    overflow; a removal by key is the owner's, as at unlink), and
    pressure the cache in a suite test with more arrivals than slots
    while a held entry is in it. Incident (2026-12-08): the inode cache
    had 1024 one-entry buckets and a colliding arrival overwrote the
    bucket whatever the occupant was. On the OH image the inode of an
    open file left the cache while its dentry still held it; writeback
    rebuilt a second VFS inode from the disk inode and wrote the file's
    blocks through that one; the next open by path got the first object
    back, its cached block map had no extent, and the file read as a
    hole. Files written at 2 s of uptime read back as zeros 100 s later;
    in the suite, 1000 written bytes came back as 1000 zeros (the
    inode cache section of lock-ordering.md, INV-ICACHE-IDENTITY).
    The same fork on the insert side, and seen from a writer of the
    kernel (2026-12-24): rule 68 covers the lookup. After it, what
    `ext4_iget` read was still added with a plain add, which leaves the
    cache as it is when the number is there; two lookups that miss the
    same directory entry together leave the second with an inode
    outside the cache, and the walk replaces a same-name child. The log
    thread writes /var/log/kmsg by inode number and refreshes the cached
    inode alone: a directory entry holding the other object showed the
    size of the file's first read for the rest of the boot (1380 bytes
    through nine later writes). The reference's `inode_insert5` fails a
    taken key, and `iget5_locked` keeps the inode that is there. What
    is read goes in through `icache_get_or_insert`, which hands back
    the object that stands. Suite tests `kernel-side write visible by
    path` and `icache` (test 9).
16. A count that guards a resource pool has the scope of that pool, and
    every path that makes the reserved resource real settles the
    reservation. The delayed-allocation reservations of ext4 are counted
    per filesystem: the write-time ENOSPC gate compares them with the
    free space of the same filesystem, as the reference compares
    s_dirtyclusters_counter with s_freeclusters_counter of one
    superblock (`ext4_claim_free_clusters`). A write settles the
    reservations of the range it made real whichever arm allocated the
    blocks (`ext4_da_update_reserve_space` after the allocation, for
    the reserved and the direct case alike). History (2026-12-08,
    fs/ext4/file.rs): the total was one global counter checked against
    every filesystem's free space, and the write core released only on
    the whole-range allocation arm. When the on-disk size already
    covered the write (the inode had reached the disk before its data:
    a chmod, a link count change, a rename) the per-block body
    materialized the blocks and the reservation stood. The count only
    grew: on the OH image a 64 MB scratch disk with 57 MB free and
    `Dirty` 0 kB refused every extending write 98 s after boot, while
    an earlier boot with the same images could still write at 93 s.
    Suite test `ext4 write reservation`.
17. A `poll` operation answers a readiness question and does nothing
    else: it moves no event between queues and wakes no task. A caller
    may hold a spinlock while it asks: in the reference `epoll_wait`
    runs `vfs_poll` on each watched file under `ep->mtx`, and here it
    runs under the epoll instance's `entries` lock with interrupts off.
    A wake raised inside the poll reaches the epoll wake path of the
    same instance, which takes that lock again on the CPU that holds
    it. The work belongs to the path that makes the state ready (the
    interrupt's bottom half, the reader, the writer); the poll asks
    whether it did. The same rule for a producer: an event comes off
    the device under the device lock and reaches the queue whose push
    wakes waiters after that lock is dropped. Incident (2026-12-08):
    the evdev poll operation drained the virtio queues and pushed what
    it found, and the push woke the epoll instances watching the node.
    multimodalinput spun in `epoll_wake_trampoline` with interrupts off
    (hard lockup report), and the input tasklet, scheduled by the next
    report, spun on the device lock that thread still held. Fixed by a
    poll that only reads (`evdev_file_poll`) and by the collect/deliver
    split the tasklet and the reader share (`collect_events`,
    `deliver_events` in drivers/input/mod.rs).
18. A reference of the current task (`sched::current()`) is taken, used
    and dropped before anything runs that may take it again. The
    reference is exclusive, so while it lives the compiler may assume
    that nothing else reaches the task: a write made through it before
    a call that reads the task through a reference of its own can be
    dropped as a store nobody sees, and a read after the call can be
    answered from the value written. Incident (2026-12-09, the suite
    test `ext4 owner ids above 65535`): the test changed the ids of the
    current task and kept the reference across `file_open`; the file
    came out owned by 0 while the test's own read-back showed the ids
    it had written, in two versions of the test. A third version that
    differed by two more reads passed 26 runs. The machine code was not
    read; that the compiler dropped the write is the explanation that
    fits the rule and the three versions. Change a field through a
    reference that is dropped before the next call, and read it back
    through a reference taken afterwards.
19. An interruptible wait looks at the pending signals after every
    sleep, before it sleeps again; the reference's
    `wait_event_interruptible` returns `-ERESTARTSYS` the moment a
    signal is pending. Incident (2026-12-18, `printk.rs`, the blocking
    read of `/dev/kmsg`): the wait was interruptible, the loop went
    straight back to sleep, and LTP kmsg01, which kills a child blocked
    in that read with SIGTERM, was killed by its watchdog at 30 s in
    every scan. LTP kmsg01 is the test.

Review for:
- [ ] New lock nesting documented in lock-ordering.md?
- [ ] Any kernel-side caller of a filesystem body that does not first
      take what the VFS wrapper takes (INV-LOCK-9)? Does a suite test
      drive that caller itself?
- [ ] Can a replacement or removal in a cache that stands for an
      identity drop an entry that another structure still holds, or one
      that carries unwritten state (INV-ICACHE-IDENTITY)? Is there a
      suite test that pressures that cache with more arrivals than slots?
- [ ] A path that builds an object of an identity the cache stands
      for (an in-memory inode for an inode number): does it take the
      cache's object when there is one and insert through
      `icache_get_or_insert` (rule 15)? Does a test write by number
      between two opens by path?
- [ ] Any alloc/dealloc inside an irqsave section?
- [ ] Any spin-while-holding-waiting-for-others? (K2 class)
- [ ] Any new "heal" writing state on suspicion instead of a positive
      liveness proof?
- [ ] Multi-writer state added without naming its serialization?
- [ ] Any two-word state published non-atomically where a consumer
      reads both?
- [ ] Any crash-report printer that can take the report lock and return
      without releasing it (early or budget return, park)?
- [ ] Any grace wait that returns on a timeout or on a snapshot rather
      than on a completed grace period?
- [ ] Any new idle/park loop a CPU can sit in without
      `ct_idle_enter()`/`ct_irq_enter()` accounting?
- [ ] Any RCU lookup that takes a reference to the found object after
      `rcu_read_unlock()`?
- [ ] Any rwsem, mutex or allocation that can park taken while a raw
      spinlock or an irqsave/preempt-disabled section is held?
- [ ] Any inline asm that reads a register whose value changes without
      an input change (a counter, an interrupt mask, a per-task `tp`)
      marked `pure`? `pure` licenses CSE: two reads in one loop fold
      into a constant and every budgeted retry degenerates to an
      infinite spin (incident: the aarch64 unit suite hung at its WARN
      self-test — `dump_stack`'s nested console-lock acquire spun
      forever because the clock re-read was folded away; x86_64 passed
      only because its `rdtsc` asm never carried `pure`). Only truly
      constant per-core registers (`mpidr_el1`, `cntfrq_el0`) keep it.
- [ ] Any per-CPU access in preemptible context that reads the CPU
      number in one instruction and uses it in another, without
      preemption disabled around both? Prefer the interface:
      `percpu::pin()`/`pin_irqsave()` + `CpuPin::elem()`, or a
      `CpuWord` token (INV-PCPU-1). Does `scripts/percpu_gate.py`
      stay clean, and does a new allowlist row carry its context
      verdict?
- [ ] Any lock that an interrupt handler (or something it calls) takes
      while one of its sites acquires it without `lock_irqsave()`? Name
      the hardirq users of every new shared structure. Name the softirq
      users too: an RCU callback, a deferred notification fired inline, a
      timer expiry. Is there a call a softirq reaches that walks a list
      under a task-context lock — and does the reference keep the state
      so that no walk is needed (a queue shared by the thread group)?
- [ ] Any count of reserved or pending resources: does it have the
      scope of the pool it guards (per filesystem, per device), and
      does every path that turns the reservation into the real thing
      settle it (suite test `ext4 write reservation`)?
- [ ] Any new or changed `poll` operation: does it only read state, or
      does it move events or wake a waiter? `sys_epoll_wait` calls it
      with the epoll `entries` lock held and interrupts off, so a wake
      from inside it re-enters that lock on its holder.
- [ ] Any reference of the current task that lives across a call which
      may take the reference itself (a file operation, a wake, a
      permission check)? Take it, use it, drop it.
- [ ] Any eviction or least-recently-used search under a spinlock: is
      its work bounded per call, or does it grow with the number of
      entries the search cannot evict? The inode cache's overflow
      search walked all 1024 buckets with interrupts off on every new
      entry once dentries held every inode (2026-12-12; the cache
      chains its buckets now and putting an inode in is two pointer
      stores).
- [ ] Any lock guard created in the condition of an `if let` or a
      `while let` (`grep -rn --include=*.rs -E '(if|while) let .*\.lock\(\)'
      kernel/src`)? The guard lives to the end of the whole statement,
      the block included, and nothing warns when the block takes the
      same lock again or reaches for a lock that another path takes
      first. Read the value in a plain `let` and branch on the binding.
      Incidents (2026-12-13, `kernel/src/net/unix.rs`): a datagram
      sender whose cached peer had closed and whose name had a new
      listener replaced the cache under the lock the condition still
      held, and spun on its own lock with interrupts off and every later
      user of the socket behind it (hilogd on the stock OH image: 1 boot
      of 100 stayed black); `unix_close` held a socket's registered name
      while it took the name table, which `bind` takes before it writes
      the name. `scripts/test/dgramre_boot.py` is the reproducer.
- [ ] Any operation that replaces, moves or resizes a mapping in more
      than one hold of the address space's writer lock? Between two
      holds another thread of the process runs: it faults into a range
      whose mapping record is gone (SIGSEGV on an address that is
      mapped before and after), or reads a destination that is
      installed before its content is copied (a zero page where data
      stood). The reference holds the writer lock across `do_munmap`
      and the link (`mmap_region`) and across the whole move
      (`mremap_to`, `move_vma`). Incidents (2026-12-13,
      `kernel/src/arch/*/mm/mm_ops.rs`): `mmap` with `MAP_FIXED`, and
      `mremap` with `MREMAP_FIXED`; the C library of the stock OH image
      overlays a slice of its CFI shadow on every library load while
      every thread reads the shadow. `scripts/test/movefix_boot.py` is
      the reproducer.
- [ ] Any page frame released under a deferred flush and taken again
      before that flush? A translation to the frame may still be cached
      on another CPU, and its next reader sees the new owner's data.
      Take the frames first (the move of `mremap`), or flush before
      they can be handed out again.
- [ ] Any interruptible wait: after the sleep, does it return on a
      pending signal before it tests its condition again (rule 19)?

20. A record that other threads of the process can look up is inserted
    finished: every attribute it will ever answer a lookup with is set
    before the insertion, inside the same hold of the lock the lookup
    takes, and never patched on in a second hold. Between two holds
    another thread runs and reads the half-made record. Incident
    (2026-12-18, `kernel/src/syscall/memory.rs`,
    `kernel/src/arch/*/mm/mm_ops.rs`): `sys_mmap` inserted the mapping's
    record with a descriptor of -1, set descriptor, size and offset
    under a second hold and pinned the file under a third; in that
    window a fault of another thread found no file arm (each keys on
    the descriptor number), mapped a writable zero page in place of the
    file's page, and the mapping's stores went there. The reference
    sets `vm_file` and `vm_pgoff` before `vma_link`. LTP mmap1 is the
    test.
- [ ] Any record inserted into a structure another thread walks: are all
      the fields a walker reads set before the insertion, under the
      walker's lock (rule 20)? Any lookup that patches a record right
      after an insert?

21. A write-back writes no block past the file's current end, and
    reads that end under the lock a truncate takes. A size change is
    stored into every copy of the inode's size (the inode table and
    the cached copy) under one lock. Incident (2026-12-16 to 18,
    `kernel/src/fs/ext4/file.rs`, `fs/ext4/mod.rs`): the flush engine
    read the file's size outside EXT4_BIG_LOCK; a truncate that ran
    before the write freed the blocks, and the write core took the page
    for an extension, allocated blocks past the end and grew the file
    (LTP ftest01, ftest05, ftest07: five processes that truncate and
    write files of their own). A truncate that stored its new size into
    the inode table only was undone by the delayed-allocation guard,
    which saw dirty pages beyond the new size and raised the cached
    size back; fstat reported the size before the truncate for good.
    `scripts/test/ftlike_boot.py` is the reproducer.
- [ ] A write-back or an allocation under the big lock: was the file's
      current end read under that lock (rule 21)? Does a test truncate
      from other processes while a flush runs?
22. The dirty bit of a page-cache frame has one holder at a time, and
    a caller that promises bytes on the device waits for the write-backs
    in flight (INV-LOCK-14). Incident (2026-12-16 to 18,
    `kernel/src/fs/page_cache.rs`, `fs/ext4/file.rs`, `syscall/file.rs`,
    `syscall/memory.rs`): a flush left the dirty bit on a frame it had
    collected; the truncate's own flush found the frame pinned by that
    flush, could not clear the bit, and the frame stayed dirty. A write
    into a frame under write-back set no bit: the flush wrote the old
    bytes and the new ones never reached the device. fsync,
    msync(MS_SYNC), sync_file_range, a direct read's pre-flush and
    sync(2) returned while a flush of the same file was in flight. The
    unit tests are `kernel/src/tests/page_cache_writeback.rs`; LTP
    ftest01, ftest05, ftest07 and dio_read are the tests.
- [ ] Any state a flush and its caller both look at (a dirty bit, an
      in-flight count): does one of them own it at each step, and does
      every caller that promises device content wait for the flushes in
      flight (rule 22, INV-LOCK-14)?
23. A walk of a tree that changes under a lock is taken under that
    lock or validated against the writers, and a block's mapping is
    published after the block's content is in place. Incident
    (2026-12-17, `kernel/src/fs/ext4/extent.rs`, `indirect.rs`,
    `file.rs`): direct reads and the probes of indexed directories
    walked the extent tree with no lock while a write-back changed it
    under the big lock (a root copied one word at a time into the
    cached inode, leaf blocks changed in place in their buffers); a
    walk came back with an error and the read ended short, or with a
    block that was not the file's. The write core inserted the new
    extent before it made the block's buffer dirty; a direct read in
    that window found no buffer or a clean one, took the block for
    "bytes on the device", and read what it held before the write. LTP
    dio_read and the `diostale` probe found both; the unit tests are
    `kernel/src/tests/extent_tree_read.rs`. INV-LOCK-15 names the locks
    such a walker may hold.
- [ ] Any tree or index walked without the lock its writers take: is
      the walk validated (`extent::tree_read`), and does the caller
      hold only what INV-LOCK-15 allows (rule 23)?
24. An eviction keeps an entry visible until the write it owes has
    landed. Incident (2026-12-17, `kernel/src/fs/bio.rs`): `evict_one`
    removed a dirty buffer from the hash and then wrote it; a reader
    that looked the block up in that window found no buffer and read
    the device, where the block still held its old content (LTP
    dio_read; the `diostale` probe with four chunks of 32 MiB, a file
    larger than the buffer cache).
25. A lock's release wakes through the wait list itself, under the
    lock the waiters register under: a waiter is on the list with its
    sleep state set before it tries the lock, and the release finds
    it there. There is no step in which the lock is free and nobody
    owes a wake. A protocol where the woken waiter has to spend a
    token after it has left the queue has that step: the hand-made
    `SleepMutex` of R84/R85 released at every nesting level woke the
    first waiter while the owner still held the lock, that waiter's
    token spend failed, and the outer release found an empty queue
    (about 3 boots of 100 of LTP ftest01 and ftest02 asleep for good
    once the 5 s self-wake timer was removed; 2026-12-19,
    `docs/test/2026-12-19-sleep-mutex-handoff.md`). The sleeping mutex
    is the reference's shape (owner word with flags, FIFO list under
    the wait lock); a hand-made lock protocol is taken only with a
    model that carries exactly the kernel's steps (section 9,
    rule 19).
    The reference's hand-off runs only while the owner word still
    names the releasing task: `__mutex_unlock_slowpath` leaves the
    word in place when `MUTEX_FLAG_HANDOFF` is set, and rtmutex
    changes the owner under `wait_lock` without releasing first. The
    first day of the reference shape broke that for the hand-over to
    an RT-class waiter: the unlock released the word and then, under
    the wait lock, made the waiter it had picked the owner. Between
    the two a caller that never queued had taken the free lock; the
    hand-over rewrote its word, and two tasks were inside the ext4
    big lock at once (9 of 20 boots of the OpenHarmony image stopped
    at the release check, 2026-12-23, same report). An extension of a
    reference protocol keeps the timing of the mechanism it extends: a
    pick decides whom an unlock wakes, and the lock changes hands only
    through the hand-off that the waiter itself demands.
26. A reader that holds a file's blocks outside the big lock is counted,
    and a change that frees the inode's blocks waits for the count
    under a gate. A direct read resolves its blocks and reads them from
    the device with no lock; a truncate freed the blocks under the
    request, and the reader was handed the bytes another file had put
    into them (LTP dio_truncate: three of four runs alone on the kernels
    of the rounds before, at offset 0 twice). The reference counts its
    direct requests (i_dio_count), and its truncate waits for them
    (inode_dio_wait). Incident (2026-12-24, `kernel/src/fs/dio.rs`,
    `kernel/src/fs/ext4/mod.rs`, `kernel/src/fs/vfs.rs`): the count is
    taken before the size is read, the wait is taken before the big
    lock (a counted read may sleep on that lock), and the gate of the
    inode stops the reads that come after the wait (INV-LOCK-16).
- [ ] Any publication where a reader takes "absent" for "on the
      device" (a new block's extent before its buffer, an evicted entry
      before its write): are the bytes in place and visible before the
      mapping is published (rules 23 and 24)?
- [ ] A lock with a hand-off or a wake protocol: does every path that
      leaves the lock free leave a waiter on the list, for the release
      itself to wake (rule 25)?
- [ ] A step that writes the owner word (a hand-off, a pick): does it
      run only while the word still names the task that runs it, never
      after the release (rule 25)?
- [ ] A path that uses a file's blocks with no lock: counted on the
      inode before it reads the size, and does every change that frees
      the inode's blocks wait for the count under the gate (rule 26)?
27. A lock that a softirq handler may take is taken with the
    interrupts of the CPU saved in every context. `irq_exit` runs a
    softirq inline on a CPU that has had no softirq window for twenty
    milliseconds, whatever that CPU holds: a plain lock taken there by
    the interrupted section and again by the softirq waits for itself
    forever, and the lock word names the waiting CPU. Incident
    (2026-12-27, `kernel/src/mm/zone.rs`): the zone lock was a plain
    spinlock until the receive path of the network began to allocate
    from the page allocator; three boots of the soak ended in
    `spinlock stuck` on that lock, `locked=0x03` on cpu 2. The
    reference takes `zone->lock` with `spin_lock_irqsave`.
- [ ] A lock taken by a softirq handler, or a new path that makes a
      softirq take one: is it taken with the interrupts saved in every
      context (rule 27)?
28. A waiter that needs a partner is counted before it waits. A blocking
    open of a FIFO waited for the other end and counted its own end after it:
    a reader waited for a writer and the writer for the reader, neither was
    counted, and both slept for good (LTP pipeio, killed at the time limit of
    the runner in every scan; 2026-12-27, `kernel/src/fs/fifo.rs`). The
    reference's `fifo_open` raises its own counters, wakes the partners, and
    only then waits (`wait_for_partner`) on a counter of the other end, which
    moves when a partner opens even if it closes again at once. Two sides that
    each wait for the other publish themselves first, and the wait watches
    what the partner's arrival changes.
- [ ] Two waiters that wait for each other's end of something (an open,
      a connection, a rendezvous): is each counted or published before it
      waits, and does the wait watch the counter that the partner's arrival
      moves (rule 28)?

## 4. Scheduler and task lifecycle

There is no rescue machinery. Since 2026-12-03 the wake path, the
pick screen, `__schedule`'s entry, the idle loop and the exit path
check each invariant where it is used and BUG on failure, like the
reference; no scan re-links a task, rewrites a slot or releases an
ownership mark. The rules below keep the history of the machinery that
used to do so.
History: K1-b (the phantom-relink sweep linked tasks whose owner may
still be mid-switch toward them and relinked on first sighting with no
aging — two harts resumed one task and tore the first instance's live
frames; fixed a241436ea/52ea1469b); the wake-path twin (no PF_EXITING
screen — a mid-exit task got healed-and-linked and resumed on a stack
the deferred-free path had already handed back; fixed 34539e4e2); the
R87P write-up (the qword clear "handed the task to a second CPU on the
switcher's live stack").

Rules:
1. A task may be linked/picked only when its previous execution
   context is provably parked: not slot-named, not SWITCHING_OUT
   marked, ownership qword clear. (History: the rescue paths that
   used to re-link on a shape seen on two consecutive sweeps with a
   frozen exec clock are removed; a RUNNING task on no queue and no
   CPU is a BUG at the wake path.)
2. try_to_wake_up discipline: an exiting task that is not sleeping
   (RUNNING mid-exit, ZOMBIE, DEAD) is never woken — the reference's
   `ttwu_state_match` returns 0. A sleeping task with PF_EXITING takes
   the normal wake path: exit paths that sleep (the reference's
   `exit_aio`) must be woken by their completion. History: the blanket
   refusal wedged init's exit cascade (round 17 of the OH launch hunt).
3. Ownership qword updates use the single aligned 8-byte store helpers
   (publish_pick_ownership / release_pick_ownership / the switch asm
   store); half-writes of the pair are forbidden.
4. Exit paths free their kernel stacks on a guaranteed schedule or
   route the Task to a reaper that owns it (the K1 orphan-adoption
   fix); a Task whose stack may already be freed must be unreachable
   by every pick path. (History: the relink stack screen; the relink
   paths are removed.)
5. One task on one hart at all times: the affirm CAS (R56) is the last
   word — any path that can resume a task whose pick was already
   affirmed is a design bug, not a race to gate.
6. Task-sized values never live on a kernel stack by value, and task
   creation never runs on an undersized stack. The idle tasks run on
   their own kernel stacks (the reference's `fork_idle` /
   `initial_stack = idle->thread.sp`); constructors place the value
   into the slot and write the deltas through the placed reference
   (`dup_task_struct` shape — no by-value temporaries of the 15 KB
   `Task`); `kernel_thread_create` carries the `might_sleep` check.
   History: 2026-12-02, the idle-jump family — a lazy kthread spawn
   reached from the periodic task dump in idle context built a `Task`
   with two by-value temporaries (32 KB of frame in the DEBUG profile)
   on a 64 KB idle boot stack, 37 KB deep already; the overflow zeroed
   the neighbouring cpu's idle frames and that cpu ret'd to 0 on its
   next switch to idle (8 boots, hbpwatch convicted the memcpy).
7. Only a voluntary `schedule()` deactivates the caller; a preemption
   entry (`cond_resched()`, the IRQ-exit preemption path) goes through
   `schedule_preempt()` and never deactivates the interrupted task,
   whatever state it carries — the reference's
   `if (!(sched_mode & SM_MASK_PREEMPT) && prev_state)`. A waiter writes
   its sleeping state and queues its wait entry (`prepare_to_wait`)
   BEFORE it evaluates its condition, and it must stay runnable across
   that stretch: the condition may already be true with no wake coming
   (the setter found the task running, or the task set it itself), and
   an interrupt held off by the wait queue's irqsave section is
   delivered exactly at that section's restore. History: 2026-12-06,
   the heap exhaustion — `rcu_gp_cleanup()` sets RCU_GP_FLAG_INIT and
   loops straight into the wait; one tick landing at that restore
   parked the grace-period kthread for good (its saved context showed
   the interrupt taken between `prepare_to_wait` and the condition
   check), no grace period started again, and every exiting task leaked
   its 14,848-byte Task until ALLOCTHROW panicked the boot.
8. exec installs the new mm with ONE irq-off section for both the mm
   slot and the page-table root — `Task::swap_address_space` followed
   by `exec_switch_address_space` — and releases the old mm's last
   reference only after it: the reference's `exec_mmap()` (`tsk->mm` and
   `activate_mm()` together, `mmput(old)` afterwards). `context_switch`
   loads the root from `task->mm`, so with interrupts on between the
   two steps a preemption on the way back re-loads the OLD root and the
   task finishes exec on the old tables; releasing the old mm before
   the root switch frees frames the CPU is still translating through.
   History (2026-12-06, the stress fleet's exec storm): the root was
   switched first and the slot swapped later, an `Arc::new` in between;
   3 children exec'ing /bin/true died at `_start` with cr2=0 in 3950
   execs of one boot (the entry address decoded through the parent's
    image), and 0 in 908,159 execs across 7 fixed boots.
9. A sleeper is refused its park only when its wake timer left the
    wheel without a fire. The sweep takes a due entry out under the
    timer lock and wakes the sleeper after releasing it, so a fired
    timer is for a moment neither pending nor delivered:
    `timer::wake_timer_state` tells `Fired` from `Gone` (the sweep
    publishes the fired id in the critical section that removes the
    entry), and `__schedule` panics on `Gone` only. Incident
    (2026-12-07): the check read "no longer in the wheel" as "wake
    lost" and panicked three boots on a wake that was on its way
    (`NSLPARK-DEAD-TIMER`: a 20 µs nanosleep loop, and two service
    starts of 2026-12-06). A wake refused while its target is still
    sleeping panics where it happens (`W2-ENQ-REFUSED-SLEEPING`).
10. A task in terminal state prints with preemption off. Once the
    terminal state is stored the task is not run again after a switch
    out, so whatever it holds at that moment is never released.
    Incident (2026-12-18, `sched/sched.rs`
    `schedule_dead_never_returns`): a preemption inside one of the
    loop's diagnostic prints left this CPU's printk re-entrancy guard
    and the console emit lock taken, and two of 15 short boots of the
    Tier 1 image lost the kernel console for the rest of the boot. The
    four prints run with preemption off.
11. The time a task is charged is one tick per timer interrupt, and a
    quantity defined over a thread group is read from the group. A
    dispatch that runs late carries the jiffies it missed; charging
    them all to the interrupted task moves its time in steps of two
    jiffies and more (LTP getrusage04 failed in 6 of 7 scans,
    2026-12-19). The reference's `account_process_tick` charges
    `TICK_NSEC` per interrupt and its `thread_group_cputime_adjusted`
    sums the ring; RUSAGE_SELF, `times()` and the leader's `stat` entry
    read the calling task alone here. `Task::thread_group_ticks` walks
    the ring from the leader, where the members that left deposited
    their time.
12. A wake that found no idle CPU is decided by the comparison of the
    wakee with the tasks it may displace, never by how long the wakee
    waited. A gate on the measured wait holds back a wakee that ran
    recently, and the wakee then runs only when its incumbent reaches a
    scheduling point in its favor: two tasks that wake each other on
    one CPU do not get there. Incident (2026-12-19, divergence D-14,
    closed): the gate was one wakeup granularity of measured wait; a
    parent pinned on one CPU with the child that signals it handled 40
    signals a second and 73,766 with the comparison alone (probe
    `sigrate`), and LTP starvation was killed by its time limit on
    every run. A change to the wakeup decision is measured on a pinned
    sender and receiver pair, on LTP starvation, and on the context
    switch and pipe rows of pbench.
13. A request that makes a task stop for its caller returns when the task
   has stopped. `PTRACE_ATTACH` of a task that was already stopped queued a
   stop and returned at once; the task left its stop and stopped for the
   tracer in its own time, and the next request of the tracer found nothing
   stopped and answered ESRCH (LTP ptrace08 and ptrace10, 2026-12-27,
   `kernel/src/process/ptrace.rs`). The reference sets `JOBCTL_TRAP_STOP` and
   `JOBCTL_TRAPPING`, wakes the task, and returns from `wait_on_bit` once the
   task is traced. A request on the task is taken by its signal path whatever
   the mask holds, `ptrace_stop` clears it once the task is stopped and wakes
   the tracer's queue, and the attach sleeps there; a continue, a fatal
   signal, the tracer's death or a resume request withdraws it.
14. A standard signal carries no siginfo: `pending.add` sets a bit. A stop
   that took the bit away only when `peek_info` found a payload left the
   SIGSTOP of an attach pending, and after the detach the task went back to
   its group stop instead of running on (LTP ptrace08, 2026-12-27,
   `kernel/src/signal.rs`). Consume with `remove` on every path; `peek_info`
   only supplies the payload.

Review for:
- [ ] Any path that re-links a task, rewrites a current slot or
      releases an ownership mark on suspicion instead of BUGging?
- [ ] Any check that concludes "lost" from the absence of a pending
      object: are the removal and its delivery one step, and if not,
      where is the in-flight case told apart?
- [ ] Any wake that re-links or resumes a RUNNING task with PF_EXITING
      set, or that refuses a sleeping one?
- [ ] Any half-write of the ownership qword?
- [ ] Any new deferred-free whose sweep trigger is not guaranteed?
- [ ] Any second-resume path that bypasses the affirm CAS?
- [ ] Any lazy kthread spawn reachable from atomic/idle context? Any struct of a kilobyte or more passed or returned by value on a kernel stack?
- [ ] Any preemption point that calls the voluntary `schedule()` (it would deactivate a task that wrote a sleeping state but has not evaluated its condition yet)? A new wait site re-checks its condition after `prepare_to_wait` and re-prepares on every loop.
- [ ] Any mm install whose slot swap and root switch are not inside one
      irq-off section, or whose old mm is dropped before the root
      switch?
- [ ] Any print, or other taker of a guard, in a task whose state is
      already terminal: taken with preemption off (rule 10)?
- [ ] Any timer or accounting change: one tick per interrupt on the
      task, and a group quantity read from the ring (rule 11)?
- [ ] Any wakeup path that declines to poke a CPU on a condition the
      wakee cannot influence: measured on a pinned sender and receiver
      pair, on LTP starvation, and on the context switch and pipe rows
      (rule 12)?
- [ ] A request after which the caller goes on at once with another
      request on the same task: does the first return only when the task is in
      the state the second needs (rule 13)?
- [ ] A pending signal that a path consumes: is the bit removed whatever
      `peek_info` answers (rule 14)?

## 5. Syscall and ABI conformance

Core principle: 100% POSIX / reference-ABI compatible. Every new
feature is implemented against the reference source FIRST (user
directive), and structural mappings (per-rq → GRQ etc.) are recorded
in design-divergences.md.

Incidents: ppoll validated sigsetsize unconditionally and broke
glibc's poll() forwarding ppoll(..., NULL, 0) — the GNOME black screen;
the signal send path dropped the SIG_DFL sig_kernel_ignore set
(SIGCHLD/SIGURG/SIGWINCH) and command substitution got empty results
on EINTR; tracefs/debugfs alias mounts split one inode set and live
child reads intermittently returned empty/ENOENT; setpgid EPERM on a
session leader (K4, semantics to match the reference exactly); a
nanosecond count multiplied by the tick rate saturated in 64 bits and
every POSIX timer fired at once after half an hour of uptime; an `O_PATH`
open of a device node without a driver answered ENXIO, and every service
with `ProtectKernelLogs=yes` died in its mount namespace.

Rules:
1. Implement against the reference implementation, function by
   function; a structural divergence (GRQ, compact stacks) is recorded
   in design-divergences.md with its three-gate justification.
2. Errno semantics match the reference exactly — including which
   errno a partial failure returns (the W3 lesson: a protocol-table
   exhaustion must be EMFILE, not EIO).
3. Optional-length/optional-pointer arguments (sigsetsize-class) are
   validated only when non-null; check the reference's condition.
4. The input-validation boundary sits at the syscall entry: fds are
   type-checked before their private data is typed (sys_epoll_ctl's
   EPOLL_OPS identity check is the pattern), pointers pass access_ok
   with the exact size.
5. Alias mounts (tracefs/debugfs-class) share one inode set; a mount
   that aliases another's tree must not create a second identity.
6. A blocking stream write never returns a partial count for lack of
   buffer room: the reference's `unix_stream_sendmsg()` queues whole
   skbs (sized by the send buffer) and blocks for room —
   `unix_wait_for_peer`, then retry — until the whole request is
   queued. A partial count is the NON-BLOCKING sender's answer only
   (`EAGAIN` when nothing was queued), so a "truncate to the remaining
   room" gate belongs on the non-blocking path alone. Incident
   (2026-12-06): `unix_send`'s enqueue gate cut the payload to the
   receiving queue's remaining room for blocking senders too; the
   stress fleet's socket-pair storm reported `short write n=1072` for
   a 4 KB `write(2)` in 8 of 8 boots, and the tail of a split request
   reached the reader as a record of its own.
7. A node-only stub device reports no poll readiness unless its read
   has something to return. `/dev/null` may be always readable because
   nothing polls it for data; a stub that users poll (the OH `/dev/bbox`
   event device) must carry its reference driver's empty-queue mask
   (`hievent_poll` returns 0), or every level-triggered poller spins on
   read-EOF. Check what the image does with the node before reusing
   `NULLDEV_OPS` for it.
8. State written onto a peer socket is written for the socket kinds
   the reference writes it for, and its errno is the sender's kind. The
   reference's close and shutdown reach the peer's EOF / POLLHUP only
   for SOCK_STREAM and SOCK_SEQPACKET; a datagram peer keeps waiting
   (recv EAGAIN, poll 0), and a datagram send toward a gone peer is
   ECONNREFUSED (EPIPE for a stream sender). Check the reference's
   callers before porting a helper: `unix_dgram_disconnected` runs from
   connect() to another peer and from the dead-peer send, not from
   release. Incident (2026-12-07): one unconditional `peer.eof_m =
   true` made every closed datagram peer an eternal POLLIN with read
   returning 0.
9. A synchronous fault signal carries the siginfo the reference's
   `force_sig_fault` gives that trap, and a traced task gets the
   signal-delivery stop before any disposition runs. `si_code` is
   part of the ABI a tracer reads with PTRACE_GETSIGINFO: on x86_64 a
   trap-flag step is `TRAP_TRACE` with `si_addr = rip` (`send_sigtrap`),
   an int3 is `SI_KERNEL`, and a tracer classifies the stop by it.
   The trap path queues the signal and returns to userspace; it does
   not run the default action itself for a traced task (`force_sig_fault`
   only queues, and `get_signal` reaches `ptrace_signal` first). History
   (2026-12-07): the step stop carried `SI_KERNEL`, so gdb 15 took it
   for a software breakpoint, rewound the pc by one and resumed the
   tracee one byte inside the instruction that had just run; and a
   faulting traced task was exited by its own trap path, so `run` under
   gdb ended with no stop to examine (450846156, ba30e996a).
10. A nanosecond count is converted to timer ticks through
    `timer::ns_to_ticks` (or `ns_to_ticks_ceil`) and a tick count to
    nanoseconds through `timer::ticks_to_ns`, never by a 64-bit
    multiply. The nominal clock runs at `TIMER_CLOCK_FREQ_HZ`
    (10 MHz), so `nanos × TIMER_CLOCK_FREQ_HZ` saturates in 64-bit
    arithmetic once `nanos` passes `u64::MAX / TIMER_CLOCK_FREQ_HZ` —
    1844.674 s — and a saturating multiply turns that into a fixed
    deadline 1844.674 s after boot rather than an error. The same holds
    for `ticks × 1_000_000_000`: a clock read that way stands still
    from 1844.674 s of uptime on. A kernel that has been up a few
    minutes cannot reach the point, so neither can the suite: the
    conversion is a pure function and gets a unit test with a value past
    the saturation point (`tests/time_units.rs`). Incidents
    (2026-12-07): `timer_settime` and `nanosleep` computed their
    deadlines that way, so on a system up longer than half an hour every
    relative POSIX timer fired the moment it was armed (`timeout 5
    sleep 1` exited 124 after one millisecond) and an absolute target
    beyond that point was pulled back to it; and the lockup detectors'
    `now_ns()` multiplied ticks by 1e9 the same way, so every elapsed
    window they measured read zero from there on.
11. A NUL-terminated string is read from user space the way the
    common path reader does it: range-check the POINTER, then let
    `strncpy_from_user` read up to the string's end. The reference's
    `strncpy_from_user` stops at the first NUL and reports EFAULT only
    for a byte it could not read. A pre-check of the maximum length
    (`access_ok(ptr, PATH_MAX)`) demands that whole span below the end
    of user space, and a program's argument strings sit inside it (the
    stack ends at the top of user memory). History (2026-11-17,
    syscall/file.rs): every syscall that took a path as an argument
    answered EFAULT (`mkdir /xx`: "Bad address"). History
    (2026-12-08, `read_inotify_path` in syscall/misc.rs, which kept a
    pre-check of its own): `inotify_add_watch` answered EFAULT for any
    path passed as an argument, so `inotifyd - /dev/input:c` on the OH
    image failed with "Bad address", and so did a watch added with a
    path from argv by the guest probe. A string reader outside the
    common one needs a guest test that passes the string as an
    argument (`inotify_timeline --selftest`).
12. A relative symlink target is resolved against the directory that
    holds the link, the way user space does it: `realpath(3)` calls
    `readlink(2)` on every prefix and pops `..` off the path it has
    built so far. Count the `..` from the link's own directory, never
    from the link. The kernel's walk is no check for this: it answers
    `..` at the filesystem root by staying there, so a target with one
    `..` too many passes every stat(2) through the link and fails only
    for a program that resolves the path itself. History
    (2026-12-08, fs/sysfs.rs): `/sys/devices/virtual` was the link
    `../../class` (two levels up from `/sys/devices` is the root
    directory) and `/sys/dev/char/{5:1,4:0}` had three `..`; the input
    devices of the OH image sat behind the first, so `realpath(3)` of
    `/sys/dev/char/13:64` and of `<syspath>/uevent` answered ENOENT,
    the image's input service got no udev device for an event node and
    never opened one, while `lstat(2)` of the same paths succeeded from
    the console. The suite test `sysfs links` follows every link of the
    sysfs tree that way; a link outside sysfs needs the same check for
    its own tree.
13. An input device's property bitmap is one value shown three ways:
    `EVIOCGPROP`, the `PROP=` line of the device's uevent and the
    `properties` attribute all read the device's own bits. A
    direct-input device (a touchscreen) carries INPUT_PROP_DIRECT; a
    pointer carries none. Consumers classify by it: the input_id rules
    of udev, and the copy of them in the libudev shim of the OH image,
    tag a device as a touchscreen only when the bit is set, and
    libinput picks the interface from those tags. History
    (2026-12-08, drivers/input/evdev.rs): the touchscreen had no
    property at all (`PROP=0`, `EVIOCGPROP` zero), so the shim tagged
    it as a mouse; a device with no tag at all is "not tagged as
    supported input device" for libinput and its node is closed again
    right after the open. The suite test `evdev property bitmap` pins
    the three views for the three devices.
    The bit number is part of the contract, and it is taken from the
    reference's header: INPUT_PROP_POINTER is bit 0, INPUT_PROP_DIRECT
    is bit 1 (the reference's `input-event-codes.h`). History (same
    day): the constant was `1 << 0`, so the touchscreen declared itself
    an indirect pointer device; the shim tagged it as a mouse (with
    BTN_LEFT declared) or as nothing, and no touch event reached the
    input service. The test had pinned the wrong bitmap string (`1`);
    it now compares the exact value (`2`).
14. An ioctl request whose number carries an index accepts every
    index the ABI defines, decoded with the reference's mask test and
    not with a hand-written range: `EVIOCGABS(abs)` is
    `(_IOC_NR(cmd) & ~ABS_MAX) == _IOC_NR(EVIOCGABS(0))` under the
    read direction (drivers/input/evdev.c). A capability bitmap and
    the requests that describe its bits must agree: a library queries
    every bit a device declares and treats the first failure as a
    broken device (`libevdev_set_fd` reads `EVIOCGABS` for each ABS
    bit and gives the device up on an error). History (2026-12-08,
    drivers/input/evdev.rs): the dispatch took axes 0..7 only. The
    touchscreen declares ABS_MT_POSITION_X and ABS_MT_POSITION_Y
    (0x35 and 0x36), so their requests answered ENOTTY and the input
    service of the OH image closed the touchscreen's event node again
    right after the open, while the pointer (ABS_X and ABS_Y only)
    stayed open. The arm's own code had the two axes mapped; the range
    in front of it had never been widened. Suite test `evdev absinfo
    request`.
15. An `O_PATH` descriptor names a path and opens nothing: no step of
    the open path consults the inode's driver, its filesystem's open
    callback or a lease for it. The reference returns from
    `do_dentry_open` for `O_PATH` first (fs/open.c). This tree keeps its
    `O_PATH` return after the permission check, so a check placed above
    that return carries the guard `flags & O_PATH == 0` itself.
    Incident (2026-12-08, fs/vfs.rs): the check "a device node without a
    driver answers ENXIO" sat above it unguarded, and an `O_PATH` open of
    such a node failed too. The service manager binds its inaccessible
    node (a character device 0:0) over a path and opens that path
    `O_PATH` again to make the bind read-only, so every service with
    `ProtectKernelLogs=yes` died with 226/NAMESPACE on `/dev/kmsg`
    (systemd-timedated, fwupd on Ubuntu 24.04). A probe that bound
    `/dev/kmsg` onto a regular file of its own reproduced nothing: a
    failure inside a program's setup is reproduced with the program's
    own sequence, read from its source.
16. A request that hands a value to the caller writes it through the
    caller's pointer and answers 0 or an errno; the result is never the
    value itself. The caller's libc reads a system-call result in
    -4095..-1 as -errno, so a value that is a small negative number
    comes back as an error. `PTRACE_PEEKTEXT`, `PTRACE_PEEKDATA` and
    `PTRACE_PEEKUSER` are `put_user(word, data)` in the reference
    (`generic_ptrace_peekdata` in ptrace.c, the x86 `ptrace_peekusr`):
    0, or EFAULT for a buffer that cannot be written. History
    (2026-12-08, process/ptrace.rs): the three requests answered with the
    word, so a word of -1 came back as EPERM and -2 as ENOENT, and a
    debugger's memory read stopped at the first such word of a traced
    stack (gdb read 54 of the 427 words under the stack pointer of the
    greeter's gnome-shell on Ubuntu 24.04). Suite test `ptrace: a peek
    request returns 0 and stores the word`.
17. A file that a program can map `MAP_SHARED` has one set of pages
    behind every mapping and behind read(2). An anonymous memory file is
    a file of the kernel's internal tmpfs instance (the reference's
    `shmem_file_setup`, mm/shmem.c), not a buffer of its own: the fault
    paths map the page-cache frame of a tmpfs file into each shared
    mapping, and a second storage for a kind of file sits outside that
    path, where every mapping is a private copy. libffi maps its closure
    memory twice from one memfd, writable and executable, and compares
    the bytes the two mappings show. History (2026-12-08, fs/memfd.rs):
    the content lived in the inode's buffer; the comparison failed, libffi
    called abort(), and every user of a foreign-function closure died, the
    greeter's gnome-shell of Ubuntu 24.04 first. The seals of a shmem
    file are checked where the reference checks them (ftruncate, fchmod,
    write, fallocate, mmap, F_ADD_SEALS), with its errno: EPERM is
    `Errno::OperationNotPermitted`; `Errno::PermissionDenied` is EACCES.
    Suite test `memfd: an unlinked file of the internal tmpfs instance`.
18. A receive of zero bytes is a receive. The reference's datagram
    receive has no total-length special case: it waits for a record (or
    answers EAGAIN), consumes the record unless `MSG_PEEK` is set, and
    answers the record's whole length under `MSG_TRUNC`
    (`__unix_dgram_recvmsg` in af_unix.c: `err = (flags & MSG_TRUNC) ?
    skb->len - skip : size`). FIONREAD answers by the socket kind
    (`unix_inq_len`: the first record of a datagram socket, the bytes
    queued on a stream or seqpacket socket, EINVAL on a listening one).
    An accepted connection carries its listener's `SO_PASSCRED`
    (`unix_sock_inherit_flags`), and a message's credentials are those of
    its sender at send time, also for a message that was queued before
    the accept. systemd sizes its buffers with exactly these requests
    (`next_datagram_size_fd`: `recv(fd, NULL, 0, MSG_PEEK|MSG_TRUNC)`,
    then FIONREAD when that answers 0) and reads 0 as "the peer is gone".
    History (2026-12-09, syscall/network.rs, syscall/io.rs, net/unix.rs):
    all three answers were missing on AF_UNIX. The size probe answered 0
    without looking at the queue, FIONREAD answered 0 for every unix
    socket, and the first message of a connection had no credentials when
    only the listener had `SO_PASSCRED`. systemd-udevd dropped every
    udevadm control message for it: log level, reload and ping had no
    effect. Suite test `unix: the size of the next message, and the
    credentials of an accepted connection`.
19. An input node's event stream follows the protocol its capability
    bits declare, and it declares what it sends. A node with
    ABS_MT_POSITION_X/Y and no ABS_MT_SLOT speaks protocol A of the
    multi-touch protocol: the events of one contact, SYN_MT_REPORT, and
    SYN_REPORT at the end of the frame. A reader that converts protocol
    A to slots (mtdev, which libinput uses for a device without
    ABS_MT_SLOT) counts a contact only at the SYN_MT_REPORT that closes
    it; a frame without the marker carries no contact and no touch
    begins. A node with ABS_MT_SLOT speaks protocol B (slot, tracking
    id). A touchscreen has no hover: a contact exists from the frame
    that presses BTN_TOUCH to the frame that releases it, and a frame
    with the button up carries none. The reader begins a touch for
    every contact it counts, so a marker sent in a frame with no button
    begins a touch that nothing ends. A node derived from another
    carries what that one reports: a contact needs a position, and a
    pointer that reports none (a relative mouse) opens none. A
    touchscreen declares BTN_TOUCH and no mouse button: the
    input_id rules read a mouse button before they reach "touchscreen",
    and a mouse tag makes the input service count the node as a pointer
    device. Incident (2026-12-08, drivers/input/evdev.rs): with the
    property bit right, the input service still logged no touch event
    for the touchscreen node; `input:evdev_read` (tracefs, enabled in
    the guest) showed the frames it read, and they ended each frame
    with SYN_REPORT alone. The reader's own source decides what a
    frame must contain: mtdev's `process_typeA` was read before the
    change, and the frames it needs are the ones sent now. Incident
    (2026-12-09, drivers/input/evdev.rs): the marker was put into every
    frame of the node, the frames of pointer moves with no button among
    them; on the OH image three such moves logged touch motion and
    touch frame events in the input service (eventType 502 and 504).
    The node now sends the marker only in a frame that carries a
    contact. Incident (2026-12-09, drivers/input/evdev.rs): the node
    takes the position of a contact from the pointer, and with a
    relative mouse as the pointer there is none; the button opened a
    contact at (0, 0) beside every click. The input service of the OH
    image took one click for two sources: the lock screen no longer
    unlocked, and clicks stopped reaching the launcher. The button of a
    pointer that reported no position is not a contact. Suite test
    `evdev touchscreen frames`.
20. A socket that a protocol addresses by a number answers to a number
    of its own. The reference's netlink port id table holds one entry
    per live socket: a socket bound with nl_pid 0 is given the calling
    process's pid, or, when another socket holds that, the first free
    negative value (`netlink_autobind` in af_netlink.c) — at bind, and
    at the first send of a socket nobody has bound. A message carries
    its origin with it — the sender's port id, the destination group,
    the sender's credentials (`NETLINK_CB`) — and a receive reports
    exactly that, whatever socket receives it. History (2026-12-09,
    net/netlink.rs): a socket whose creating pid was taken stayed out of
    the table and kept the pid as its port id, and every message of an
    event socket reported the kernel in group 1. systemd-udevd creates
    and binds one monitor socket per worker in the daemon process and
    hands an idle worker its device by a unicast to the port id
    getsockname reports: every hand-off reached the first worker, the
    daemon killed the worker it had chosen at the event timeout, and the
    greeter session ended. A registration that is skipped when taken
    leaves the second socket with the first one's address. Suite test
    `netlink: every socket answers to a port id of its own`.
21. A namespace's settings are reached through files, and the rules of
    who may write them are part of the interface. A user namespace's uid
    and gid maps and its setgroups switch are /proc/[pid]/uid_map,
    gid_map and setgroups (user_namespaces(7); user_namespace.c): a map
    is written once, from the namespace itself or from its parent; a
    task may map one id to itself; anything else needs CAP_SETUID or
    CAP_SETGID over the parent, held by the writing task and by the task
    that opened the file; the parent's uid 0 also needs CAP_SETFCAP;
    "deny" to setgroups cannot be undone and cannot come after the gid
    map. The service manager sets `PrivateUsers=yes` up through exactly
    these writes (it denies setgroups, then writes the child's gid map
    and uid map from the parent) and read the missing files as a
    namespace that cannot be set up: every service with the option
    failed with 217/USER (2026-12-09, process/idmap.rs, fs/procfs).
    Suite test `proc: the uid and gid maps of a user namespace`.
22. A task's files belong to it. proc_pid_make_inode gives a task's
    directory and files in /proc the task's effective uid and gid while
    the task is dumpable, and root otherwise; that is what lets a task
    write the files that are writable by their owner. Here every one of
    them was root's (2026-12-09, fs/procfs).
23. The capability sets an exec gives the new program are the
    reference's formulas, not the sets of the caller kept. For a file
    without file capabilities and without the setuid and setgid bits,
    `cap_bprm_creds_from_file` (security/commoncap.c) gives pP' = pA',
    adds the bounding set and the inheritable set to pP' when the new
    effective or real id is 0 and SECBIT_NOROOT is off, gives pE' = pA'
    (pP' when the new effective id is 0), keeps pA' = pA and pI' = pI,
    and clears SECBIT_KEEP_CAPS while its lock stays. Without file
    capabilities the file's permitted and inheritable sets are both
    empty, so an inheritable set alone grants nothing. The service
    manager of the OH image starts each service with the keep-caps bit
    set, switches the child to the id of the service, puts the declared
    capabilities into the inheritable, the permitted, the effective and
    the ambient set, and execs. The exec here kept the permitted set of
    the caller and cleared the ambient set, so a service without
    declared capabilities kept the full permitted set of root
    (distributeddata, uid 3012: CapPrm 000001ffffffffff) and
    `capset(effective = permitted)` returned 0 (2026-12-09,
    syscall/process.rs, process/task.rs). Suite test `capability sets
    after an exec`.
24. A file of /proc reports the task, with the rows of the reference in
    the order of the reference. `task_state`, `task_mem`, `task_sig` and
    `task_seccomp` (fs/proc/array.c and fs/proc/task_mmu.c) print what
    the task is: the umask of its file system table, its supplementary
    groups, the pid of its tracer, its seccomp mode. A row whose value
    does not come from the task is a defect even where the value looks
    right. A row the reference prints and the file lacks is a defect of
    the same kind: a program that reads the file takes a missing row for
    a task without the property. Incident (2026-12-09, fs/procfs/pid.rs):
    the Groups row was empty for every task, and during the search for a
    refused open of the OH image the supplementary groups of a service
    were taken for lost; they were set and getgroups(2) reported them.
    The rows for the umask, the groups, the tracer, the seccomp mode and
    the ambient set now come from the task, and the rows the reference
    prints and the file lacked are in (suite test `proc: the status file
    reports the values of the task`; the key order pin holds the rows of
    the reference). FDSize, SigQ, VmData, VmStk, VmExe, VmLib are still
    fixed values.
25. An attribute of the interface is acted on, not only stored. The
26. What a program reads through a file is that file's own state. The
27. A request that passes its checks does what it names. A driver that
    validates an ioctl and returns 0 without driving the device looks
    like a working one until someone looks at the hardware:
    MODE_SETCRTC accepted a mode and returned 0 without a scanout
    (2026-12-09, drivers/drm), the X server ran on a display that never
    left the firmware's last line, and no error reached any log. Where
    the reference sends a command to the device on the request's path,
    send it; where it cannot be sent, answer the error the reference
    answers. A request the driver does not implement answers ENOTTY —
    and a caller that needs it fails silently, so list the requests the
    image's programs get ENOTTY for.
    reference's evdev keeps one event ring per open file description
    (`struct evdev_client`): every reader of a node is passed every
    event, a read returns whole packets out of the calling file's ring,
    and a ring that overflows queues SYN_DROPPED. Here a node had one
    ring and a read took one event out of it (2026-12-09,
    drivers/input/evdev.rs): with two readers the first took every
    event. On Ubuntu 24.04 systemd-logind, which reads every device
    that carries the power keys, took each key event of the display
    manager's X server, and the login screen ignored the keyboard. The
    node also kept a four-slot table for the epoll notification, so a
    fifth reader was never woken. Before adding a reader to a node,
    ask which other daemons open it.
    Suite test `evdev client queues`.
    two access lists of POSIX live in `system.posix_acl_access` and
    `system.posix_acl_default`, and the kernel does with them what
    fs/posix_acl.c does: the owner of the inode or CAP_FOWNER writes
    them and nobody else (EPERM); a default list goes on a directory
    alone; the flags of setxattr play no part in them; a list is
    checked (`posix_acl_valid`); the bits of the mode follow it
    (`posix_acl_equiv_mode`); a task that is not the owner is judged by
    it before the bits of the group (`acl_permission_check`); chmod
    keeps it in step (`posix_acl_chmod`); an inode made in the
    directory takes the default list (`posix_acl_create`). Here the
    lists were stored and never read, and only the root user and
    CAP_FOWNER could write them. The database of an OH service is
    handed to the other services with them, so 261 SetAcl calls failed
    in one boot and the services the database belonged to were refused
    (2026-12-09, fs/posix_acl.rs, fs/xattr.rs, fs/permission.rs). The
    same rule found the attributes of ext4 unread: an inode of the disk
    has them in the inode and in its attribute block, and getxattr
    answered from an empty map. Suite tests `fs: the access control
    lists of POSIX` and `fs: the access control lists of POSIX in the
    VFS`.

28. The initial stack of an exec is a published ABI that loaders walk
    arithmetically, not a bag of bytes: the strings are packed with no
    padding (argv lowest, the environment above, the executable's file
    name highest, ending 8 bytes below the top of the mapping), the
    vector sits exactly at the entry sp plus the words of the count, the
    two pointer lists and their terminators, the random bytes above the
    vector and the platform string above those, and AT_PHDR names the
    program header table inside the mapped image for static executables
    too. Every item is checked against the reference's
    `create_elf_tables` (fs/binfmt_elf.c) and against a loader's own
    reader (glibc's dl-sysdep.c steps argv, envp to its terminator and
    reads the words after it). History (2026-12-10, process/exec.rs):
    padded and counted-down placements made every dynamically linked
    program of the Ubuntu desktop answer "missing program name" (the
    loader kept its default AT_ENTRY of itself), made avahi-daemon clear
    memory through the top of the stack, and a zero AT_PHDR made the
    static /bin/sh of the riscv64 minimal system fault in musl's
    __init_tls. Suite test `the initial stack of an executable`, plus a
    boot of a dynamically linked program and a static one.

29. A number a program writes to a control file is read the way the
    reference reads it, and what it names is resolved the way the
    reference resolves it. `cgroup.procs` and `cgroup.kill` are read
    with `kstrtoint(strstrip(buf), 0)`: base 0 ("0x10" is 16, "010" is
    8), EINVAL for what is not a number, ERANGE past an int; and a pid
    of 0 names the task that writes (`cgroup_procs_write_start`).
    Here the number was parsed as plain decimal and "0" was looked up
    in the pid hash, where the idle tasks sit: a test's write of 0 to
    `cgroup.procs` made an idle task a member of the cgroup, `rmdir`
    answered EBUSY for good, and three tests of the LTP list ended in
    a stack overflow (2026-12-13, fs/cgroup.rs, sched/cgroup.rs).
    `cgroup.kill` was a file that answered EINVAL for every write.
    Before a value is looked up in a table, ask what the reference
    makes of it. Suite tests, group `cgroup membership`: `a
    cgroup.procs write of 0 names the calling task, an unknown pid is
    ESRCH`, `cgroup.kill takes 1 and refuses other values with
    ERANGE/EINVAL`, `cgroup control-file number parsing matches
    kstrtoint(text, 0)`.

30. A permission check on a write to an open file runs with the
    credentials the reference names for it, which are not always the
    writer's. A migration through `cgroup.procs` is judged in
    `cgroup_procs_write_permission` with `file->f_cred`: the task that
    opened the file must be allowed to write the `cgroup.procs` of the
    common ancestor of the task's cgroup and of the destination. A
    privileged task must not migrate through a file a lesser task
    opened. Here the write was not checked at all: any task that could
    write the file moved any pid into any cgroup (2026-12-13,
    fs/cgroup.rs). When a check follows the reference, look up whose
    credentials it uses before taking the current task's. Suite
    tests, group `cgroup.procs write permission`.

31. A syscall that drives page faults in a loop answers with the
    result of the first fault that fails and stops on a pending fatal
    signal, the way `__get_user_pages` does (`fatal_signal_pending` is
    EINTR, `faultin_page` gives the errno, `cond_resched()` once per
    page). Here the populate pass of `mlock` called the fault for
    every page and dropped what came back: with the last page gone it
    faulted the same address through the reclaim slow path for as long
    as the caller lived, the OOM killer was never consulted, and LTP
    `oom01` hung in its mlock stage until the harness killed it
    (2026-12-13, syscall/memory.rs). The fault type per mapping is the
    one `populate_vma_page_range` picks: write for a writable private
    mapping, read for a readable one. Suite tests, group `sys_mlock
    populate`.

32. A copy of a page table copies every entry that carries state, the
    ones that are not present included. A swapped-out page is an entry
    that is not present: it names the slot that holds the page. The
    child of a fork gets that entry and a reference on the slot
    (`copy_nonpresent_pte`: `swap_duplicate`, then the entry; a slot
    without a reference makes the fork fail). Here the copy skipped
    every entry that was not present, on three architectures, and a
    child got a zero page where the parent had data in swap: 512 of
    512 pages lost in a reproducer, and an empty environment for every
    test the scan runner started after a memory pressure test had
    swapped its heap out (2026-12-13, arch/x86_64/mm/mm_ops.rs,
    arch/aarch64/mm/mm_ops.rs, arch/unsafe.rs). A slot takes one
    reference per entry that names it, as `swap_map` does: from the
    swap-out for each entry it replaced, from the fork, released by the
    last. When a walk meets an entry it does not handle, look up what
    the reference does with that entry before going on. Suite test,
    group `swap slot references`.

33. A walk that builds a structure step by step and can stop part-way
    releases what it built, or hands it to the one caller that can. The
    fork's page-table copy returned on every failure after the child's
    root was allocated (a page-table page that could not be had, a
    stale swap entry) and left the part of the tree it had built: the
    references and the map counts it had taken on the parent's pages,
    the page-cache pins, the slot references and the page-table pages.
    A fork that failed for want of memory under memory pressure made
    the pressure worse, by 130 frames per fork in the test (2026-12-14,
    arch/x86_64/mm/mm_ops.rs, arch/aarch64/mm/mm_ops.rs,
    arch/unsafe.rs, mm/mm_struct.rs `release_partial_fork_tree`). The
    release runs where no lock is held that it needs: the teardown
    takes PTE sections of its own and may schedule, and on two
    architectures the copy runs under the parent's PTE section. Suite
    test, group `fork copy failure`.

34. Storage that stands for a hole starts zeroed, where it is
    allocated, and an allocation flag is honored by the allocator that
    defines it. `__GFP_ZERO` was declared, named in the allocation
    trace event, and read by no allocation (the reference's
    `prep_new_page` zeroes the block). A `FileBuffer` took its
    page-backed chunk without zeroing, so the part of a chunk nobody
    had written, a hole of the file, read back the previous owner's
    bytes of the block (2026-12-14, mm/page_alloc.rs, fs/buffer.rs).
    The unit test that covers it passed by luck of what the freed
    block held; a test that frees frames just before it made it fail
    on x86_64 and on every riscv64 run. Suite tests, groups `__GFP_ZERO`
    and `file_buffer`.

35. A change that has a copy per architecture is exercised on each
    architecture by a suite test. The inheritance of rule 32 went on
    riscv64 into the loop over the level above the leaf table, where a
    swap entry never sits; x86_64 and aarch64 had it in the leaf loop.
    The reproducer ran on x86_64 only, and the suite test of that
    round covered the slot table alone. The copy test of 2026-12-14
    found it (`failed=false`: on riscv64 the fork went through a
    stale entry). Write the test before the second copy, and run the
    suite on every architecture the change has a copy for.

36. A mapping that has a backing object merges only where its offset
    continues the neighbour's extent, for every type that has a backing
    object; two attachments of one shared memory segment are two
    records. And a detach removes the records of its own attachment,
    as `ksys_shmdt` walks them (a whole attachment, or the fragments
    an mprotect or a munmap left), not the record that contains the
    address. Here shared memory was let off the offset test (a rule of
    2026-09-23), two adjacent attachments became one record, and the
    first `shmdt` of the pair removed the other thread's attachment
    too: LTP `shm_test`, a thread dead with SIGSEGV one page before
    the end of its segment, and `shmt08` (2026-12-13, mm/vma.rs
    `can_merge`, ipc/sysv_shm.rs `shmdt_pieces`). An attach that names
    no address chooses the address and inserts the record under one
    write hold, as `do_shmat` holds `mmap_write_lock` across
    `get_unmapped_area` and `mmap_region`; chosen under a read hold
    and inserted later, two threads got the same gap and the second
    attach failed with ENOMEM. Suite test, group `shm attach pair`.
37. A read that can wait has the two ways out that the reference's
    `kmsg_read` and `syslog_print` have: a description opened without
    blocking (`O_NONBLOCK`) gets EAGAIN when there is nothing to read,
    and a pending signal ends the wait, with the restart sentinel (the
    signal path restarts the read, or reports EINTR). A loop that sleeps
    and looks again looks at what the sleep ended on; a sleep that
    returns because a signal is pending is not an interval that is
    over. Here the read of /proc/kmsg ignored the flag and went on
    waiting past a pending signal: the reader spun in the kernel, no
    signal reached it, and the boot it ran in stopped (LTP `proc01`,
    every scan until r26; 2026-12-14, kernel/src/printk.rs
    `proc_kmsg_read`, `kmsg_poll_sleep`). Suite test, group `kmsg read`.

38. The node counts of the binder protocol follow the reference's
    functions and nothing else, and one blocking read of its command
    stream delivers one transaction. A node's count of a kind moves
    only when a reference's own count goes 0 to 1
    (`binder_inc_ref_for_node`); a weak reference never raises the
    strong count; a reference whose last count goes is removed and
    lowers the node's weak side (`binder_cleanup_ref_olocked`,
    `binder_dec_node_nilocked`); whoever gives up a buffer releases the
    references of the objects it carried (`binder_free_buf`, the
    refless branch of the read's `BINDER_WORK_NODE`), and a closing
    process does the same for every reference it holds, one by one
    (`binder_deferred_release`). And `binder_thread_read` ends with the
    transaction it copied: the IPC library of the stock OH image runs
    the commands left in its input buffer before it waits for a reply,
    so a second transaction out of the same read ran inside the first
    handler's next synchronous call, on that thread (the telephony
    state registry read-locked twice and write-locked once: three
    threads waiting for good, 37 boots of 40 on the logo). Here every
    acquire raised the node, a weak reference counted as a strong one,
    the two DONE commands lowered the node without reporting it, no
    node reached zero, and a read went on draining after an oneway
    transaction (2026-12-15, ipc/binder.rs). `scripts/test/binderrefs_boot.py`
    and `scripts/test/binderoneread_boot.py` are the reproducers.

39. An entry that stands for an object leaves its table with the
    object, and a lookup by address compares the object's identity
    before the entry is used. A binder node whose owner was told of
    nothing and that no handle, local count or oneway transaction
    holds leaves the owner's table when its last reference goes (the
    last branch of `binder_dec_node_nilocked`, the refless arm of the
    read's `BINDER_WORK_NODE`); an object is translated through the
    node at its address only when its cookie is the node's
    (`binder_translate_binder`). Here the node stayed until its owner
    exited and was matched by address alone, so the next object a
    service allocated at that address was called with the destroyed
    object's cookie and refused, and the stock OH image stayed on its
    logo (2026-12-16, ipc/binder.rs).
    `scripts/test/bindernodereuse_boot.py` is the reproducer.

40. A loop that decides not to do a piece the fast way still moves
    past the piece in that iteration: it does it another way, or the
    loop ends. The reference's direct I/O loop (`__iomap_dio_rw`:
    `while ((ret = iomap_iter(&iomi, ops)) > 0) iomi.processed =
    iomap_dio_iter(&iomi, dio);`) moves its position on by what each
    round did, and a range that cannot go direct is handed back
    (`-ENOTBLK`, then the caller's buffered path) instead of being
    tried again at the same offset. Here a direct write run left with
    length zero (its first block was in the buffer cache) passed the
    pinned-pages arm's "run served" test, and the block loop restarted
    at the same block forever, the task holding the ext4 big lock
    (2026-12-16, fs/ext4/file.rs `ext4_write_at_core_src`).
    `scripts/test/dioverify_boot.py` with 64 KiB buffers and 8 threads
    is the reproducer.

41. A scan that cuts a range before its first element with a property
    starts at the first element. The reference keeps direct I/O and the
    page cache coherent by invalidating the range (`__iomap_dio_rw`:
    `kiocb_invalidate_pages` before the transfer,
    `kiocb_invalidate_post_direct_write` after a direct write); here
    the direct run is cut before the first cached block instead, and
    the cut examined the second block on, and the first only when the
    run was one block long. A run whose first block was cached went to
    the device whole under a buffer that could be dirty, and the
    buffer's later write-back put old bytes over the new ones
    (2026-12-16, fs/ext4/file.rs, the split in `ext4_dio_read_batched`
    and in `ext4_file_write_src`). The same reproducer, with 55 to 59
    of 80 iterations wrong before.

42. Nothing is written into a reserved range before the reservation
    is certain, a reservation that is not used is undone, and two
    ranges on a ring overlap when the head of one lies inside the
    other. In the reference's split ring (`virtqueue_add_split`) a chain
    that does not fit is `-ENOSPC` with what it took given back, the
    descriptors are filled before the avail ring entry is written, and
    they return to the free list when the device is done
    (`detach_buf_split` from `virtqueue_get_buf_ctx_split`); the block
    layer holds the request until completions free the queue
    (`virtblk_fail_to_queue`: `-ENOSPC` is `BLK_STS_DEV_RESOURCE`).
    Here the synchronous read, write and flush chains filled their
    descriptors before the window check, a refused reservation kept
    its numbers, and the overlap test compared each head with the
    wrong chain's length; the device took a chain whose head was
    another chain's data descriptor and stopped ("virtio-blk missing
    headers"), and the tasks waiting on the queue never returned
    (2026-12-16, drivers/virtio/mod.rs `chain_windows_overlap_len`
    and `pci_submit_data_async_sg`, virtio_pci.rs the three
    `*_block_once`). `scripts/test/dioverify_boot.py` with 8 MiB
    buffers and 4 threads is the reproducer.

43. A record that names a wake timer ends with the timer. In the
    reference a sleeper's timer is not looked at again once it is
    cancelled: `do_nanosleep` cancels its timer when the sleep ends,
    by signal or by expiry, and only then reads the remaining time and
    copies it out; `hrtimer_wakeup` clears `task` when the timer fires.
    Here the scheduler's park check reads the task's timed-sleep record
    on every sleep, and the interrupted
    nanosleep cancelled its timer and then copied the remaining time
    with the record still naming the deleted timer; the copy faulted on
    a cold page and slept, the check found the timer gone, and the
    kernel panicked (`NSLPARK-DEAD-TIMER`, one boot of 150 on the stock
    OH image; 2026-12-16, syscall/time.rs `nanosleep_impl`).
    `scripts/test/nspin_boot.py` is the reproducer.

44. A request that cannot go out for lack of room is not an error. In
    the reference's split ring a chain that does not fit is `-ENOSPC`
    (`virtqueue_add_split`), the block driver turns that into
    `BLK_STS_DEV_RESOURCE` (`virtblk_fail_to_queue`) and the block
    layer queues the request again when completions made room. Here a
    submission refused by the descriptor budget, the in-flight guard
    or an ordinal slot was tried three or five times at once, inside
    the flight time of one large chain, and answered `-EIO`; one such
    refusal of a journal write aborted the journal and the file system
    answered `EROFS` for the rest of the boot (2026-12-16,
    drivers/virtio/mod.rs `pci_submit_data_async_sg`). A task that may
    sleep waits for the next completion and tries again; interrupt
    context and lock holders fail as before.
    `scripts/test/diopress_boot.py` is the reproducer.

45. A transfer reports its error before it counts bytes, and a count
    of zero is never the end of the file when the device refused the
    request. The reference's direct I/O sets its result from the error
    first (`iomap_dio_complete`: `ret = dio->error`, then the byte
    count). Here the batched direct read answered 0 when its first
    block failed, and a read of one page in the middle of a file
    returned 0, which every reader takes for the end of the file
    (2026-12-16, fs/ext4/file.rs `ext4_dio_read_batched`).

46. A count of what a batched transfer served is the truth only once
    nothing of the batch still waits to be served. The reference's
    direct I/O advances its position by what each iteration did, in
    order (`__iomap_dio_rw`: `iomi.processed = iomap_dio_iter(...)`,
    `dio->size += iomi.processed`). Here a piece served outside the
    chains (a partial block, a cached block, a hole) added its bytes
    while earlier runs were only recorded, and the drain then set the
    count to the end of what it served: a read of 64 blocks returned 54
    with every page delivered (2026-12-16, fs/ext4/file.rs
    `ext4_dio_read_batched`). The window is drained before such a piece
    is served, and a run is resolved again after a drain.
    `scripts/test/diopress_boot.py --matrix` is the reproducer.

47. A wait for the I/O of a cached object runs without the lock its
    lookup took. The reference's `__wait_on_buffer` holds no lock; the
    buffer is referenced by the lookup and the wait follows. Here
    `bread_async` waited for another caller's in-flight buffer with the
    bucket lock held, and a sleep under a raw lock is the scheduler's
    `SCHEDULE-BRACKET-LEAK` panic (2026-12-16, fs/bio.rs). Found by
    reading; no run has reached the branch.

48. A fixed-size name field is copied up to its NUL and padded with
    zeros, and it is printed up to its NUL. The reference's
    `__set_task_comm` is `strscpy_pad`, and `/proc/<pid>/comm` and
    `PR_GET_NAME` show the name alone. Here `set_comm` wrote one NUL
    and left the rest of the 16 bytes, and `prctl(PR_SET_NAME)` handed
    it the whole buffer although `strncpy_from_user` returns the name
    without its NUL, so bytes of the caller's memory after the name
    became part of `comm` (2026-12-16, process/task.rs `set_comm`,
    syscall/process.rs).

49. An option of a multiplexed call is taken by the number the
    reference's header gives it, and an option that only reads changes
    nothing. The reference's `PR_SET_TIMERSLACK` is 29 and
    `PR_GET_TIMERSLACK` is 30; `PR_GET_TIMERSLACK` returns the slack
    and never looks at the second argument, and `PR_SET_TIMERSLACK`
    leaves a realtime task alone and takes 0 as "back to the default"
    (`kernel/sys.c`). Here the two arms were swapped on 2026-12-04 by a
    commit that did not open the header, so a reader of the slack
    stored the unused second argument of its call as the slack; LTP's
    timer test framework reads the slack at setup, stored 2^47-1
    nanoseconds, and its 1 ms sleeps were rounded up to 140737 s
    (2026-12-17, syscall/process.rs `sys_prctl`). LTP nanosleep01,
    clock_nanosleep02, prctl08 and prctl09 are the tests; prctl08 and
    prctl09 read the slack back after each option.

50. An operation that takes an object away reports that to whoever
    asked to be told about the object, at the moment the object goes.
    The reference's teardown path of the object is the list of those
    reports; for an unmount it is `fsnotify_unmount_inodes`: `IN_UNMOUNT`
    and then `IN_IGNORED` for every watch, and the watch is gone.
    Precedent (2026-12-17, `fs/vfs.rs` `vfs_umount`, `fs/inotify.rs`
    `notify_unmount`): the unmount detached the mount and said nothing.
    LTP inotify03, which reads the events of the unmount with a blocking
    `read`, was killed by its watchdog at 30 s in every scan. The
    reports are made when the last mount of the filesystem instance has
    left the mount table.
51. An operation that the reference emulates by a sequence of steps
    answers as its last step answers, against the state that step sees.
    Precedent (2026-12-17, `ipc/sysv_shm.rs` `remap_file_pages`):
    `remap_file_pages()` on a System V shared memory mapping is
    emulated by unmapping the range and mapping the file back. The
    unmap destroys a removed segment when it takes the last attachment,
    and the map back then fails with `EIDRM`. Here the call asked the
    slot's `deleted` flag, which the removal of an attached segment
    never sets: it returned 0 for as long as the mapping lived, and LTP
    shmctl05, which repeats the call until it fails, was killed by its
    watchdog in every scan. LTP shmctl05 and the suite test `ipc shm
    remap file pages` are the tests.
52. A record interface's edge inputs follow the reference's rules for
    them, each one read in the reference's source: where a new reader
    starts, what a reader whose record was overwritten gets, a buffer
    too small for a record, and every seek. Incident (2026-12-18,
    `printk.rs`, `/dev/kmsg`): a new reader started at record 0, an
    overwritten reader was moved on without `EPIPE`, a short buffer got
    the head of the record instead of `EINVAL`, and `lseek` took an
    offset; LTP kmsg01 failed three of its checks on them. LTP kmsg01
    is the test.

- [ ] Any record interface (a log, a ring of records): where a new
      reader starts, an overwritten record, a short buffer and every
      seek decided as the reference's source decides them (rule 52)?
- [ ] Reference implementation consulted (diff cites the function)?
- [ ] A lookup of an object through a table keyed by its address:
      does it compare the object's identity, and does the entry leave
      the table with the object (rules 38 and 39)?
- [ ] A name of an attribute that the reference acts on (a list of
      POSIX, a security label, a capability of a file): is it acted on
      here, is the rule for who may write it the reference's, and does a
      test set it and read the effect back?
- [ ] Reference implementation consulted (diff cites the function)?
- [ ] Any row of a /proc file added or changed: is its value read from
      the task, and does a test change the task and read the row back?
      Is every row of the reference's file either printed or named where
      it is not?
- [ ] Any change to the capability sets across an exec, a setuid, a
      setgid or a capset: are the new sets the reference's formulas
      (`cap_bprm_creds_from_file`, `cap_emulate_setxuid`, `cap_capset`),
      and does a test start from a caller that carries capabilities and
      ends as a non-root id?
- [ ] Any ABI constant added or changed: is its number copied from the
      reference's uapi header, with the header named at the definition,
      rather than recalled?
- [ ] Any new or changed input node: does its event stream follow the
      protocol its capability bits declare (protocol A ends a contact
      with SYN_MT_REPORT)? Does a contact exist only between the press
      and the release, with no marker in a frame with the button up?
      Does a node derived from another stay silent for what its source
      does not report?
      Does it declare only the buttons and axes it sends?
- [ ] Errno values match the reference for each failure arm?
- [ ] Optional args validated conditionally, mirroring the reference?
- [ ] Every fd→private-data downcast guarded by an ops/type check?
- [ ] Any new mount/tree sharing that could split inode identity?
- [ ] Any blocking I/O path that returns a partial count for an
      internal reason (buffer room, a segment limit) instead of
      waiting? Compare with the reference's blocking path.
- [ ] Any stub device registered on a shared ops table: does its poll
      mask match what its readers wait for?
- [ ] Any state written onto a peer socket at close/shutdown: does the
      reference do it for this socket kind?
- [ ] Any new trap-path signal: is its siginfo the reference's for that
      trap (class, address), and does a traced task stop for its tracer
      before the default action?
- [ ] Any multiplication of a time value by the tick rate or by 1e9:
      does it go through `ns_to_ticks` (128-bit product), and does a
      unit test cover a value past the 64-bit saturation point?
- [ ] A user string read outside the common path reader: is only the
      pointer range-checked, and does a guest test pass the string as an
      argument?
- [ ] Any new symlink: does its target stay inside the filesystem when
      `..` is popped from the link's directory (suite test `sysfs links`
      walks the sysfs tree)? A stat(2) through the link proves nothing.
- [ ] Any new input device: does it carry the properties the
      reference's driver sets for that device class (suite test
      `evdev property bitmap`), and do the ioctl, the uevent line and
      the attribute agree?
- [ ] Any ioctl of an indexed family (a bitmap, an absinfo, a keycode):
      does its decode accept the whole index range of the reference
      (suite test `evdev absinfo request` for EVIOCGABS), and does
      every bit a device declares answer its request?
- [ ] Any check added to the open path above the `O_PATH` return: does it
      carry `flags & O_PATH == 0`, and does `tests/opath_device.rs` (or a
      case added to it) cover the kind of inode it rejects?
- [ ] Any request that returns a value through the caller's pointer (a
      peek, a register set, a siginfo): is the result 0 or -errno and
      never the value itself, and does a guest test read a word in
      -4095..-1 (suite test `ptrace: a peek request returns 0 and stores
      the word`)?
- [ ] Any file a program can map `MAP_SHARED` (a new kind of anonymous
      file, a new filesystem): does the fault path find one frame per
      page for every mapping, and does a guest probe map the file twice
      and pass bytes from one mapping to the other (suite test `memfd: an
      unlinked file of the internal tmpfs instance`)?
- [ ] Any receive or byte-count entry that has a "nothing to copy"
      shortcut (a zero-length buffer, an empty iovec, FIONREAD): does it
      answer what the reference answers for the queue — wait or EAGAIN on
      empty, consume the record without MSG_PEEK, the record's whole
      length under MSG_TRUNC — and does a suite test put a record behind
      it (suite test `unix: the size of the next message`)?
- [ ] Any connection a listener accepts: do the socket options the
      reference's accepted connection inherits (`SO_PASSCRED`,
      `SO_PASSPIDFD`, `SO_PASSSEC`) reach it, and does a suite test send
      the first message before the accept?
- [ ] Any table that maps an address (a port id, a port, a key) to an
      object: when the first choice is taken, does the object get an
      address of its own, or does it keep another object's, and does a
      suite test create two objects of one task and address the second
      (suite test `netlink: every socket answers to a port id of its own`)?
- [ ] Any message a socket queues: is what the receiver is told of its
      origin (address, credentials) stored with the message, or chosen
      from the receiving socket's type, and does a suite test check a
      task's message and not only the kernel's?
- [ ] A setting that a program changes through a file: is the file
      there, with the reference's mode and owner, and does a suite test
      or a guest probe go through the program's own sequence of writes
      (suite test `proc: the uid and gid maps of a user namespace`)?
- [ ] A file the reference lets a task write in its own /proc directory:
      is its owner the task (proc_pid_make_inode), or root?
- [ ] Every errno the change answers: does a test compare it with the
      reference's?
- [ ] An exec change: does the initial stack match the reference's
      create_elf_tables item by item (string packing, vector right above
      the lists, random bytes and platform string, AT_PHDR inside the
      mapped image), and does a dynamically linked program and a static
      one each start from the new stack (suite test `the initial stack
      of an executable`)?

- [ ] Any node more than one program may open (an event device, a
- [ ] Any request answered 0: does its path drive the device where the
      reference's does (a mode set reaches the scanout, a damage report
      reaches the display)? And which requests does the driver answer
      ENOTTY that the reference implements?
      device file read by two daemons): is what a read takes kept per
      open file description, so that each reader gets every event
      (suite test `evdev client queues`)? What does the node queue for a
      reader that fell behind, and is it the reference's SYN_DROPPED?
      ABI's number rather than with the enum variant's name
      (`Errno::PermissionDenied` is EACCES, 13)?
- [ ] A control file that takes a number: is it read with the
      reference's parser (base, trailing newline, the errno for what
      is not a number and for what is out of range), and does a
      special value such as 0 mean what the reference makes of it
      (suite test, group `cgroup membership`)?
- [ ] A write that acts on a task: whose credentials does the
      reference's check use, the writer's or the opener's (suite test,
      group `cgroup.procs write permission`)?
- [ ] A syscall loop that faults pages in: does it return the first
      failed fault's errno, stop on a pending fatal signal, and call
      `cond_resched()` once per page (suite test, group `sys_mlock
      populate`)?
- [ ] A walk of a page table that copies, clears or counts entries:
      what does it do with an entry that is not present (a swap entry,
      a migration entry), and is that the reference's handling of it
      (suite test, group `swap slot references`)?
- [ ] A function that takes references, pins or pages step by step and
      can return early: what releases them on each early return, is the
      release run where no lock is held that the release takes itself,
      and does a test stop it part-way and compare the counts (suite
      test, group `fork copy failure`)?
- [ ] A caller that needs zeroed memory: does the allocation ask for it
      (`__GFP_ZERO`, `get_zeroed_page`), and does its test dirty the
      storage first (suite tests, groups `__GFP_ZERO`, `file_buffer`)?
- [ ] A change that has a copy per architecture: does one suite test
      reach the changed code on each architecture, and was the suite
      run on each (rule 35)?
- [ ] A change to the merge rule of mapping records, to how a mapping
      is placed, or to a detach: does a test map one object twice at
      adjacent addresses, detach one, and place mappings from several
      threads at once (suite test, group `shm attach pair`)?
- [ ] A file whose read can wait: does a reader that must not wait get
      EAGAIN, does a pending signal end the wait, and does a test send
      the signal while a reader is in it (suite test, group `kmsg
      read`; a probe in user space for the way out to user mode)?
- [ ] A suite test that waits for a kernel thread it started: does the
      runner wait with a bound and without a scheduler call of its own,
      and is the test registered only where the wake of such a thread
      completes before boot does (x86_64; the note at `wake_timer_state`
      in `run_all_tests`)?
- [ ] A submission, an allocation or a queueing that can be refused for
      lack of room: does a caller that may sleep wait for a completion
      and try again, and does a guest probe fill the queue from several
      tasks at once (guest probe `diopress`)?
- [ ] A batched transfer that mixes fast runs with pieces served one by
      one: is the served count changed only once nothing of the batch
      waits, and does a guest probe read lengths around the batch
      limits (guest probe `diopress`, `--matrix`)?
- [ ] A wait for the I/O of a cached object: does it run outside the
      lock the lookup took?
- [ ] A name copied into a fixed-size field: is the rest of the field
      zeroed, and does a reader of the field stop at its NUL?
- [ ] An option of `prctl`, `fcntl`, `ioctl` or another multiplexed
      call added or rewritten: is its number read from the reference's
      header in the same change, does an option that reads leave every
      field as it found it, and does a test call each option of the
      rewrite and read the state back?
- [ ] A path that removes an object others can watch or hold (a mount,
      a device, a queue): does it make every report the reference's own
      teardown path makes, named from that path's source in the same
      change, and does a test wait for each report?
- [ ] An emulated operation: is each step of the reference's emulation
      read from its source, does the emulation answer as its last step
      does, and does a test drive the state in which that step changes
      the outcome?
- [ ] A wait that is orders of magnitude too long, with a clock and a
      timer wheel that answer: is the size the wait was armed with
      read back against the request, and is the field that sized it
      traced to the call that last wrote it?

53. A signal's default action is not a disposition: the action table
    holds SIG_DFL for every signal the task has not disposed explicitly,
    the ones whose default action is to do nothing included (SIGCHLD,
    SIGURG, SIGWINCH), and the default action is applied where the
    action is looked at. An entry that stores SIG_IGN for them makes the
    default and the explicit setting one value. Incident (2026-12-18,
    `kernel/src/signal.rs`): `sigaction()` reported SIG_IGN for a fresh
    process and `/proc/<pid>/status` listed SIGCHLD under SigIgn, and
    the automatic reap of `exit_notify`, which asks whether the parent's
    disposition of SIGCHLD is SIG_IGN, read every parent as one that
    waits for nothing: every child was released at its exit and every
    wait answered ECHILD (52 of 52 tests of two LTP families ended TBROK
    after their TPASS line). LTP getrusage03, which sets SIG_IGN, with
    the fork, wait and exec families passing, is the test.
- [ ] A rule that asks for a disposition, a policy or a mode: is the
      default entry of the table it reads a different value from the
      explicit setting the rule looks for (rule 53)?

54. An operation taken from the reference carries every step of it, and
    each step is read in the reference's source before the port is
    called complete. Incident (2026-12-17 to 19,
    `kernel/src/fs/ext4/extent.rs`): `ext4_ext_insert_written` put a
    new extent into the covering leaf of a tree with a leaf level and
    stopped there. The reference calls `ext4_ext_correct_indexes` after
    such an insert: the index entry that points at the leaf takes the
    leaf's first extent as its key. A write left of every key went to
    the leaf's first slot with the key unchanged, a lookup of a block
    left of every key is a hole, and the block held bytes no lookup ever
    found. `exthole` is the reproducer (it needs no memory pressure).
- [ ] An operation taken from the reference: is every call the
      reference makes after it (a correction, an index update) here
      too (rule 54)?
55. A copy of a record that leads its on-disk image is not lowered by a
    refresh from the disk. Incident (2026-12-18,
    `kernel/src/fs/ext4/file.rs` `refresh_cached_vfs_inode`): the write
    core's tail copied the disk inode's size into the cached inode; the
    disk size lags while buffered writes are not flushed, and a
    write-through under memory exhaustion stored it. fstat reported less
    than the file's end. The cached size is the larger of the two; only
    a truncate lowers it.
- [ ] Does a refresh from the disk ever lower a cached value that is
      ahead of it (rule 55)?
56. A flag that changes how a mapping behaves is honored or refused,
    never accepted and left alone. Incident (2026-12-19,
    `kernel/src/syscall/memory.rs`, `kernel/src/mm/vma.rs`):
    MAP_GROWSDOWN was accepted and ignored, and the fault path answered
    every growth from one bound of the main stack; a thread stack made
    with the flag could not grow, and LTP mmap18 failed 2 of its 4
    cases. The flag makes a mapping that grows down, and the growth
    follows `expand_downwards`: the lowest mappable address, the
    task's own RLIMIT_STACK, and the guard gap to the mapping below.
- [ ] A mapping flag copied into a record: does the path that should
      honor it read it (rule 56)?
57. A call that can wait for data asks first whether each descriptor
    can take part in it at all. The reference decides by the file's
    operations before any data moves (`do_splice_from` refuses a target
    without `splice_write`, `vfs_splice_read` a source without
    `splice_read`). Incident (2026-12-19, `kernel/src/syscall/io.rs`):
    a splice from a pipe into an epoll, eventfd, signalfd, pidfd or
    io_uring descriptor read the pipe first and never returned; LTP
    splice07 was killed by its watchdog in every scan. A file type
    declares the two directions on its `FileOps`.
- [ ] A call that waits for data: is every descriptor's capability
      checked before the wait (rule 57)?
58. A descriptor the kernel makes carries the access mode the reference
    gives it. Incident (2026-12-19, `kernel/src/syscall/misc.rs`):
    `timerfd_create` opened its descriptor O_RDONLY where the reference
    opens O_RDWR with the shared flags; `fcntl(F_GETFL)` reported the
    difference, and a splice into the descriptor answered EBADF where
    the reference answers EINVAL.
- [ ] A descriptor made by the kernel: its access mode compared with
      the reference's (rule 58)?
59. A cause written for a failure names the call that returned it, as
    seen in the running system, and an interface a component of the
    image binds by name is read from the image's own configuration
    before the component is judged broken. Incident (2026-10-21 to
    2026-12-19, `kernel/src/fs/sysfs.rs`): a comment said a missing
    `/sys/bus/usb/devices` aborted `UsbPnpManagerInit` of usb_host
    before `DdkListenerMgrInit`, and usb_host went on segfaulting four
    times in every boot for two months. In the image's library
    `DdkDevMgrInit` is one `HdfIoServiceBind` call for the io-service
    `hdf_usb_pnp_notify_service`, whose node the kernel did not have
    (the product's device list declares it, with `hdf_kevent`, for the
    kernel). Three hardware breakpoints on a running boot (the entry of
    `DdkListenerMgrAdd`, the entry of `DdkListenerMgrInit`, the faulting
    instruction) showed the list never made and the initializer never
    entered. `hdfsvc` is the probe of the devices; thirty boots of the
    stock image are the test of usb_host.
- [ ] A cause named for a failure: which call returned the failure,
      and where was that seen in the running system (a breakpoint, the
      return of the syscall in a trace, a log line of the caller), not
      a step that would have failed had it run (rule 59)?
- [ ] A component of the image that fails: is every node, file and
      directory it opens by name in the image's configuration listed
      and present on the running system (rule 59)?
60. A fixed-width argument is read at its width. `pid_t` is 32 bits;
    the negative-pid check of seven scheduler syscalls read the whole
    64-bit register, and a caller passing -1 the way a raw `syscall()`
    does, zero-extended to 0x00000000ffffffff, was not seen as
    negative: the lookup of pid 4294967295 answered ESRCH where the
    reference and the ABI answer EINVAL (LTP sched_getparam03,
    sched_setparam04 and sched_rr_get_interval03, 2026-12-19,
    `kernel/src/syscall/sched.rs`).
- [ ] Any argument read wider than its type: a 32-bit int, `pid_t` or
      `uid_t` taken through `as i64` on the register (rule 60)?
61. An open with O_DIRECTORY looks the name up with the flags of the
    call, as every other open does. `file_opendir` had its own path
    and dropped O_NOFOLLOW: `open(link, O_DIRECTORY | O_NOFOLLOW)` on a
    link to a directory opened the directory, where the reference
    answers ENOTDIR (`do_open` with LOOKUP_DIRECTORY) and `open()`
    without O_DIRECTORY answers ELOOP (`may_open`). The removal of a
    directory tree tells a directory from a link to one with this call
    (the `rmobj` of the LTP library). Incident (2026-12-23,
    `kernel/src/fs/vfs.rs`): LTP lchown03, mknod07 and mknodat02 left a
    link looping into its parent directory and were classed WARN for
    the tree they left behind. A difference in what an open answers is
    shown with a probe run on the host kernel first (probe
    `nofollow`).
- [ ] Any path of a call that takes its own lookup: does it carry the
      flags of the call, and is a difference in what it answers shown
      against the host kernel (rule 61)?
62. A size the ABI rounds is rounded by the reference's rule, read in
    its source before a rule of our own is written. F_SETPIPE_SZ
    answered EINVAL for a request below one page and rounded the rest
    up to a multiple of the page size; the reference's
    `round_pipe_size` grants one page to a request below one page and a
    power of two above it, and nothing above `1 << 31`. Incident
    (2026-12-23, `kernel/src/fs/pipe.rs`): LTP pipe2_04 asks for 0 and
    stopped with EINVAL. The rounding is one function, checked on its
    table and through a pipe.
- [ ] A size or a limit a call rounds: is the rule the reference's, in
      one function, and checked at both ends of the object (rule 62)?
63. A rule that governs a write is applied before the write picks its
    position. pwrite64 handed the caller's offset to the buffered and
    the direct ext4 paths before the appending rule of `File::write_at`
    could apply, so a write at offset 0 on a descriptor opened with
    O_APPEND overwrote the start of the file; the reference resolves
    the position of an appending write to the end of the file
    (`generic_write_checks`, IOCB_APPEND). Incident (2026-12-23,
    `kernel/src/syscall/io.rs`, `kernel/src/fs/file.rs`): LTP pwrite04
    and pwrite04_64 found the file at 2048 bytes where 3072 is
    required. The ext4 backend is given the sentinel `u64::MAX` and
    resolves the end under its own lock, so that two appending writers
    cannot pick the same offset.
- [ ] A write path that takes a position: is every rule that governs
      the write applied before the position is chosen, and is the
      position taken under the lock that serializes writers (rule 63)?

64. A cost read between two kernels is attributed before the code is
    redesigned around it. One board of `pbench` is 50 s and the mean of
    `p1_null` on it moves by 0.002 µs from board to board; eight boards
    of each kernel, in turn, tell 0.001 µs apart. With one code
    generation unit and LTO a change in one function moves every
    function after it (`nm -n` of the two ELFs, the addresses compared
    by symbol name), and the null call moves with the code: 80 bytes in
    front of `schedule_mode`, which is in front of the whole of the
    syscall body, cost it 2 ns. The test of an attribution is a build
    that has the change's effect on the layout and none of its
    instructions: the old code, and a function nobody calls of the same
    size in the same place. Incident (2026-12-23): four forms of the
    check at syscall entry were built and measured around a first form
    that read 3 ns slower than main's kernel, and the cause was written
    down as a load from the task structure before any symbol table was
    compared; the four forms shared one move of the code, and a build
    without the new check paid 2 of the 3 ns once it was moved too.
- [ ] A cost read between two kernels: the symbol tables compared, and
      an inert change of the same size built and measured (rule 64)?
65. A call answers its arguments before it asks for a capability, in
    the order the reference answers them: the object the call names
    (EINVAL for a clock that cannot be set), the pointers (EFAULT), the
    value (EINVAL), the capability (EPERM). `clock_settime` and
    `settimeofday` asked for CAP_SYS_TIME first, so a caller without
    the capability that passed a second before the epoch was answered
    EPERM where the reference answers EINVAL. Incident (2026-12-23,
    `kernel/src/syscall/time.rs`): LTP settimeofday02 drops the
    capability and asks for exactly that. The range of the value is the
    reference's too (`timespec64_valid_settod`: the epoch to
    TIME_SETTOD_SEC_MAX), and the checks of the two entries are one
    function.
- [ ] A call that needs a capability: does it answer the clock, the
      pointers and the value first, and is the range of the value the
      reference's (rule 65)?
66. A request of a device's ABI is answered by the device, and two
    numbers a caller may compare come from one constant. `/dev/random`
    and `/dev/urandom` left every request to the other handlers of the
    ioctl (ENOTTY), and `/proc/sys/kernel/random/entropy_avail` did not
    exist. Incident (2026-12-23, `kernel/src/fs/devfs/mod.rs`,
    `kernel/src/fs/procfs/`): LTP ioctl07 asks the node for its entropy
    count (RNDGETENTCNT) and reads the file. The node answers the
    requests of the reference's `random_ioctl` (recognized by the
    identity of its operations), the ones that change something ask for
    CAP_SYS_ADMIN before they read their argument, and the count and
    the file are one constant. Incident (2026-12-24,
    `kernel/src/net/netlink.rs`): SIOCGIFNAME, the request that names
    an interface by its index, was left to the other handlers of the
    ioctl (ENOTTY); `if_indextoname()` of the libc of the image, which
    asks the socket with it, answered an empty name and an errno that
    is not ENXIO for the index 0. LTP in6_02 reads the three ways. The
    request is answered as the reference's `dev_ifname` does.
- [ ] A device node or a socket with requests in the ABI: does it answer
      them in the order of the reference, and do the numbers a caller
      may compare come from one constant (rule 66)?
67. An entry brought into a directory refreshes the cached inode of
    that directory. A lookup that misses the dentry cache scans as many
    blocks of the directory as the cached size says; a directory that
    grew with the entry (a block appended, or the conversion to an
    indexed directory once the first block is full) has its new size on
    disk only, and every name past the first block answers ENOENT. The
    wrappers of create, mkdir, symlink and unlink refreshed theirs;
    link refreshed the target only, and rename neither of its two.
    Incident (2026-12-24, `kernel/src/fs/ext4/mod.rs`): LTP link05 makes
    999 links in a fresh directory; the 171st fills the first block,
    which becomes the index root of a nine-block directory, and from
    then on the lookup of every link through the cached directory
    answered ENOENT (the base file was still found, through its
    dentry). A rename fills a block with 205 names and brings one more
    in: the directory statted at 4096 bytes. The moved name itself is
    found through the dentry the VFS moves with it, which hid the gap.
- [ ] A wrapper that adds, moves or removes an entry in a directory: is
      the cached inode of every directory that grew or shrank refreshed
      after the change, and is it refreshed once when the two are one
      (rule 67)?
68. A lookup that misses the dentry cache asks the inode cache before it
    reads the disk. The cache is the identity map of the on-disk inodes
    (INV-ICACHE-IDENTITY, `fs/inode.rs`): one object per inode number.
    `ext4_iget` read the inode and made a new object on every lookup;
    `icache_add` left it out (the number was there) and the dentry of
    the new name kept it, with a copy of the attributes of that moment.
    The names of one file showed link counts of their own, and a link,
    a removal or bytes written through one name did not reach the
    others. Incident (2026-12-24, `kernel/src/fs/ext4/mod.rs`): LTP
    link05's stat of the links read 2, 3, 4, ... where the file had 171
    names. The reference's `iget5_locked` hands back the in-memory
    inode.
- [ ] A path that makes a VFS inode for an on-disk number: does it give
      back the object the cache holds, and does the caller add the
      object to the cache once (rule 68)?
69. A file the ABI names through `/proc/<pid>/fd` carries a dentry. The
    magic link jumps to the dentry of the file; without one the walk
    falls to the printed path, which is not a path, and an open with
    O_CREAT goes on to create a file where the name was printed. The
    reference's memfd is an unlinked file of the kernel's internal tmpfs
    instance made with `alloc_file_pseudo`: a dentry of its own, no
    parent, shown as "/memfd:<name> (deleted)". Incident (2026-12-24,
    `kernel/src/fs/memfd.rs`): LTP memfd_create01 opens the memfd
    through the link with O_RDWR | O_CREAT | O_TRUNC to shrink it, and
    got EACCES.
- [ ] A file made without a name in a filesystem: does it carry a dentry
      the magic link can jump to, and does an open through the link reach
      the same inode and the same locks and seals (rule 69)?
70. The rules of a call with several modes are asked where the reference
    asks each, for the mode it governs. `vfs_fallocate` on tmpfs asked
    the seals before it looked at the mode and refused every call under
    F_SEAL_WRITE or F_SEAL_FUTURE_WRITE. The reference's
    `shmem_fallocate` refuses a punch hole under the write seals, refuses
    under F_SEAL_GROW a range that ends past the size whatever the mode,
    and grants a plain allocation under F_SEAL_WRITE. Incident
    (2026-12-24, `kernel/src/fs/vfs.rs`, `kernel/src/fs/tmpfs.rs`): LTP
    memfd_create01 grows a file sealed against writing with a plain
    fallocate, and got EPERM. The two checks are two functions, each
    asked after the EINVAL of the mode.
- [ ] A call whose modes have different rules: is each rule asked where
      the reference asks it, for the mode it governs, and after the
      checks of the arguments that come first (rule 70)?
71. A direct request is refused for its layout before anything is
    transferred, in every entry that takes it, by one function. A
    descriptor opened with O_DIRECT answered a read of one byte, a
    request at an odd position and a buffer off the block boundary as
    plain I/O. The reference's `iomap_dio_bio_iter` takes the position,
    the length and the buffer in multiples of the logical block size of
    the device, and for a vector every buffer and every entry but the
    last (`iov_iter_is_aligned`); anything else is EINVAL, and a read
    that starts at or past the end of the file answers 0 first.
    Incident (2026-12-24, `kernel/src/syscall/io.rs`): LTP diotest4 lost
    six of its blocks to that. The eight entries (read, write, their
    positional and their vector forms) ask `direct_io_error` and
    `direct_io_vector_error` before their first transfer.
- [ ] A rule that refuses a request on the body of the request: is it
    asked in every entry that takes the request (the scalar, the
    positional and the vector forms), by one function, and before the
    first byte moves (rule 71)?
72. The descriptor of a call is taken where the reference takes it, and
    the rest of the arguments are answered after it. `mmap` looked at
    the length before it took the descriptor, so a closed descriptor
    with a length of zero was EINVAL; the reference's `ksys_mmap_pgoff`
    reads the descriptor first (`fget`: EBADF for a closed one and for
    one opened with O_PATH), once the entry has checked the offset, and
    `do_mmap` answers the length, the protection and the flags after it.
    Incident (2026-12-24, `kernel/src/syscall/memory.rs`): LTP mmap08
    asks with a closed descriptor and a length of zero and wants EBADF.
- [ ] A call that takes a descriptor and other arguments: is the order
      of the checks the reference's (the entry, the descriptor, the
      rest), and does a descriptor opened with O_PATH answer EBADF
      (rule 72)?
73. The kernel paths a service of the image opens are part of its
    interface, and which ones it opens is read from the service's own
    code, not from the init jobs alone. The memory manager service of
    the OH image (foundation/resourceschedule/memmgr, `memmgrservice`,
    system ability 1901) writes `memory.app_score`,
    `memory.zswapd_single_memcg_param` and `memory.avail_buffers` of
    `/dev/memcg` in its init and reads the first two back. A kernel
    without them fails the init (`ReclaimStrategyManager::Init`), the
    service publishes nothing, and every client that asks for it
    waits six times 200 ms and fails (`GetSystemAbilityWrapper`).
    The three legacy memory files of the `/dev/memcg` parity
    (`c2eed7357`) were chosen from the init jobs that chmod them; no
    one had opened the service. The bill was 3.6 s before the first
    application of a boot (2026-11-17 to 2026-12-23): the I18n
    ability's start retried its `SetCritical` three times inside one
    synchronous call, and the application manager's init waited for
    that call (fs/cgroup.rs, sched/cgroup.rs). When a service of the
    image does not come up under this kernel, list every path its
    code opens (the `WriteToFile`, `ReadFromFile`, `/proc`, `/sys`
    and cgroup paths of its sources), give each the behaviour the
    reference has, and let the service's own log line say that it
    started. Suite tests, group `cgroup memcg interface`; probe
    `memcgscore` (`scripts/test/memcgscore_boot.py`).
- [ ] A file of the image's interface added for parity: was it taken
      from what a service of the image opens in its code, and does the
      service's log say it came up on the running system (rule 73)?
- [ ] A file that stores a value the reference acts on with a daemon
      this kernel does not have: is the gap in the ledger's register
      (rule 73: `zswapd`)?
74. Two quantities derived from one clock start on the same grid, and
    an interrupt that decides "nothing new" from the clock takes the
    decision from a reading that cannot lie before the boundary it
    waits for. The timer interrupt is armed for the multiples of the
    period of the clock; jiffies are derived from the clock as
    `(now - origin) / period`, and the origin was the clock reading of
    the first call to that division: a different point inside the
    period in every boot. A jiffy ended a few microseconds after every
    tick's point; a tick handler that read the clock inside those
    microseconds saw the old jiffy, ran no tick duty and swept no
    timer, and a timeout that slept in ticks woke one tick late. The
    rate was the boot's own (326 of 15750 sleeps of 25 ms in four boots
    of the kernel before, 0 of 17000 after; select02 failed in 2 of 8
    runs in one boot and 1 of 8 in another). The reference aligns its
    first jiffy to a multiple of the period (`tick_init_jiffy_update`)
    and forwards its tick from the interrupt's own time
    (`tick_nohz_handler`, `hrtimer_forward`). The origin comes from
    `timer::jiffy_grid_origin`, and on x86_64 the re-arm at the
    interrupt's exit names the grid point after the reading of its
    entry (`drivers/timer/x86_64.rs`, `set_next_trigger_at`). Unit
    tests `kernel/src/tests/tick_rearm.rs`; probe `slov` (a late wake
    that ends on a tick's grid point is a tick that ran no sweep).
- [ ] A counter or a grid derived from a clock (a jiffy, a period
      count, a bucket): is its origin computed from the period, not
      taken from the time of a first call, and does a test place its
      first boundary on the point the interrupt is armed for (rule 74)?
- [ ] An interrupt handler that skips its work when a counter did not
      advance: can the clock reading it compares lie before the
      boundary the interrupt was armed for, in some boots more than in
      others (rule 74)?
- [ ] A timing test that fails in some boots and passes in others: is a
      value that differs from boot to boot (the time of a first call,
      an address) part of its arithmetic, and does the probe print
      where each late wake ended (rule 74)?
75. A thing that moves takes with it what names it. `mount(2)` with
    MS_MOVE attached the mount at the new target and registered a row for it,
    and the row of the old mountpoint stayed: the old path read as mounted and
    its unmount answered EINVAL (LTP mount06, 2026-12-27,
    `kernel/src/syscall/file.rs`). The `move_mount` path unregistered the old
    row; the legacy path did not. An operation that has two entries walks the
    same steps in both.
- [ ] An operation with two entries (a legacy and a new request shape, a
    path and a descriptor form): does each walk every step of the other (rule
    75)?

## 6. Error handling and panic discipline

Safe Rust turns most corruption classes into loud panics — that is the
design. A panic found by stress/fuzz is fixed FIRST (user directive:
whoever finds it fixes it immediately), and data corruption outranks
everything.

Rules:
1. Do not wrap low-level failures into fake high-level errnos (the
   EIO-wrapping family: a mount failure, an mkdtemp and a pbench
   mkdir all surfacing EIO from one used.idx race masked the root
   cause for weeks). Propagate the real cause.
2. No invented healers for lock/ownership state; the fix is in the
   protocol construction (user directive; the lying-slot heal
   precedent was reverted for cause).
3. Panic paths: the printer is non-sleeping (lock-free ring + NMI
   direct write + deferred drain), prints epc/ra/sp/badaddr + stack
   words, Location BEFORE the long message, and is re-entrancy-safe
   (KERNPANIC re-entry halts the cpu).
4. Symbolization uses the booted ELF's own symbols (cgu hashes are
   not build identities) — a panic triage that skips this mislocates.
5. Containment (gates, screens, asserts) is welcome; silent repair is
   not. A detector that corrects state on suspicion is deleted, not
   kept.
6. A step of a structural walk returns its kind in a type the caller
   cannot re-read: an answer, the node to read next, or nothing. One
   bare integer that means "the answer" from a leaf and "read this
   next" from an index node is read as the second by every caller that
   only knows "walk". State it as an enum (`Mapped`, `Child`, `Hole`).
   History (2026-12-07): `find_block_in_external_extent` returned a
   leaf's physical block from the block scope and the caller read that
   block as the next tree block; every inode whose extent tree is
   deeper than its root mapped to EIO, unlink and rename failed in
   `/usr/bin` and `/var/lib/dpkg/info` on the desktop image, and the
   EIO read as a damaged image (ba260be27).
7. A device of one machine belongs to that machine. A path written for
   it does not run on another because it compiles there: the address it
   reads may be ordinary memory, and a plausibility check that returns
   quietly turns "this machine has no such device" into "nothing was
   read and nothing was said". Each platform reads its own device, and
   a boot-time read says what it took — a line with the value, a warning
   when there is none. History (2026-12-07): x86_64 armed its wall
   clock through the riscv64 goldfish RTC at 0x101000, ordinary memory
   on a PC; the offset stayed 0, an Ubuntu 24.04 guest began at the
   epoch, its service manager pinned the clock to the image's build
   date, and the guest ran 56 days behind its host with no line anywhere.
8. An allocator whose slow path is closed to some callers (a task
   under a lock, an interrupt) keeps a reserve for them: the callers
   that can take the slow path stop at a watermark and put back what
   they took below it. History (2026-12-12): the kernel heap's first
   reclaim engine ran only where sleeping is allowed and let every
   other allocation take the heap's last pages; after the walk it was
   built for had completed, a 280-byte node allocated under the page
   cache lock found 0 K free and pid 1 was killed. The band above the
   min watermark (mm/buddy_allocator.rs `heap_in_band`) is the reserve.
9. An allocation made with the interrupts off is fallible, and its
   caller answers it: the allocation error path has no task to kill
   there and panics. Incident (2026-12-27, `kernel/src/net/udp.rs`,
   `kernel/src/net/unsafe.rs`): the receive path copied every datagram
   into a `Vec` under the socket table lock, and the queue's ring could
   grow under the same lock; with the kernel heap out of 64 KB blocks a
   38 KB datagram ended a boot at 162 s and a 58 KB one the next at
   210 s. The copy is made before the lock with `try_reserve_exact` and
   a datagram without memory is dropped; the ring is reserved when the
   socket is made; `alloc_skb` allocates through the trait method of
   the global allocator, so its `None` is real.

Review for:
- [ ] Any errno wrapping that hides a lower-level distinct cause?
- [ ] Any new slow path: which callers cannot take it, and what do
      they find when it is needed?
- [ ] Any allocation under a lock taken with the interrupts saved, or
      in a softirq: fallible, with the caller's answer (rule 9)?
- [ ] Any new corrective write to suspicious-but-unproven state?
- [ ] Panic-path changes keep the printer non-sleeping and
      re-entrancy-safe?
- [ ] Any new detector that heals instead of reporting?
- [ ] Any structural walk added or changed: does a step's result carry
      its kind, so the walk cannot read an answer as a node?
- [ ] Any `#[cfg]` that lets one platform's device path run on another:
      does the device exist there, and does the read report what it took?

## 7. Performance discipline

The merge gate (AGENTS.md) is binding: functional AND performance are
both merge dimensions. General principle: if a change's performance
effect cannot be measured with existing tools, ADD the tool —
measuring is part of the change.

Rules:
1. Tier-1 census boot for every kernel change; Tier-2 pbench for
   hot-path changes (mm/sched/fs/ipc/binder/timer/arch-trap); Tier-3
   IF=0 for allocator/IRQ-path changes. Named guarded domains report
   their domain check explicitly.
2. Hot paths carry no prints (budgeted, first-N only, and never under
   the GRQ — a printk under the GRQ re-acquires it through the kmsg
   wake: the grq-lock-1st discipline; capture fields under the lock,
   emit after release).
3. Invariant checks on hot paths use asserts, not prints (the
   printk-GRQ self-deadlock precedent).
4. Benchmarks compare same-accel both sides (KVM vs TCG is a 6x
   distortion); rerun-once on out-of-band reads before calling a
   regression.
5. LTP/TIMEOUT-class failures are P0 and handled before any
   optimization work.
6. Release builds ship with every debug feature OFF by default; the
   only exemption is a feature with measured zero performance impact
   (gate numbers required). The lock forensics watchdog qualifies as
   slow-path; anything else re-opens the gate question.
7. Everything that CAN run in parallel, runs in parallel (Kani -j,
   separate CARGO_TARGET_DIRs, multi-arch builds) — on the 32-core
   host serial runs are a review reject. Lane parallelism is separate:
   the main session works serially (no concurrency budget for
   parallel agents).
8. A cache's cap does not bound the work done when the cap is reached.
   The path that runs at the cap (overflow search, eviction, reclaim)
   does bounded work per call whatever the other holders keep pinned.
   The inode cache's overflow search was proportional to the number of
   pinned entries, and a walk of several hundred thousand files fell to
   17,000 lookups per second on the OH boot (2026-12-12). The cache
   has 65,536 buckets and chains and no cap now: an entry leaves when
   its last holder lets go, and nothing in the cache searches.
9. An element that leaves a list from any position is taken out in
   constant time. A singly linked chain serves its head and its tail
   only; under a spinlock a walk from the head to the element costs the
   element's position on every removal, with interrupts off and every
   other user of the lock behind it. The zone's free lists were singly
   linked and every buddy merge walked to its buddy: 64k frees whose
   buddies sat deep in the order-0 list held the zone lock for 7.4 s,
   and the scheduler tick found threads 0.5 s and more inside that
   walk on the stock OH image (2026-12-13). With back pointers the same
   frees take 40 ms. `scripts/test/freewalk_boot.py` is the reproducer.
10. The cost of an operation over an address range follows what the
    page tables hold, not the length of the range. The reference's
    walks step over an absent entry of an upper level by its whole
    slot (`change_protection`, `unmap_page_range`). Incidents
    (2026-12-19, `kernel/src/arch/x86_64/mm/mm_ops.rs`): mprotect read
    four entries per 4 KiB of a range that was never touched, with
    interrupts off, 214 ms for 1 TB; the piecewise teardown of a
    mapping paid a writer-lock cycle, a remove and re-add in the VMA
    tree and a reschedule point per 256 pages as soon as one page of
    the range had page-table state, 16 s for 62 TB. The C library's
    allocator maps a block of the requested size and unmaps it on
    free, so LTP mallocstress did not end. Measure a walk at 1 TB of
    untouched range before it lands: a range whose pages were never
    touched costs microseconds there.
11. A rule that concerns one kind of descriptor is asked behind the flag
    that tells the kind, with nothing else read first. The layout rule
    of a direct request was called from every read and write, and the
    call read the file position before it looked at O_DIRECT: a write
    of one byte to /dev/null paid a load, a call and a second load, and
    Tier 1 read `op_write` at 86 ns against a band that ends at 82.2
    (2026-12-24, `kernel/src/syscall/io.rs`). With the flag that the
    entry already loads tested first, the row read 68.

Review for:
- [ ] Gate tier satisfied and the domain check reported?
- [ ] Any at-cap path: bounded work per call, measured with the cache
      full of entries it cannot evict?
- [ ] Any removal from the middle of a list by walking from the head
      under a lock?
- [ ] Any print added on a hot path? Budget + lock context?
- [ ] Any invariant check expressed as a print instead of an assert?
- [ ] Cross-accel comparisons in the evidence?
- [ ] Any walk or loop over an address range: does it step over what
      an absent upper-level entry covers, and is a per-piece cost paid
      per piece of state (rule 10)?
- [ ] A check added to a path that repeats: is the cheapest test that
      can refuse it first, and is it asked only of the calls it
      concerns (rule 11)?

## 8. Observability

New observability goes through the unified trace-event framework
(`kernel/src/trace/`, tracefs-exposed), reference-shaped. The bespoke
`dfx=` switch table is FROZEN legacy — it works for lanes still
hunting with it but must not grow.

Review for:
- [ ] New diagnostics as tracepoints, not new dfx= switches?
- [ ] Tracepoint naming/shape matches the reference event?

## 9. Testing

Rules:
1. All kernel unit tests live in `kernel/src/tests/` (test_layout_gate
   blocks cfg(test)/#[test] blocks elsewhere); no test-only cfg
   switches in production code paths.
2. Guest probe sources are archived as `userspace/tests/probes.tar.gz`
   + extraction script ONLY — never loose guest sources under `test/`.
3. Flakes vs regressions: any new failure in a wide scan is rerun
   twice in isolation before it is called a regression (host load
   produces timeout/precision flakes).
4. The fuzz fleet stays armed: a new image builder script goes in
   `scripts/test/` (mkfleet-fsfuzz.sh is the pattern), images live in
   run/fleet/images/, and every FSFUZZ-ODD class is filed in the
   stress report with a quantified rate.
5. Panic-class findings get the fix FIRST, then the filing.
6. Coverage work runs on its own worktree (cov-metrics pattern) so
   measurements don't fight foreign sessions for shared images.
7. The unit-test kernel's runner is a pid-0 context that is not on the
   run queue. A voluntary `schedule()` in it (`yield_cpu()` included)
   while another task is runnable switches away from it and returns
   only when that task stops being runnable. A kernel thread a test
   spawns must therefore park or exit, never spin on `yield_cpu()`; the
   runner waits with a bounded busy loop (`wait_until` in
   `tests/wake_timer_state.rs`), since what it waits for runs in
   interrupt context. A suite that stops at a test group's title line,
   one CPU busy and the rest idle, is this (2026-12-07, three boots).
8. A test that waits for a woken thread to run wherever the wake placed
   it is registered on x86_64 only. On riscv64 the unit-test kernel runs
   the suite before the secondaries leave `secondary_cpu_entry` (they
   spin there until boot completes), so a wake whose target CPU is a
   secondary never completes: the wake-timer-state test held that
   platform's suite for its whole 200 s budget while it passed three
   x86_64 runs (2026-12-07; through gdb the probe was still
   INTERRUPTIBLE after the timer's wake and `kthread_stop`'s). Register
   it under `#[cfg(feature = "x86_64")]` with the reason at the call site
   (`tests/mod.rs`, `run_all_tests`). The wake path itself is left as it
   is: the gate for riscv64/aarch64 is the minimal-system boot.
9. An OH boot verdict is valid only on the stock flow: release kernel,
   the unchanged images of the image store, `scripts/test/run-oh.sh
   <dir> console`, and the lock screen as the pass criterion (screen
   read over the machine protocol socket; the stock image has no
   console shell). A boot in the debug/trace configuration (debug
   kernel, modified system image) says nothing about the stock flow:
   on 2026-12-11 every tree that booted there failed here.
10. A change whose purpose is a boot fix or a boot unbreak, a revert
   included, is pushed only after the stock-flow boot of the exact
   tree. 4de46184a went in with boots in the debug/trace configuration
   only and broke the stock flow for 27 hours (2026-12-11 09:16 to
   12-12).
11. A reproducer is written before the fix of a failure class and
   stays. The walk probe (4000 directories x 100 files, three passes
   of fts walk with fstatat and lgetxattr) killed pid 1 on every
   kernel before the dentry reclaim and completes on the kernel after
   it; it now also asks for kernel buffers of 64 KiB to 4 MiB once the
   caches are full (2026-12-12).
12. A test calls a pass the way the kernel does. One that holds its
   own reference to the object a pass judges sees the two holders that
   the pass's own reference gives, and the pass takes the object for
   unused: the dentry reclaim test's probe did so and passed only
   while the park buffer happened to be full (2026-12-12).
13. A probe's verdict counts the operations that reached their target.
   The acquire-order probe passed on every kernel, the reference's
   included, while every round of its client failed before the service:
   the client freed the reply's buffer before it held the handle's
   references, and the reference logs "got transaction to invalid
   handle" for each of those rounds (2026-12-15,
   `scripts/test/binder_acquire_order_boot.py`). The service counts
   what it receives, the verdict fails on any count but the rounds
   times the cases, and the client's exit status is part of the
   verdict.

Review for:
- [ ] The reproducer of the failure class exists and runs on the
      kernel after the fix?
- [ ] A probe that drives a service: does its verdict count the calls
      the service received, and was the probe run on the reference
      kernel with its log read?
- [ ] A test that drives a pass: does it hold a reference the pass
      does not?
- [ ] Tests in kernel/src/tests/? Gate green?
- [ ] Any thread a test spawns: does it park or exit? Does the runner
      yield while that thread is runnable?
- [ ] A test that waits for a woken thread: x86_64-only, reason at the
      call site?
- [ ] Guest sources tarballed, not loose?
14. A rule that reads an entry of a per-task table is driven, in a unit
    test, through a freshly made table as well as through the decision
    function's own rows: the fresh state is what every task starts
    with. A decision table over hand-made inputs is green while the
    default entry sends every task down the special branch. Incident
    (2026-12-18, `kernel/src/tests/exit_autoreap.rs`): the automatic
    reap rule passed nine rows of explicit dispositions; the fresh
    signal state's SIGCHLD entry was SIG_IGN, and no test asked the rule
    about a fresh state. A targeted rerun of two LTP families found it
    before the gate; the unit suite alone had not.
- [ ] A new rule over a table: does a test feed it the table as a new
      task has it (rule 14)? Did a load that forks and waits run on the
      kernel after the change, before the gate (the LTP families around
      the change)?
- [ ] New failure rerun 2x isolated before regression is claimed?
- [ ] New fuzz findings quantified and filed?
- [ ] OH boot verdict taken on the stock flow, lock screen as the
      criterion?
- [ ] A boot fix or revert booted on the stock flow before the push?

15. A reproducer of a data defect reads the data back from behind the
    cache the defect can hide in. A buffered read-back of a written
    block passes while the page is in the page cache, whatever the
    block mapping says: `exthole` fsyncs every write and reads the
    block with O_DIRECT; `ftlike` gets a child that holds memory
    (`ftl_press=`), so that the pages the test writes are flushed and
    evicted at once. LTP ftest01, ftest05 and ftest07 passed in their
    replays and failed in the full list for that reason (2026-12-18 and
    19).
- [ ] A reproducer of a data defect: does its read-back go around the
      cache the defect can hide in (rule 15)?
16. A test that hangs or crashes runs on the host kernel before the
    kernel is read. The test binaries of the scan image are static,
    and the same binary on the host says in seconds whether the test
    side is the defect (2026-12-19: sigwaitinfo01, sigtimedwait01,
    rt_sigsuspend01, rt_sigprocmask01, rt_sigaction01, recvmmsg01,
    nfs05_make_tree and openfile hang or crash on the host too, and
    the kernel was not touched for them; splice07 and starvation pass
    on the host, and were kernel defects). A test that fills a file
    system is not run there.
- [ ] A test that hangs or crashes: run on the host kernel first
      (rule 16)?
17. The unit-test kernel is compiled with the unit-test feature before
    a commit that adds a test, and a test builds a task's structures
    through the path that makes them. Incident (2026-12-19,
    `kernel/src/tests/thread_group_cputime.rs`): a test reached two
    private fields of the task and failed the gate's compile after the
    tree was final; rewritten through the public accessors it built a
    task whose thread ring never closes (`Task::new_boxed` leaves the
    ring's two pointers null where the real constructor points them
    at the task itself), and the walk under test ran to its guard in
    all three unit suites.
- [ ] A new unit test: compiled with the unit-test feature before the
      commit, and its tasks and rings made the way the kernel makes
      them (rule 17)?
18. A probe that times a system call prints each step's cost at the
    size that matters. The munmap defect was read from one total over
    mmap, the first store and munmap (which pointed at mprotect and
    was wrong for this test); the munmap defect itself appeared when
    the three were timed apart at one page written (2026-12-19,
    `hugefault` in the probe archive).
- [ ] A timing probe over a range: timed per step, at a size where the
      defect shows (rule 18)?
19. A verification model carries exactly the mechanisms its kernel
    has, and the sync check that compares them is a gate. When a
    mechanism leaves the kernel, the model loses it in the same
    change. Incident: `155c173ca` removed the 5 s self-wake timer of
    `SleepMutex` (2026-12-11); the model kept the timer, the loom
    file's own comment named the interleavings that only the timer
    bounded, and `scripts/verify_sync_check.py` reported the model out
    of sync for eleven days while the kernel could put tasks to sleep
    for good behind a free lock (section 3, rule 25). A harness that
    is compiled only under a cfg is compiled under it before the
    commit: the loom harness of `e63b0c344` called a method that loom
    0.7.2 does not have and was caught after the commit
    (`fc8048bd0`).
    A model also carries every mode whose control flow differs from
    the one it models. The loom model said RT mode "only changes which
    waiter an unlock hands the lock to; the hand-off itself is the
    same step" and left it out; RT mode also changed when the
    hand-off ran, which is the second incident of section 3, rule 25
    (2026-12-23). The model carries RT mode now (the pick by priority,
    the demand of an RT-class waiter) and keeps that first day's shape
    as a second planted bug: a take finds another task's guard. The
    guard itself is counted in the model beside the protocol, one per
    task from its take to its release: the lock's word cannot state
    that invariant, and the in-section counter of the scenarios missed
    the second owner when the first had left the section before the
    second entered.
- [ ] A model under kernel/verify/: does the sync check name it in
      sync, and does it keep no mechanism the kernel lost (rule 19)?
- [ ] A harness behind a cfg (`cfg loom`): compiled under that cfg
      before the commit (rule 19)?
- [ ] A model that leaves out a mode (rt, killable, nesting, a caller
      that cannot sleep): is the mode's control flow the same as the
      modeled one's at every step, or only its data (rule 19)?
20. A probe's expectation is the reference's behavior, read on the
    host kernel before a difference is called a defect. The byte past
    a segment's file data inside its last page reads as the file's
    byte again after a discard on the reference too (the zeros written
    at exec are a private copy); the first form of `selfdiscard`
    expected a zero there (2026-12-19).
- [ ] A probe that reports a difference: run on the host kernel, and
      is the expected value the reference's (rule 20)?
21. A kernel thread of the suite hands the processor back to the boot task
    by parking. The boot task runs only while no kernel thread of the test is
    runnable, and a thread that waits in a loop of `schedule()` or
    `yield_cpu()` keeps the processor: the boot task, woken by the thread,
    never ran, and four rows of the FIFO open test failed in three runs of the
    suite before the thread parked on a queue the boot task wakes, with a
    timer of its own as the bound (`kernel/src/tests/fifo_open.rs`,
    2026-12-27). A thread that must outlive its first action parks
    (`prepare_to_wait`, `schedule()`), and a bounded loop of a thread is
    bounded in jiffies, not in calls.
- [ ] A unit test with a kernel thread that waits for the boot task:
      does the thread park on a queue the boot task wakes, with a timer as its
      bound (rule 21)?

## 10. Build, images, and runtime infrastructure

Rules:
1. Never place real image bytes inside a worktree; images live in
   /home/william/rux-images/ (or run/ for rebuildable scratch) and
   worktrees reference them by SYMLINK; boots use -snapshot +
   file.locking=off.
2. One ELF per target path at a time: NEVER run `make test` (or any
   rebuild) concurrently with a boot campaign reading the same target
   ELF — the booted kernel silently becomes the wrong binary (a full
   16-way round was invalidated exactly this way). Use separate
   CARGO_TARGET_DIR or sequence the runs.
3. Insertion/linker changes keep .ex_table (KEEP) and the layout
   ASSERTs (28/32 MB window) — a gc-sections drop of the exception
   table makes every user-space fault panic.
4. ksyms.bin/ksyms_generated.rs are regenerated and committed when
   kernel symbols change ("regenerated for ..." commits); don't leave
   them dirty across pushes.
5. A memory-layout resize (LAYOUT-n) updates the linker ASSERT and
   the boot-time reserve together, with the old window documented.
6. Shared images with a live writer need the lock-check before boot;
   a failed suite launch on "write lock" is retried, not debugged.

Review for:
- [ ] Any concurrent rebuild against an ELF a boot is reading?
- [ ] Image bytes placed inside a worktree?
- [ ] Linker section changes re-checked against ex_table and the
      layout ASSERTs?
- [ ] ksyms regenerated and committed with the symbol change?

## 11. Git and repository hygiene

Rules:
1. Every independent functional point is its own commit; no omnibus
   commits. Each commit builds.
2. Commit messages, comments, docs, code — English only.
3. Push is chained on a build success (a bad tree was pushed once,
   feb54f0a — never again); after push, verify origin builds (the
   shared-origin poisoning incident: parallel sessions re-hashed and
   merged unreviewed products).
4. The main repo root stays clean: no scratch scripts/drivers/logs.
   Boot drivers and temp scripts live in YOUR worktree's run/;
   shareable scripts go to scripts/test/ with a committed purpose.
5. Never `git add -A` in the main repo; never stash across sessions
   (--keep-index took a doc edit into a stash and reverted the file —
   the stash round-trip must be checked before continuing).
6. Merge conflicts that touch the same subsystem get semantic
   reconciliation, not mechanical hunk splicing.
7. New work happens in /home/william/rux-agents/<name>/ worktrees;
   the main tree is the integration point.
8. A revert is a behavior change like any other: the tree that results
   from it takes the build, the suite and the boot. A revert convicted
   in one configuration is re-tested in the others before it is pushed
   (4de46184a, 2026-12-11: it fixed the debug/trace configuration and
   broke the stock flow).
9. A revert of a merge commit removes everything the merge brought in,
   not only what was wrong with the merge. Before such a revert, list
   what the merge brought (`git log <first parent>..<merge>^2`) and
   plan to land it again; after it, check each of those commits by
   content (are the lines it added still in the tree?), because the
   commits stay in the history and ancestry answers that they are
   there. 7701d9924 (2026-12-11 22:57) reverted a merge this way and
   took 13 commits of the cleanup and fix line out of main's tree for
   a day: the loop driver's spinlock panic that `b21aa0415` had fixed
   came back, and the LTP scan of 2026-12-12 found it. Report:
   `docs/test/2026-12-12-revert-dropped-cleanup-line.md`.

Review for:
- [ ] One functional point per commit, each builds?
- [ ] Push chained on build success? origin verified after?
- [ ] Any scratch files added to the repo root?
- [ ] Any -A staging or cross-session stash?
- [ ] A revert verified as a change (boot of the resulting tree), not
      only as the absence of the reverted code?
- [ ] A merge reverted: is what it brought in listed, is each of those
      changes checked by content, and is it landed again?

## 12. Language and documentation

Rules:
1. Standard technical language only — no invented jargon (ledger→
   audit record, ratchet→monotonicity check, battery→test suite,
   seam→interface...). The test: an engineer with no project history
   reads any page once and understands.
2. First use of a project term carries its definition; examples cite
   actual code comments, not invented paraphrases.
3. The word "Linux" and comparative claims appear ONLY in README;
   everywhere else: "the reference kernel", "reference shape", with
   data. No "better than" comparatives anywhere — design intent +
   measured numbers.
4. Every architectural advantage lands in rust-native-register.md
   WITH measured evidence in the same change; every divergence in
   design-divergences.md; every safety property in the ledger.
5. Data pages keep only the LATEST reading — no best-of-N, no
   cherry-picked runs; a worse number is reported as the regression
   signal it is.

Review for:
- [ ] Any coined term in the diff? Replace or define at first use.
- [ ] "Linux"/comparatives outside README?
- [ ] Register/ledger/divergence entries updated with numbers in the
      same change?
- [ ] Only latest readings in data pages?

## 13. Host operations (the harness environment)

Rules:
1. `pgrep -f <pattern>` matches its OWN command line — a waiter loop
   testing `pgrep -f X` never exits, and a `pkill -f X` can self-kill.
   Use `pgrep -x` (mind the 15-char comm truncation) or ps+grep.
2. `pkill qemu` is forbidden; kill only PIDs you started, mapped
   back to your worktree via /proc/PID/cwd.
3. /tmp filling kills everything (ENOSPC with silent empty outputs);
   the recovery is a zero-output rm of the filling files. Gate-image
   scratch is deleted after use.
4. Background chains avoid `cd X && A & B` forms (the cd leaks into
   B); background work goes through a script file.
5. Backticks inside double-quoted commit messages execute as command
   substitution (two commit messages lost words this way) — write
   messages via -F file for anything with markup.
6. Foreign QEMUs are other lanes' work: the perf gate refuses at 2+
   foreign instances; wait for the fleet to drain rather than killing
   other lanes' boots. Stale instances whose owning driver is gone
   (verify: no live driver process, cwd maps to a finished campaign)
   are cleaned by the patrol.
7. Quota-death protocol: no quota → run the full test daemon; quota
   back → aggregate status, stop the daemon, resume lanes.
8. `grep -F` takes its pattern literally: the `[x]yz` self-exclusion
   trick does not work with it. A gate script's
   `ps | grep -F "[r]ootfs-suite.img"` matched nothing and the suite
   step waited for its timeout (2026-12-12). Use plain `grep` for such
   patterns.
9. The unit-test guest halts but its QEMU does not exit;
   `scripts/test/run.sh` reads the verdict from the log and relies on
   `timeout`. A driver that raises `MAKETEST_TIMEOUT` ends the VM
   itself, by the PID it started, once the log carries the verdict.
10. A pattern matched against the command line of every process also
   names the shell that carries it: `ps | grep qemu...irqstack/run`
   killed the tool's own shell (2026-12-12, twice). Compare the
   command name as a field (`ps -eo pid=,comm=,args=` with
   `$2 ~ /^qemu-system/`), or keep the pattern out of the line being
   matched.
11. No heavy host I/O while a boot is taken: building a 1.2 GiB image
   next to an OH boot cost the boot its machine-protocol greeting (the
   driver's QMP read timed out) and the guest a minute of standstill
    (2026-12-12). Rerun such a boot alone before reading anything into
    it.
12. A boot driver times the guest from the kernel's first line, not
    from the launch, and sets a boot whose machine started late apart
    from its statistics. With other machines loading the host's disk, 8
    boots of 17 started their machine 12 to 26 s after the launch (the
    process in D state on `folio_wait_bit_common`, reading its own
    files); judged by wall time they looked like guests frozen at
    0.42 s until a key was pressed (2026-12-13).
13. Two pbench boards are compared when their null-call and
    `clock_gettime` rows are equal, and a board is never its own
    verdict. With other machines on the host every row of a board
    moves together, by 20 to 60 percent: two kernels that differ by
    26 lines in `net/netlink.rs` read 0.090 and 0.150 µs for the
    pinned process ping-pong, and the null call 0.050 and 0.070 on the
    same two boards (2026-12-15). The bisect between two kernels whose
    boards are read one at a time names the board that ran under
    load. And a row whose two tasks can land on two CPUs depends on
    where they landed: with one other process busy on a two-CPU guest
    the pipe ping-pong reads 0.200 µs and with both CPUs free 0.301,
    on the same kernel.
14. The unit-suite images are run from a copy in tmpfs. On the host's
    system disk the x86_64 suite image stalls its block requests about
    once in four runs; the guest's journal aborts with EIO and five
    file-system tests fail (2026-12-13, and again in a gate on
    2026-12-18). From `/tmp` the suite has been clean in every run.
15. A unit test that does not need one architecture lives in a module
    declared for every architecture. Two tests added to the x86_64-only
    module `segv_forensics_lock` on 2026-12-18 compiled nowhere else:
    the riscv64 and aarch64 suites of the gate failed in the build. The
    unit suite of one architecture is not the build of the others.
16. A change to how the tests are run (the scan runner, an image, the
    arguments a test gets) is gated like a kernel change: the full
    list once, class by class against the last accepted run, before it
    is committed. A few tests run alone show that the change does what
    it was meant to do and nothing about what it does to the rest.
    Incident (2026-12-18, `scripts/test/ltpscan/ltpscan.c`): a runtime
    factor of 0.08 was committed after three tests had been run alone;
    the first full run showed three tests that declare 10 s to 12 s
    ending TBROK with "Runtime not set!" (the product is an integer and
    was 0) and nine still over the clock.
17. A gate runs on a tree that nobody edits while it runs. The gate
    script builds from the working tree in its later steps (the suites
    of the three architectures, the release kernel the performance
    tiers boot), so a file written into the tree after the gate began
    is in kernels that the log names by the commit the gate started
    with. Incident (2026-12-24): the change of a pty ioctl meant for
    the next round was written into `kernel/src/fs/pty.rs`,
    `kernel/src/tests/mod.rs` and a new test module three minutes after
    the gate of the round began. The tree was restored before the first
    build that followed, and the suite logs of the architectures built
    before hold no line of the change. A change meant for later is
    prepared as a patch under `run/next/` and applied when the gate has
    ended.

Review for:
- [ ] Any new waiter/pkill with a self-matching pattern?
- [ ] Suite images read from a copy in /tmp? A new test module declared
      without an architecture condition unless it needs one (rules 14,
      15)? A change to the runner, an image or a test's arguments run
      once over the full list against the last accepted run (rule 16)?
- [ ] Boards compared: null-call and clock_gettime rows equal on both
      sides, more than one board each, in one time window?
- [ ] Any host scratch left to accumulate in /tmp?
- [ ] Background chains with cd-leak forms?
- [ ] Commit messages with markup written inline instead of -F?
- [ ] Any `-F` grep carrying a bracketed pattern? Any suite driver that
      leaves its VM to a timeout?
- [ ] Any process lookup whose pattern matches the shell running it?
- [ ] Heavy host I/O during a boot that is being judged?
- [ ] A gate running on this worktree: no tracked file edited until it
      has ended (rule 17)?

## 14. Maintenance protocol

- This document is append-mostly. A merged round that closes a new
  bug class adds the class to the relevant section with its incident
  citation and checklist item(s), in the same change (same discipline
  as the safety-and-performance ledger).
- Rules are retired only when the class is structurally impossible
  (say so in the entry; keep the history line).
- Conflicts between this document and AGENTS.md resolve in favor of
  AGENTS.md (policy) with this document carrying the technical detail.
- Reviewers: walk sections 1–6 for kernel diffs; 7–9 for anything
  touching hot paths or diagnostics; 10–13 for infrastructure and
  tooling diffs.
