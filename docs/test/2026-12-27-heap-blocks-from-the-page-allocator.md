A block the kernel heap had no contiguous room for came from nowhere: a UDP datagram under the socket table lock panicked the kernel

Date: 2026-12-27. Worktree `irqstack` (branch `heap-blocks`, on the exec
image in pieces), five commits on main `bc473b51c`: `3ba608427` (the
blocks), `420a24445` (the UDP receive path), `cbb21a962` (the census
print), `2ba2adf9c` (the pointer screens), `5460dd13b` (the zone lock).
Class: an allocation that must not fail taken where its failure is a
panic, in a heap that cannot be kept unfragmented.

## Verdict

**The kernel heap is a fixed region of one gigabyte under a buddy
allocator, and nothing in it moves. Under load its free memory ends up
in pieces, and then every allocation above the largest block fails with
most of the heap, and all of the rest of memory, free.** In the soak
the heap had 122 MB free and no block above 32 KB at 162 s, 218 MB free
and no block above 32 KB at 210 s. The first consumer to die was the
receive path of UDP, which copies every datagram into one block under
the socket table lock with the interrupts off: there a failed allocation
reaches the allocation error path with nowhere to go but a panic. Two
boots of the soak on the kernel with the exec image in pieces ended
exactly there, on a 38 KB and a 58 KB datagram.

The reference has no such class. Its kmalloc above the slab's largest
object is an allocation of the page allocator, which reclaims and
compacts; its socket buffers are allocated before the queue lock is
taken, and a datagram whose buffer cannot be allocated is dropped at the
driver.

Three layers, one per defect:

1. **A block the heap cannot give comes from the page allocator.** A
   layout the slab does not take (more than 4096 bytes, or an alignment
   above 8) that the heap has no contiguous block for is taken from the
   page allocator (`alloc_pages` without waiting: the caller may hold a
   lock), through the kernel's linear mapping, before the heap's own
   reclaim (that frees page-sized pieces, which do not join into such a
   block). The first frame of the block carries the page type
   `PageBlock`; that is what tells its free apart from a pointer that
   belongs to nobody, and the type is back to Normal before the block is
   returned. Layouts the slab takes never come here: a page for a small
   object is many times its size, and the heap's reclaim is their way
   out. The census of an allocation failure prints the live blocks and
   the count taken since boot.
2. **The UDP receive path allocates nothing under the socket table
   lock.** The copy of the datagram is made before the lock and
   fallibly; a datagram with no memory for its copy is dropped and
   recorded (`net:pkt_drop`, layer 2, reason 9). The ring of the receive
   queue is reserved, fallibly, when the socket is made, and the queue
   holds at most 128 datagrams whatever their size (the reference bounds
   the count the same way through the bytes: every datagram costs at
   least its skb against `sk_rcvbuf`). The allocation of an skb head is
   fallible: `alloc_skb` answers None and its callers their ENOMEM,
   where the `alloc` of the alloc crate would have handed the failure to
   the allocation error path (the send path builds its skb under the
   same lock).
3. **The zone lock is taken with the interrupts saved.** With (1) the
   NetRx softirq takes that lock; a softirq that `irq_exit` runs inline
   (twenty milliseconds without a softirq window on a CPU, the
   starvation bound) lands on whatever section that CPU is in, and on a
   CPU holding the zone lock it waits for itself forever. The reference
   takes `zone->lock` with `spin_lock_irqsave`.

And the census print of an allocation failure, some twenty lines through
the raw console with the interrupts off, prints for the first eight
failures and then once in five seconds (on the fragmented heap the soak
had about one failure a second).

In the soak on the kernel with all five, the page allocator gave the
heap 20795 blocks in the first 155 s (about 134 a second; 29 live, 4.0
MB, at that moment) and 39089 in the first 250 s: allocations that on
the kernel before failed.

## How it was found

