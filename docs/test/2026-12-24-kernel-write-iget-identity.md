The writes of the kernel to a file stayed invisible by path once the file had been opened by path: the insert side of one inode per on-disk inode

Date: 2026-12-24, landed 2026-12-27. Worktree `irqstack`, one commit on
main `928b833cb`: `3ef25c132`. Classes: two in-memory inodes for one
on-disk inode (the other face of the defect LTP link05 showed, and the
half its fix leaves open).

## Verdict

**The file's directory entry held one in-memory inode and the inode
cache another.** The log thread writes `/var/log/kmsg` without a file
description: by (filesystem, inode number, offset), and at the end of
its write it refreshes the in-memory inode the inode cache holds under
that number (the coherence tail of the write core, `icache_lookup`).

The first open by path found no cached directory entry. `ext4_iget` read
the on-disk inode into a new inode, as it did on every such miss, and
added it to the cache; the cache already had an inode under that number
(the one the log thread's `create_file` made), so the arrival changed
nothing. The directory entry got the new inode and the open went on
with it. The close of that file called `icache_release` for the number,
found the cache's inode with no holder left, and sent it out of the
cache. From then on every write of the log thread found nothing to
refresh. The bytes reached the disk and the on-disk inode grew, and
every open by path showed the size of the moment of the first read for
the rest of the boot.

The reference has one in-memory inode for one on-disk inode:
`iget5_locked` takes the inode its hash holds (`ilookup5`) and reads the
disk for a miss alone, and an insert that finds its key taken keeps the
inode that is there (`inode_insert5` fails with EEXIST, `iget5_locked`
drops the one it built).

The lookup half is on main since 2026-12-24 (`790640ea7`: `ext4_iget`
gives back the inode the cache holds, unless its last link went away),
found through LTP link05 by the LTP lanes
(`docs/test/2026-12-24-mmap-descriptor-link-directory-one-inode-memfd-dentry-ifname-seals-and-direct-layout.md`).
This commit has the other face of the defect, a writer of the kernel,
and the half the lookup leaves open:

**Two lookups that miss the same directory entry together both read the
disk and build an inode.** The first is entered. The second finds the
number taken, a plain add leaves it out, and its caller goes on with
it; the walk replaces a same-name child (`add_child`), so the directory
entry can hold the inode that is not in the cache. The miss arm of the
walk is not serialized. This race is read from the code; it was not
reproduced.

## How it was found

1. Reproduction on the LTP image with `/bin/sh` as init (`run/kmsgvis.sh`:
   one line to `/dev/kmsg` at 65 s and one at 101 s; the log thread
   flushes every 30 s; the size `stat` reports at 65, 101 and 135 s),
   on the kernel of main `7b0a629dd` and on a first fix of the lookup
   (2026-12-24, not the one that landed):

   | sequence | kernel before | first fix of the lookup |
   |---|---|---|
   | the file read at 65 s, before the first line | 1380, 1380, 1380 bytes, no line seen | 1380, 1411, 1442 bytes, both lines seen |
   | nothing read before the first line | 1411, 1411 bytes, one line seen | 1411, 1442 bytes, both lines seen |

   On the kernel that lands (the lookup of main and this insert), in
   the merge gate of 2026-12-27, both sequences see both lines: read
   once at 65 s, the file shows 1380, 1411 and 1442 bytes at 65, 101 and
   135 s; not read before the first line, 1411 and 1442 bytes at 101 and
   135 s.

   A boot read the file once at 65 s, kept a descriptor of it open,
   made a hard link before the first line, and read both names after
   it: the names showed the new line (1411 bytes), the descriptor read
   1380. The link's first lookup built a third inode; with the cache
   empty for that number it was entered, the flush refreshed it, and
   the revalidation of the cached directory entry moved the first name
   to it. The descriptor kept its own inode. This account is read from
   the code; that boot was not traced.

2. Under the gdb stub, on the release kernel of before (hardware
   breakpoints on `icache_lookup`, `icache_add` and `icache_release`
   for the file's inode number; the byte at each address was read back
   from the target to show that nothing was written into it;
   `run/kmsg-gdb3.py`, log `run/kmsg-gdb3.log`). One boot, the first
   sequence:

   | clock | who | what |
   |---|---|---|
   | 26.23 to 26.27 s | six flushes of the log thread (`ext4_write_at_core_src`) | the lookup finds the inode; its size 1071, 1116, 1178, 1254, 1315, 1364 |
   | 61.30 s | the first open by path (`ext4_iget`) | the add of an inode of size 1380; the cache keeps its own |
   | 61.31 s | the walk's miss arm (`path_lookup`) | the add of the same inode again; the cache keeps its own |
   | 61.32 s | the close of that file (`Arc<File>::drop`) | the release of the number: the cache's inode has no holder and leaves |
   | 61.35 s | the next walk (`path_lookup`) | the lookup finds nothing; the directory entry keeps the new inode |
   | 86.27 to 86.33 s | nine flushes | nine lookups find nothing |
   | 97.90 s | the next open by path | the lookup finds nothing; the read ends at 1380 bytes |

3. A first gdb run used the ELF of the debug build with the image of
   another debug build (`make test` had rebuilt it meanwhile): no
   breakpoint fired. The breakpoints of the second run were temporary
   and stacked, since one whose `stop` returns false is not deleted, so
   its return values could not be told apart. The third run keeps at
   most four hardware breakpoints and stops the machine at each.

## The changes

1. **`icache_get_or_insert`** (`fs/inode.rs`). An arrival gets back the
   inode the cache holds from now on: its own when it arrived first,
   the one that was there when it did not. An inode whose last link
   went away keeps its number until it leaves the cache, and an arrival
   under that number keeps its own, as the plain add left it.
   `icache_add` keeps its signature and drops the answer.
2. **`ext4_iget`** (`fs/ext4/mod.rs`) inserts what it reads through
   `icache_get_or_insert`. The lookup before it and its check of a
   dying inode are main's (`790640ea7`). `iget_by_ino`
   (`open_by_handle_at`) goes through it.
3. **Tests.** `kernel/src/tests/kernel_write_visible.rs`: on the root
   filesystem, through the entries the log thread uses
   (`ext4::create_file`, `ext4_kernel_write_at`), a kernel-side line, an
   open by path with its close, a second line, then the size by path
   and the bytes of a second open. `kernel/src/tests/icache.rs`, test
   9: an arrival that finds its key taken gets the cached inode.

The other paths that build an in-memory inode were read for the same
shape: `create_file`, mkdir, create, mknod and symlink build a new
inode (a number nobody holds), `resolve_writeback_inode` builds a view
for one writeback and does not add it, and the hard link refreshes the
inode it is given. The callers that write an on-disk inode all hold the
in-memory inode (`ext4_setattr`, `ext4_fallocate_on`), except the write
core, which refreshes the cached one.

## Verification

**The unit test**, on the tree before main's lookup (2026-12-24): 3
checks fail (the size by path 6 after a write that made it 13, the
second open reads the first line alone); with the lookup fixed, all
pass. On the kernel that lands the test is in the suite of the three
architectures.

## The merge gate (2026-12-27)

The numbers of the gate of the landing tree are in
`docs/test/2026-12-24-tick-jiffy-grid-origin.md`. Of this round: the
suites of the three architectures carry the test (x86_64 3699 of 3699,
riscv64 3796 of 3796, aarch64 3525 of 3525); link05 and the five rows
that differed between the two scans of 2026-12-26 pass on both kernels
in the full list; the stock OH image boots twelve times to the lock
screen at 8.0 s; the log file sequence reads both lines.

## Not verified

- The race of two lookups that miss together is read from the code. No
  test drives two lookups of one name at once.
- The account of the boot with the hard link (step 1) is read from the
  code. The inode of the descriptor and the one the names moved to
  were not traced.
- The other filesystem types build their inodes by their own means;
  the VFS miss arm still adds what their `iget` hands back. Not
  examined.
- The defect was not reproduced on the OH image; its boot series is in
  the gate as the stability check of the tree.
