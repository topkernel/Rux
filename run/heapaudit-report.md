# Heap allocator audit — overlapping-allocation / lying-slot family (P0 static lane)

Worktree: `/home/william/rux-agents/heapaudit`, branch `heapaudit`, based on
origin/main `888da87d7` (fetched 2026-11-29). Pure static audit + history; no
QEMU was booted in this lane. Fixes carry host-side offline proof in the
verify crate (`kernel/verify`, `cargo test`, no QEMU).

## 0. Serving map (what actually backs the OH-boot objects)

The GlobalAlloc surface is `GLOBAL_COMBINED: CombinedAllocator`
(`kernel/src/mm/buddy_allocator.rs:1104`). One allocation can traverse up to
THREE layers, and the routing decides which corruption surface a BTreeMap
node actually sits on:

1. `combined_alloc` (`buddy_allocator.rs:1695`): `size <= 4096 && align <= 8
   && slab initialized` -> **static slab** (`kernel/src/mm/slab.rs`,
   fixed 16 MiB region carved AFTER the buddy heap window,
   `lib.rs:324`, `layout.rs:38`; `effective_static_regions` returns
   DEFAULT_SLAB_SIZE or 0, never more).
2. If kmalloc fails (region exhausted) -> `HEAP_ALLOCATOR.alloc` ->
   **small_alloc** packed pages (`kernel/src/mm/small_alloc.rs`, 8 classes
   8..1024, one buddy page per class grid).
3. Else -> **buddy** (`kernel/src/mm/buddy_allocator.rs`, metadata out-of-band
   in a 2 MiB .bss `MetaArray`, single irqsave lock).

So on the OH boot (slab initialized before SMP start) the audited BTreeMap
nodes are SLAB objects, not small_alloc objects:

| Object | size | layer | cache / class |
|---|---|---|---|
| `USER_KEYRINGS` BTreeMap<u32,(u32,u32)> LeafNode | 144 B | slab | cache-256 (16/page) |
| same, InternalNode (+12 children ptrs) | 240 B | slab | cache-256 (15/page) |
| `KEYS` BTreeMap<u32,Key> leaf (Key ~104 B) | ~1200 B | slab | cache-2048 (1/page) |
| ext4 delalloc-shape BTreeMap<u64,(u64,u64)> leaf | 280 B | slab | cache-512 |
| small_alloc class-256 pages | 256 B | small_alloc | 15 objs/page, first_off 256 |

**Adjacency conclusion**: a USER_KEYRINGS tree mixes leaf (144 B) and
internal (240 B) nodes with every other 129..256-byte allocation in the
kernel (Vec/String growth buffers — the timer "129..256-byte buffer
reallocated" family, "WORK"-tagged c256 records) in the SAME slab pages.
A LeafNode's first qword is `parent` (Rust alloc btree layout: parent,
parent_idx, len, keys, vals) — so an adjacent-object overflow's first
overflowing bytes land exactly on `parent`/`parent_idx`. That is the
fingerprint the OH capture shows (cycled parent links, `0xf8` wild value),
and it is produced by ANY of: (a) a lying slot (two owners of one object),
(b) an adjacent-object write overflow, (c) a stale-owner write into a reused
node. The allocator audit closed (a); (b)/(c) need caller-side producers —
see the dynamic-lane handoff.

## 1. Findings

Severity: CONFIRMED = code path provably yields overlapping/alien writes;
SUSPECT = real window, needs a producer or dynamic confirmation; CLEARED =
audited, guard chain holds.

### F1 CONFIRMED (fixed) — lying slot: double/foreign free accepted on partially-free pages in BOTH packed layers

- `kernel/src/mm/slab.rs` `SlabCache::free` (pre-fix) checked only the
  completely-empty boundary (`free_objects >= total_objects`); a double free
  of a valid slot on a partially-free slab linked the slot twice, cycling
  the freelist (`mem[obj]=head` self-loop). Two subsequent allocs return the
  SAME pointer -> two live owners -> cross-object writes with BTreeMap
  parent links as first casualties.