The first run of the 72-hour soak lost every boot to the exec image in
one block (the report of the same day,
`2026-12-27-exec-image-in-pieces.md`). With that fixed
(`run/soak72-k6-pieces/`), the first boot reached its heartbeat at 93.4
s and ended at 162 s:

```
ALLOCTHROW size=37826 align=1 comm=soak:udp pid=518
ALLOCTHROW heap: size=999424K free=122384K blocks[o0..]=17824 1263 324 1113 0 0 0 0
...
PANIC: Allocation error: Layout { size: 37826, align: 1 (1 << 0) }
```

The second ended at 210 s on `size=57910 comm=soak:udp`, with 218 MB
free and `blocks[o0..]=16580 13066 2697 137 0 0 0 0` after 363 passes
of the heap's reclaim (260 rounds, 276480 objects freed). The heap's
reclaim frees dentries and inodes, page-sized pieces that do not join
into a 64 KB block; and the failing allocation ran with the interrupts
off, under `UDP_TABLE_LOCK`, where the error path of the allocator has
no task to kill.

## The changes

- `kernel/src/mm/page_block.rs` (new): `alloc` (a block of the layout's
  order from the page allocator, the type on its first frame),
  `free` (the block back, false for a pointer that is not one),
  `holds` (whether a byte lies in such a block: the type on the first
  frame, at most sixteen frames below, and the block's order) and the
  three counts. `combined_alloc` asks for it when the fast path and the
  slab have nothing for a layout the slab does not take;
  `dealloc_direct` and `dealloc_untracked` hand a pointer outside the
  heap and the slab to it. `PageType::PageBlock` in `page_desc.rs`.
- `kernel/src/net/udp.rs`: `UdpPacket::copy_of` (fallible) called before
  the table lock in `udp_rcv` and `udp_rcv6`; `UDP_RCVBUF_PACKETS`, the
  reservation in `udp_socket_alloc`. `kernel/src/net/unsafe.rs`:
  `alloc_raw` through `GlobalAlloc::alloc`. `kernel/src/trace/mod.rs`:
  reason 9 of `net:pkt_drop`.
- `kernel/src/lib.rs`: the census print rate; the page block line.
- `kernel/src/arch/unsafe.rs` (the R64 screen and the task class of the
  context switch) and `kernel/src/process/task.rs` (the stack bottom
  screen of `free_kernel_stack`): a block of the page allocator is a
  legitimate class.
- `kernel/src/mm/zone.rs`: the five places that take the zone lock save
  and restore the interrupts.

## Verification

- **Unit tests** (`kernel/src/tests/page_block.rs`, the group
  `page-block`, eleven rows). The setup makes the state for real: it
  takes every block of the heap that could hold 64 KB through the
  buddy's own allocation (half of the heap's free memory stays in the
  lower orders) and gives them back at the end. With no large block in
  the heap: blocks of 64 KB, of a megabyte and aligned to a word come
  from the page allocator (the counts around each step, the frame
  marked, outside the heap and the slab); the free returns the block; a
  growth past the block moves it to a new one of 128 KB; a small object
  still comes from the heap; the three free paths return the block; a
  second free is refused; a pointer of the heap is not taken for one; a
  block is told from its inside and a kernel static and zero are not.
  Two rows failed in one boot and passed in another until every row
  drained the heap again first: the kernel's own frees give the heap
  large blocks back while the rows run.
- **The suites**: x86_64 3719 of 3719 on the tree of the five commits;
  riscv64 and aarch64 carry the group too (the numbers of the landing
  tree are in the merge gate).
