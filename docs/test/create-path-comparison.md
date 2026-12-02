# Why the reference create is fast — a function-by-function comparison

Question (user directive, 2026-12-02): don't invent schemes — compare
against the reference implementation directly and explain why its
create is fast. Measured anchor: reference ext4 open(O_CREAT) ≈ 5 µs;
Rux after the 2026-12 rounds ≈ 127 µs/op (3000-file staged probe,
0.380 s wall; was 223-233 µs before the htree/O_TRUNC/ratchet rounds).
The 300 Hz tick profile of the current kernel shows NO sample-level
hotspot — the top work function captures 13 samples of ~1500. The gap
is the NUMBER of operations per create, and that number is decided by
structure, not tuning.

## The reference chain (fs/namei.c → fs/ext4/namei.c → ialloc.c)

`open(O_CREAT)` VFS path: get_unused_fd → path_openat → do_last →
lookup_open (dcache hit on the parent, negative dentry check) →
vfs_create → ext4_create → finish_open → may_open → (O_TRUNC:
do_truncate → notify_change) → fd_install. Timestamps: current_time()
once per inode update, coarse granular clock (no per-read ratchet).

`ext4_create` (namei.c:2667): dquot_initialize(dir) (no-op without
quota) → `ext4_new_inode_start_handle` (= __ext4_new_inode with a
pre-reserved credit count) → set i_op/i_fop pointers → ext4_add_nondir
→ ext4_journal_stop. That is the WHOLE function.

`__ext4_new_inode` (ialloc.c:1001): slab-alloc the VFS inode →
find_group_orlov (cached group stats) → `ext4_read_inode_bitmap` (one
page-cache lookup, the bh stays pinned) → find free bit →
`ext4_mark_inode_used` (set bit in the PINNED bh; decrement the group
desc fields IN THE PINNED desc bh; ext4_handle_dirty_metadata — mark
dirty, no write) → init the memory inode in place (memset i_data,
flags, times) → ext4_mark_inode_dirty (hook the jbd2 jh; the raw on-disk
bytes are written INTO the inode-table bh at journal commit time —
there is NO read-inode/write-inode pair). Block count: bitmap bh + desc
bh + table bh = three page-cache touches, edits in place.

`__ext4_add_entry` → dx probe (bh lookups, edits in place) →
add_dirent_to_buf → insert into the PINNED leaf bh → ext4_handle_dirty_
dirblock (csum + mark dirty). Block count: root + leaf = two touches.

jbd2 per-op work: `jbd2_journal_dirty_metadata` = attach the bh to the
transaction's dirty list (a few list ops under the journal state lock).
NO journal-area writes, NO per-block publication tracking, NO sync.
The commit runs in kjournald2 five seconds later, asynchronously.

Total per create: ~4 buffer-head page-cache touches edited in place +
a slab alloc + handle credit arithmetic + dentry instantiate. Every
expensive thing (device writes, checksums, list walking) is deferred to
kjournald2 or to writeback.

## The Rux chain (fs/vfs.rs file_open → fs/ext4/namei.rs)

Same VFS shape (path_lookup → call_create → File::new → fd_install).
Inside ext4_create_inner, the per-create work:

| step | Rux | reference | delta |
|---|---|---|---|
| serialization | EXT4_BIG_LOCK + ENTRY_MUTEX (global) | per-inode i_rwsem + jbd2 handle | global lock |
| journal bracket | jbd2_journal_start/stop + trace/fsw notes + pre-capture + lazy checks | handle credit alloc/return | Rux ≈ 5-10 µs |
| group pick | find_group_orlov (same shape) | same | — |
| inode bitmap | read_block_to_vec (bread + 4 K clone) → find bit → mark → write_inode_bitmap (4 K copy back) | find bit in the PINNED bh, in place | clone + copy per block |
| group desc | in-memory copy + with_block_deferred_mut write ×2 (free count, itable_unused) | edit pinned desc bh in place | extra write pass |
| inode init | build Ext4InodeOnDisk → write_inode_disk (bread + 4 K clone of the table block → in-place memcpy → dirty → journal register) | init the VFS inode in memory; mark_inode_dirty writes raw bytes into the table bh at commit | Rux re-reads/re-writes; reference never touches the table on the create path |
| dir insert | dir_blocks_purge → dx probe (read_block_to_vec ×2-3: root + leaf, 4 K clones) → insert into a leaf Vec → dir_block_seal → write_block_from_vec (4 K copy + publication defer) | dx probe in pinned bhs → insert in place → mark dirty | 3 clones + a full-block copy + publication defer |
| metadata journaling | jbd2_journal_dirty_metadata → BTreeMap<block,kind> insert (alloc per block, 7 per create) | jh attach to the txn list | alloc + tree per block |
| publication | defer_entry_publication per written block + publication_batch_drain at the journal stop | does not exist | whole machinery |
| VFS tail | dentry Arc ×2 + File::new Arc + registry + fdtable lock | d_add + fd_install | similar |

Measured post-fix segments (openpath stages, 47 sequences): resolve 3,
lookup+create callback 61-71, dentry+inotify 6-7, File::new 2,
ops+open+O_TRUNC setattr 62→(fixed) ~2, fd install 3.

## Why the reference wins — three structural properties

1. **Buffer heads are the working set.** The reference never copies a
   block: it pins the bh, edits bytes in place, marks dirty. Every
   expensive consequence (write-back, checksum, journal copy) happens
   later in bulk (kjournald2/writeback). Rux's read-modify-write-Vec
   pattern adds per block: a hash lookup + a 4 K clone + an allocation
   + a 4 K copy-back + a hash insert — five operations where the
   reference has one edit.
2. **The journal is credit accounting, not a data path.** Reference
   per-op jbd2 work = handle credits + jh list hookup; kjournald2 owns
   everything else. Rux's per-op work = BTreeMap registration ×7 +
   publication defer/drain + lazy-commit checks + the bracket — and
   because the lazy gate never fires in a create loop (the keyed dirty
   map holds ~7 distinct blocks forever), all of it is dead weight on
   every op.
3. **No global lock.** The reference serializes per-inode (i_rwsem)
   and per-group; the EXT4_BIG_LOCK makes every create pay for a lock
   that no parallel create actually needs (ENTRY_MUTEX already
   serializes entry mutation).

## The reference-shaped delta order (replaces the earlier lever list)

1. In-place buffer-head edits on the create path (dx probe reads, leaf
   insert, bitmap/desc updates): drops five clone/copy operations per
   block touch. Convert read_block_to_vec/mutate/write_block_from_vec
   sites that hold no cross-block invariants to bread +
   edges::bh_data_mut + bh_set_state_bit(dirty).
2. True journaling (the per-op registration/publication chain removal
   with interval/capacity commits — the commit thread and handover
   already exist from the kjournald round).
3. EXT4_BIG_LOCK narrowing (per-directory or per-group serialization;
   ENTRY_MUTEX already covers the entry-mutation invariant).

Profile note (300 Hz, bootsample, clean-feature build, 10 k creates):
the current kernel has no sample-level hotspot — top self-sample 13
(apic delay_ms, boot phase). Every create-path function carries 1-2
samples. The measurement agrees with the structural reading: the
remaining cost is operation count.