- `kernel/src/mm/small_alloc.rs` — the module comment itself documented the
  same hole ("Double frees of a VALID slot corrupt the page freelist exactly
  as they did before (silently for partially-free pages...)"). The magazine
  "only defers the moment": a deferred double free parks TWICE and both
  entries flush through `flush_batch`, reproducing the identical cycle.
- This is the "lying slot 前科" class: a slot marked free while still in
  use (or handed out while still linked), with detection only at the
  full-page boundary.
- Exploitability under the OH load shape: keyctl storms do
  BTreeMap insert/remove/clone at high rate across CPUs; any one stale
  pointer (UAF via the documented teardown races, or a caller double-free)
  silently becomes a live alias. The allocator had no per-slot state, so
  the corruption was invisible until the tree repair loop wedged.
- FIX (landed): out-of-band per-page IN-USE bitmaps, checked at both
  transitions under the existing class/cache locks:
  - slab: `kernel/src/mm/slab.rs:429-499` (table + counters),
    `:232-244` (alloc arm: set-bit on handout = freelist contained a live
    slot -> retire slab, taint, `GUARD_ALLOC_COLLIDE`), `:315-325` (free
    arm: clear-bit on free = double/foreign free -> refuse, taint,
    `GUARD_REFUSED`), `:398-401` (page-create clears bits).
  - small_alloc: `kernel/src/mm/small_alloc.rs:66-112` (table + counters,
    capped at 16384 pages = 64 MiB of slab pages, beyond that degrades to
    old behavior counted by `GUARD_SKIPPED`), `:553-572` (alloc arm, retire
    on collision), `:615-623` (fresh-page arm), `:842-855` (free arm).
  - Magazine fast paths are UNTOUCHED (pop/push never touch bits — zero
    fast-path cost); the deferred-free invariant is preserved: a
    magazine-resident free keeps its bit SET until flush, which is exactly
    what makes the deferred double free refuse at flush time.
  - Invariant now enforced: slot in freelist <=> bit clear; slot handed out
    <=> bit set. Both writes happen under the class/cache lock that already
    serialized the freelist, so no new synchronization is introduced.
- OFFLINE PROOF: `kernel/verify/src/mm/dfguard_test.rs` (host cargo test,
  no QEMU):
  - `unguarded_double_free_yields_overlapping_allocation` — reproduces the
    mechanism on the copied pre-fix model: double free accepted, next two
    allocations return the same slot (INV-HEAPAUDIT-1).
  - `guarded_double_free_is_refused_no_overlap` (INV-HEAPAUDIT-2),
    `guarded_alloc_detects_preexisting_cycle` (INV-HEAPAUDIT-3: even a
    freelist already cycled cannot hand a live slot twice — second pop
    retires, collision counted).
  - `guarded_model_matches_owner_oracle` proptest (INV-HEAPAUDIT-4): over
    random op sequences the guarded model never hands a live slot and
    refuses exactly the frees of non-owned slots.
  - geometry proptests INV-HEAPAUDIT-5/6 (grids fit pages; grids fit the
    guard word budget 512).
  - Result: 1154/1154 verify tests pass (1148 pre-existing + 6 new).

### F2 CONFIRMED (forensic gap, fixed) — the slab region had NO span probe: scribble forensics mis-resolved

`small_alloc::object_span` covers small_alloc pages only;
`BuddyAllocator::buddy_block_span` covers the buddy heap only. The 16 MiB
static slab region — which holds EVERY small Rust allocation on a normal
boot — resolved to "no live allocator span" in both probes. The
scribble-hunt's lock-page face ("no live allocator span", wild 0xf8) is
exactly this: if the scribbled lock lived in a slab-resident object, the
hunt had no way to know.

FIX (landed): `slab::slab_region_span(addr) -> (obj_base, obj_size,
cache_idx)` (`kernel/src/mm/slab.rs:837-870`) over a torn-tolerant header
probe edge `edges::slab_header_probe` (`kernel/src/mm/unsafe.rs:146`,
INV-MM-4 probe arm), wired into BOTH deadlock-printer resolvers in
`kernel/src/sync/spinlock.rs:692` and `:804` (between object_span and
buddy_block_span). Future lock-scribble captures name slab objects.

### F3 CLEARED — buddy free-path guard chain

Audited end to end: double free refused via the per-page `free_bits` bitmap
(R9-14/R17-A3, `buddy_allocator.rs:647-659`); interior/offset frees refused
via the R21-3 block-alignment check (`:1062`); oversized allocs fail with
null instead of undersized MAX_ORDER blocks (R75, `:526-532`, `:744-753` —
that WAS a real lying-slot producer historically: a 64 MB Vec got a 16 MB
block and overwrote 48 MB of neighbors; fix verified complete). The
bmp_clear -> free_page_raw reclaim window is accidentally safe: a stale free
landing there reaches `free_blocks`, and either the page is still
buddy-allocated (the later legitimate reclaim free is then bitmap-refused as
a double free, leaving the page owned exactly once) or already freed
(bitmap double-free refuse). NET_PAGES accounting is not disturbed.

### F4 CLEARED — cross-CPU publication ("slot-vs-qword 发布一致性")

Two separate things were conflated in the mission memory; both audited:

- The DOCUMENTED open hole (`docs/test/lmbench-report.md:483`) is the
  SCHEDULER's pick/publish: the per-cpu current SLOT names a task while its
  qword claim still names another cpu (stranded workers mid-critical-
  section). That is a scheduler-lane hole, NOT an allocator hole — handed
  to the dynamic lane as context (a task stranded mid-BTreeMap-mutation
  while holding the KEYS lock produces the lock-convoy face, not
  corruption).
- The ALLOCATOR publication chain: slab/small_alloc/buddy metadata moves
  are serialized by their locks; `Spinlock` acquire is an Acquire CAS and
  unlock a Release store (`kernel/src/sync/spinlock.rs:844`, `:880`), so
  cross-lock handoffs (class lock -> buddy lock -> new class lock on page
  recycle) form a transitive happens-before through the buddy lock. The
  slab/small_alloc page-routing bitmaps use AcqRel/Acquire. The freelist
  link lives INSIDE the free slot (first u16) and both its write and its
  read happen under the same lock that owns the slot state — there is no
  unlocked consumer of slot+payload pairs (the magazine screen and
  `free()`'s peek read headers without the lock but every decision is
  re-validated under the lock at flush time, and diagnostic readers are
  documented torn-tolerant). No weak-ordering window found.

### F5 SUSPECT (residual, pre-existing, bounded) — cpu_id()/ti_cpu divergence two-CPU-same-magazine-row window

The r8final family: if the scheduler's residual divergence windows let two
CPUs touch one magazine row, the len-cap heal (`small_alloc.rs:727-686`)
keeps indices safe, and a same-cell racing double-push does not duplicate an
entry (both write the same cell; `len` overflow is healed and counted in
`MAG_ALIAS_EVENTS`). But a push racing a pop can in principle park a stale
entry. This is pre-existing, counted (`MAG_ALIAS_EVENTS`,
`REENTRY_EVENTS`), and the new flush-time bit guard turns any stale entry
that WOULD have double-handed a slot into a loud `GUARD_REFUSED`/retire.
Instrumentation for conviction is in the handoff (§4).

### F6 SUSPECT (caller-side, out of allocator scope) — adjacent-object overflow producers into cache-256

Safe Rust cannot overflow an object unless the allocator lies about size
(audited: slab `find_cache_index` rounds UP, object arrays fit pages
exactly; small_alloc class >= size, stride = class, grid fits page; buddy
order >= size post-R75). So an adjacent write into a btree node's parent
field needs an UNSAFE-side producer writing past an object end, or a
stale-owner write after reuse. Known former producer: the schedtrace park
diagnostic's wild store into RecvQueue.charge (fixed in scribble-hunt,
made lock-free — a04118a54). Whether another remains is exactly what the
dynamic lane's guard + span probe will name: with F1's bitmap, an overlap
produced by (a) is refused+counted; an overflow (b) leaves `GUARD_*` zero
and the scribble lands in a now-named slab object — the pair
(GUARD_REFUSED==0 AND fresh scribbles) convicts class (b)/(c) producers.