- **The soak, the same workload** (the OH image, the kernel of each
  step):
  - the tree with the blocks alone and the UDP change, at 118 s:
    `R64-BAD-RSP0 task=0xffff888058278000 top=0xffff8881a9748000`, then
    a fault in the report of an entry from user mode on another stack,
    a panic (see "Found on the way").
  - with the pointer screens, three boots in a row at 66 to 134 s:
    `DEADLOCK: spinlock stuck cpu=2 lock=... ra=Zone::free_pages
    locked=0x03` (see "Found on the way"); the nineteen modes of the
    workload read no error at 120 s in each (`trunc` counts its own
    check, a store into a page past the end of a cut file that raises
    SIGBUS, as an error so that it stays visible).
  - with the zone lock too (`run/soak72-hb3/`): 42.9 minutes in one
    boot, no failed allocation, no panic; the page allocator gave the
    heap 430038 blocks by 642 s and 4550595 by the end (305 live,
    13.5 MB); every mode read no error from 60 s to the end apart from
    the five reports of `trunc`; MemFree 1.9 to 2.0 GB at 2167 s and
    2546 s of uptime. The run was stopped by hand to leave the host to
    the merge gate.

## Found on the way

**The screens that tell a kernel pointer from a corrupted one took the
heap window for the whole of the kernel's objects.** The stack slab of
x86_64 carves four stacks out of one 64 KB block; once the heap has
none, the block comes from the page allocator, outside the window. The
R64 screen of the context switch refused such a top, the previous rsp0
stayed, the next entry from user mode landed on another stack, and the
report of that entry (`scribble_foreign_entry`) faulted on the top of
that stack and panicked the kernel: two minutes into the first boot on
the change. Before the change the same moment was a fork that failed
with ENOMEM. `page_block::holds` says whether a byte lies in such a
block; the R64 screen, the stack bottom screen of `free_kernel_stack`
and the heap-or-static class of the context switch take it as a
legitimate class. The address classes of kernel objects are an
invariant of those screens, and a new source of memory has to be
entered in all of them.

**The zone lock was a plain spinlock.** The lock word names the holder
(`cpu + 1`), and the word in the three reports named the waiting CPU
itself; the task dump showed that CPU's count at 0x108 (in a softirq,
eight disables deep). With the blocks from the page allocator the
NetRx softirq takes the zone lock (the socket buffer of a large
datagram, once the heap has no block for it), and `irq_exit` runs a
softirq inline on a CPU that has had no softirq window for twenty
milliseconds, whatever lock that CPU holds. The zone lock now saves the
interrupts. The inline softirq under a held lock stays a hazard for
every other lock a softirq handler takes that a section with the
interrupts on may hold (`UDP_TABLE_LOCK` is taken with them saved; the
others were not audited at the time of the three boots): recorded in
the known issues. The audit of every lock a softirq handler reaches,
the same day, found three more of that kind, each taken plain in one
place of task context: the table of the timers (a read of
`/proc/timer_list`), the entries of an epoll instance (`epoll_ctl`'s
check for a cycle and the rows of its fdinfo) and the cell of a trace
filter (the read-back of its file). They are the next round.

## The merge gate (2026-12-27)

The gate of the landing tree, `5460dd13b` (the exec image in pieces
and the five commits above; `run/gate-hb.log` and `run/gate-hb.d/` of
the worktree, 08:04 to 09:06), against the kernel of main `bc473b51c`
(`run/kernels/bzImage-lm2-dbg` and `-rel`; its LTP list is
`run/ltp-full-lm2.txt`). Every step rc 0.

- **Host checks**: 1158 model tests on the host.
- **Builds**: x86_64 (debug and release), riscv64, aarch64.
- **The minimal rootfs** boots with 2G, 4G and 8G (MemFree 973152,
  2938968 and 7001944 kB); the riscv64 regression boot passes with no
  panic.
- **The suites**: x86_64 3719 of 3719, riscv64 3816 of 3816, aarch64
  3545 of 3545 (twelve more than the tree of the exec image alone on
  each: the ninth row of `file-image` and the eleven of `page-block`).
- **The LTP full list**: 1166 PASS, 148 FAIL, 26 CRASH, 3 TIMEOUT, 3
  EXECFAIL, 2 WARN, 447 TCONF against main's 1167, 147, 26, 3, 3, 1,
  447. One test differs, send02 (PASS on main, FAIL here). Alone on
  each kernel three times right after: PASS six times and six times; a
  flake of the host load (the test differs, in both directions, in
  seven earlier comparisons of the worktree), not a regression.