### F7 CLEARED — routing/reclaim edge cases

Audited without finding overlap paths: stale-`ci_guess` free routing
(peek unlocked, screen re-reads under preempt window, flush re-validates
`hdr.cls == ci` under the ci lock — a cross-class consume taints and
refuses); magazine reclaim-block invariant (a magazine-resident entry keeps
its page's `free_count` short of full, so no page with pending magazine
frees can be reclaimed or re-created under a parked entry — airtight
including the r8final wholesale-drop path, whose dropped entries leak their
pages' reclaim instead); deferred_free pool (ring, lock-held copies,
drain routes never re-defer, INV-MM-8); CombinedAllocator realloc (NO
override exists, so the default trait impl uses the slab-aware
alloc/dealloc — a slab-resident Vec growth is routed correctly);
`dealloc_direct` slab-region-first routing; kfree's O(1) header route plus
validated linear fallback (cross-cache frees impossible via the
`object_size` equality check).

## 2. History verification (lying-slot heritage)

- R9-14/R17-A (buddy double-free tripwire + per-page bitmap, "the heap
  analog of the zone OnFreelist bug"): fix is COMPLETE for the buddy layer
  — `free_bits` is authoritative, merge loop consults leader meta +
  bitmap, refuse paths taint and count (`FREE_REFUSED`/`REFUSED_RING`).
  The packed layers (slab, small_alloc) were NOT covered by it — that gap
  is F1 and is now closed.
- R75 (oversized-alloc clamp): complete (alloc rejects `order > MAX_ORDER`,
  dealloc mirrors with FR_ORDER_TOO_BIG).
- R21-3 (interior-pointer frees): complete on the GlobalAlloc path;
  `free_page_raw` is order-0 only (trivially aligned).
- "Lying-slot heal 前科" (393c04cf8 — "delete the aged arm of the wake-side
  lying-slot heal"): that was the SCHEDULER wake-slot heal, removed as
  faulty; the underlying scheduler slot/truth machinery is the scheduler
  lane's live hunt (the slot-vs-qword hole, F4), untouched here.
- alloc-crash r12-16 / oh allocator-freeze lb260/261 (walk-cycle caps):
  present and bounded (8192-step caps in both freelist walks +
  `walk_cycles` counters).

## 3. Gates run in this lane (all offline)

- `PLATFORM=x86_64 make build` rc=0 (bzImage 21.9 MB).
- `rm build/.config && make build` (default arch) rc=0.
- `PLATFORM=aarch64 make build` rc=0; `PLATFORM=riscv64 make build` rc=0.
- `kernel/verify` host suite: 1154/1154 (6 new tests; no QEMU).
- `scripts/gate_unsafe_mainline.py` rc=0 (new unsafe = the one INV-MM-4
  probe edge inside the audited mm unsafe.rs).
- NOT run here (needs a QEMU boot — the live capture owns the machine):
  `make test` and any boot. The merge gate must run them. riscv64 .bss
  grew ~1.25 MiB (guard tables); image stays well under the
  KERNEL_HEAP_PHYS fatal check (32 MiB headroom at load 0x80200000).

## 4. Dynamic-lane handoff (probe design, zero new cmdline surface)

The guards are always-on with per-layer counters — the next OH boot
convicts by itself:

1. **Overlap class (F1)**: if the wedge reproduces WITH the fix, check
   `GUARD_REFUSED` (slab: `mm::GUARD_REFUSED`; small_alloc:
   `small_alloc::GUARD_REFUSED`) and `GUARD_ALLOC_COLLIDE` x2. Nonzero =
   a real lying-slot producer exists; the taint stamp names the boot.
   Add a one-line census print of the four counters next to
   `small_alloc::census_line` / `slab_stats` if serial evidence is needed.
2. **Overflow class (F6)**: `GUARD_*` all zero AND the wedge still
   reproduces => an adjacent/stale writer. The new
   `LOCK-OBJ: slab c<idx>-<size> base=0x...` line in every deadlock dump
   names the exact object and its cache; walk its cache-neighbors
   (`slab_region_span(base-1)` down / `+size` up) and dump the FIRST 6
   words of each neighbor (the spinlock.rs dump already prints object
   words) — the writer type falls out of the neighbor's content.
3. **Magazine divergence (F5)**: existing `MAG_ALIAS_EVENTS` /
   `REENTRY_EVENTS` / `walk_cycles` — all zero on a healthy boot; any
   nonzero during the storm window names the divergence producer for the
   scheduler lane.
4. **Suggested second repro (offline-friendly)**: a guest probe that
   hammers KEYCTL join/invalidate on 150+ threads (the storm shape) plus
   `KEYCTL_READ` on foreign rings; run it on the guarded kernel —
   `GUARD_REFUSED` becomes the producer detector.