- **The OH image**, twelve boots: twelve at the lock screen at 8.0 s,
  no crash log written, no fault line. One more machine started 14.4 s
  after its launch (the short soak test was still up on the host) and
  was replaced, by the rule of the series driver.
- **Tier 1**, one quiet board of each kernel (`t1hb`, `t1lm2`), 26
  rows: this tree in band on every row; main's board has one row out,
  `fork_per_s` 0.10 against 0.07 +- 0.01 (the noise row of the host).
  Boot clean on both (one banner, no panic, no OOM, no exit of init).
  This tree against main: syscalls per second 8420 and 8386; census
  TERM 8 and 6, REFUSED 0 and 0; tick 100 and 100 per second on every
  CPU; idle 94.2 and 96.6 percent; context switches 3213 and 3274 per
  second; timer interrupts 459 and 460 per second, the hrtimer softirq
  459 and 460, the RCU softirq 17.5 and 18.1, the network and block
  softirqs 0; page faults 1620 and 1499 per second, page allocations
  1617 and 1496 (rows without a band); reclaim 0.00 and 0.00 per
  second; MemFree 1598 and 1598 MB; null 66 and 64 ns, clock_gettime
  90 and 81 ns, read 390 and 386 ns, write 70 and 72 ns, nanosleep of
  1 ms at the 99th percentile 1.039 and 1.044 ms. No new class of
  kernel line (`PREEMPT-LEAK` 16 and 24, `TERM-DESCHED` 8 and 6).
- **Tier 2**, eight pairs of boards run in turn (main, this; `p1_null`
  and `p1_clock` equal in every pair: 0.050 and 0.060 us), medians of
  the eight medians in us, main and this: p2_ctxsw 0.160 and 0.155;
  p3b_fault_cow 0.621 and 0.601; p4_fork_exec 72.15 and 70.41;
  p4_fork_exit 40.35 and 40.64; p5a_pipe 0.320 and 0.300;
  p5b_dgram_send 0.671 and 0.661; p5c_stream_write 0.341 and 0.331;
  p5c2_stream_send 0.321 and 0.330; p5d_rt_read 0.371 and 0.380;
  p5e_stream_send 0.321 and 0.330; p5f_stream_dwait 0.321 and 0.330;
  p6_stat 0.351 and 0.351; p6_mkdrmdir 41.17 and 44.59; p6_unlink
  11.64 and 12.06; p6_write_fsync 6270 and 6252; p6_read_cached 0.882
  and 0.872; p6_getdents 32.32 and 32.28; p6_append 0.681 and 0.681;
  p6_openclose 0.651 and 0.651; p7_sleep1ms 4.264 and 4.240. Every
  median within 8 percent of main's, the band is 20. The two rows of
  the file system that moved most, `p6_mkdrmdir` and `p6_unlink`, read
  0.97 to 1.19 and 0.85 to 1.20 from pair to pair while main's own
  boards drifted from 38.9 to 42.7 within the thirteen minutes. No
  sample overlapped another virtual machine of the host.

The guarded domains, each by its rows: allocation and reclaim (reclaim
0.00 per second, MemFree 1598 MB, the three fault rows equal at
0.010 us, `p4_fork_exec` and `p4_fork_exit` within 3 percent);
scheduling (TERM 8, REFUSED 0, tick 100 per second, `p2_ctxsw` 0.155
against 0.160 us); the file system hot paths (the eight `p6` rows
above); interrupts (timer interrupts, the three softirqs and the tick
above, no new line class); IPC (`p5a_pipe` 0.300 against 0.320 us, the
datagram and stream rows within 3 percent of their medians); binder
(twelve clean boots of the image, no slow transaction line).

The idle share of the two Tier 1 boards differs by 2.4 points (94.2
against 96.6 percent) and the page fault rate by 8 percent, both
inside their bands and both from one board each; they are recorded
here and not attributed.