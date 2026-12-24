Eight differences found by LTP in one round: the descriptor of mmap, the directory of a hard link and of a rename, the one inode behind the names of a file, the dentry of a memfd, the name of an interface by its index, the seals of a punch hole, the layout of a direct request

Date: 2026-12-24. Worktree `ltp-exec`, ten commits on main `7b0a629dd`
(branch `ltp-r11`): eight kernel changes, the archive of the probes, and
one correction of the eighth change that the first run of the gate
asked for. Classes: a check made before the check the reference makes
first; a cached copy not refreshed after a change; two objects for one
inode; a file of the ABI that was not there; a request answered by
another rule than the reference's; a request served that the reference
refuses.

## Verdict

**1. `mmap` looked at the length before it looked at the descriptor.**
`mmap(NULL, 0, PROT_WRITE, MAP_SHARED, -1, 0)` answered EINVAL. The
reference's `ksys_mmap_pgoff` reads the descriptor with `fget` (EBADF
for a closed one and for one opened with O_PATH) once the entry has
checked the offset, and `do_mmap` answers the length, the protection and
the flags after it. LTP mmap08 asks with a closed descriptor and a
length of zero, and wants EBADF.

**2. A hard link left the directory's cached inode old.** The wrapper of
link refreshed the cached inode of the target only. The entry went in on
disk, and a directory that grew with it has a new size there; the lookup
scans as many blocks as the cached size says. LTP link05 makes 999 links
in a fresh directory and then stats each of them: the 171st link fills
the first block and turns the directory into an indexed one of nine
blocks, and from then on the lookup of every link through the cached
directory answered ENOENT (the base file was still found, through its
dentry). The probe `link05q` shows where: with a stat after every link,
170 succeed and the 171st does not; in the order of the test every one
of the 999 stats fails; the directory statted at 4096 bytes and
`readdir` listed `.` and `..`.

**3. The names of one file had inodes of their own.** A lookup that
missed the dentry cache read the inode and made a new VFS inode, for an
inode number the inode cache already held; the cache left the new object
out, and the dentry of the new name kept it, with a copy of the
attributes of that moment. So `stat` of the links made one after another
answered 2, 3, 4, ... where the file had 171 names; a seal, a removal or
a write through one name did not reach the others. INV-ICACHE-IDENTITY
(`fs/inode.rs`) says the cache is the identity map of the on-disk inodes;
the reference's `iget5_locked` hands back the in-memory inode. LTP
link05's own order hides it behind Verdict 2; the unit rows show it:
three of five read the count or the size of an earlier moment.

**4. A rename left the cached inodes of both of its directories old.**
The same gap as Verdict 2, in the wrapper of rename, found while fixing
that one. It shows when the rename is what makes the destination grow: a
unit row fills a directory's block with 205 names and renames one more
into it, and the directory statted at 4096 bytes. The moved name itself
is found, through the dentry the VFS moves with it, which is what hid
the gap.

**5. A memfd could not be opened again through `/proc/self/fd`.** The
reference's memfd is an unlinked file of the internal tmpfs instance
made with `alloc_file_pseudo`, with a dentry of its own that the magic
link jumps to. The memfd of this port had none: the walk through the link
fell to the printed path, which is not a path, and an open with O_CREAT
went on to create a file under procfs: EACCES. LTP memfd_create01 opens
the file through the link with O_RDWR | O_CREAT | O_TRUNC to shrink it.
The file carries an unhashed dentry now. The next row of the test then
failed its own way: a plain `fallocate` on a file sealed against writing
answered EPERM. The reference's `shmem_fallocate` refuses a punch hole
under the write seals and any range past the size under F_SEAL_GROW; an
allocation under F_SEAL_WRITE is granted. This port asked the seals
before the mode.

**6. SIOCGIFNAME was not answered.** `if_indextoname()` of the libc of
the image asks the socket with it; it got ENOTTY, so the name of the
index of `lo` came back empty and the index 0 gave an error that is not
the ENXIO the call ends with. The reference's `dev_ifname` writes the
name into the request and answers ENODEV for an index no interface has.
LTP in6_02 compares `if_nametoindex(lo)`, `if_indextoname(1)` and
`if_nameindex()`.

**7. A direct request off the blocks of the device was served as plain
I/O.** A read of one byte, a request at an odd position and a buffer off
the block boundary on a descriptor opened with O_DIRECT went to the
staged path and succeeded. The reference's `iomap_dio_bio_iter` takes
the position, the length and the buffer in multiples of the logical block
size of the device, and for a vector every buffer and every entry but
the last (`iov_iter_is_aligned`); anything else is EINVAL. LTP diotest4
lost six of its blocks to that (an odd count, a buffer off the boundary).

**8. The check of Verdict 7 was asked of every read and write.** It was
called before the descriptor's flag was looked at, and it read the file
position first: a write of one byte to /dev/null paid a load of the
position, a call and a load of the flags for a rule that does not
concern it. The first run of the gate read `op_write` at 86 ns, against
a band that ends at 82.2 ns. The flag that `read_file_core` and
`write_file_core` load once is tested first now, and the position is
read only for a direct descriptor: the second run reads 68 ns.

## How it was found

- The worklist of the scan of the round before: five rows FAIL on this
  kernel that pass on the host kernel (the static binaries of the image
  run there), each read in the source of the test and in the reference
  before a line was changed.
- link05: the first probe (absolute names, `stat` after every link)
  failed at the 251st link of a directory with leftovers, the second
  (LTP's own sequence, relative names, a fresh directory each time) at
  the 171st. The first reading, a name that extends the name of the
  file, was wrong: the probe passes names of that shape in its first
  rows. The unit row made before the change read 300 of 300 links not
  found and the directory at one block.
- The second defect of link05 (Verdict 3) came from the same probe's
  lines `link 1: nlink 2`, `link 2: nlink 3`.
- Verdict 8 came from the first run of the gate: one Tier 1 row out of
  band, and the call that read the position before the flag was found
  by reading the diff of the round, before any measurement was taken
  again.
- The reference: `ksys_mmap_pgoff` and the entry of x86_64 (`mm/mmap.c`,
  `arch/x86/kernel/sys_x86_64.c`), `fget` (`fs/file.c`),
  `make_indexed_dir` (`fs/ext4/namei.c`), `iget5_locked` (`fs/inode.c`),
  `__shmem_file_setup` (`mm/shmem.c`), `shmem_fallocate`, `dev_ifname`
  (`net/core/ioctl.c`), `iomap_dio_bio_iter` and `__iomap_dio_rw`
  (`fs/iomap/direct-io.c`), `bdev_iter_is_aligned`
  (`include/linux/blkdev.h`).

## The changes

- `syscall/memory.rs`: a mapping that is not anonymous takes its
  descriptor after the offset check; the access mode of the file is
  still asked where `do_mmap` asks it.
- `fs/ext4/mod.rs`: the wrapper of link refreshes the directory's cached
  inode; the wrapper of rename refreshes both directories'; `ext4_iget`
  gives back the inode the cache holds for the number (one whose last
  link went away is left alone, the disk is read for it as before).
- `fs/memfd.rs`: the file carries a dentry, named "/memfd:<name>
  (deleted)".
- `fs/tmpfs.rs`, `fs/vfs.rs`: the checks of `fallocate` split into the
  punch hole's and the range's, each asked where `shmem_fallocate` asks
  it.
- `net/netlink.rs`: SIOCGIFNAME (`ifreq_name_by_index`).
- `syscall/io.rs`: `direct_io_error` and `direct_io_vector_error`, asked
  by the eight entries (read, write, their positional and vector forms)
  before anything is transferred; a read that starts at or past the end
  of the file answers 0 first; `direct_io_layout` and
  `direct_io_vector_layout` hold the rule. The flag is tested first, at
  every entry; preadv and pwritev borrow the descriptor
  (`get_file_fd_fast`) for the test instead of taking a reference.
- `kernel/src/tests/`: `mmap_fd_order.rs` (10 rows),
  `link_dir_cache.rs` (3 and 5), `rename_dir_cache.rs` (4),
  `memfd_reopen.rs` (4), `if_name_by_index.rs` (5), `direct_io_layout.rs`
  (16), and three rows of `memfd_shmem.rs` changed or added: 50 on each
  architecture.
- `userspace/probes/probes.tar.gz`: `mmap08p`, `link05q`, `mfdopenp`,
  `diolayoutp`.

## Verification

- The unit suites of the three architectures, on the tree that lands:
  x86_64 3660 of 3660, riscv64 3761 of 3761, aarch64 3490 of 3490 (the
  counts of the round before plus the 50 rows of this round).
- Each new unit test ran once without its change: the 300 links of the
  link test were all not found and the directory statted at one block;
  three of the five rows of the one-inode test read the count or the
  size of an earlier moment; the directory of the rename test statted
  at 4096 bytes.
- The rows of LTP that the changes are for, alone on the debug kernel:
  `mmap08`, `link05`, `memfd_create01`, `in6_02` and `diotest4` from
  FAIL to PASS, in the family runs before the gate (284, 471, 84, 36,
  40 and 10 tests) and in no other row of those runs.
- The probes: `link05q` on main's kernel, in the order of the test, has
  every one of the 999 stats answer ENOENT once the directory has grown
  (the directory statted at 4096 bytes, two entries listed), and with a
  stat after every link the 171st is the first that fails; on this tree
  999 links are found in each of the four ways, the directory statted at
  36864 bytes with 1002 entries. `mfdopen` 14 of 14 rows, `diolayout` 17
  of 17.

## The gate

Two runs. The first, on the tree of the nine commits (`6f68e6785`),
passed every functional step and read one Tier 1 row out of band:
`op_write` 86 ns against 68.5 ± 13.7 ns (Verdict 8). Tier 2, three pairs
of that run: no row slower outside 20%. The second run is the one of the
tree that lands (`197d2aec5`).

- Builds: x86_64 debug and release, riscv64, aarch64, rc 0. The minimal
  image boots with 2G (the check of the first run answered rc 1 once, 64
  lines and no probe marker, no panic; twice rc 0 right after, and rc 0
  in this run); the riscv64 regression boot is clean.
- Unit suites: x86_64 3660 of 3660, riscv64 3761 of 3761, aarch64 3490
  of 3490.
- The probe `selfdiscard` on the debug and on the release kernel:
  PASSED.
- The families of this round (516 tests), three runs on each kernel in
  turn, this tree against the kernel of main `7b0a629dd`: 437 PASS, 32
  FAIL, 1 CRASH, 46 TCONF on main in every run; 441, 28, 1, 46 here in
  the first run and 440, 29, 1, 46 in the other two, the row that
  changed between the runs of this tree being `dio_truncate` (Still
  open). `link05`, `memfd_create01`, `in6_02` and `diotest4` are the
  four rows that differ between the kernels, FAIL to PASS in all three
  pairs. The first run of the gate, the same step: 437, 32, 1, 46
  against 441, 28, 1, 46, the same in every run.
- LTP over the full list (1,795 tests): 1166 PASS, 139 FAIL, 26 CRASH,
  2 TIMEOUT, 3 EXECFAIL, 2 WARN, 0 POISON, 457 TCONF, against 1161,
  143, 26, 3, 3, 2, 0, 457 on main `7b0a629dd`. Five rows pass that did
  not, the five of this round. One row looks worse by class:
  `sigwaitinfo01` from TIMEOUT to FAIL, the same kill at the 30 s limit
  in both scans (alone twice on the debug kernel of the first run it
  fails the same way, and it is killed on the host kernel too).
  `fanotify13` reached its TCONF in this scan (alone twice: TCONF both
  times). `dio_truncate` passes in this scan and fails in two of the
  three family runs of this tree. The first run of the gate read 1166,
  149, 26, 3, 3, 1, 0, 447: its rows that looked worse by class were
  the `fanotify13` kill at the time limit and the nine rows behind it
  (the class they have on the scans before the round before),
  `dio_truncate`, and the same `sigwaitinfo01`.
- Tier 1: 25 of 26 rows in band on the boot of the gate;
  `syscalls_per_s` 5333 against 7067 ± 1413, a row that reads low when
  another VM is on the host (5313, 5411, 5430 and 5604 in the reports
  of 12-17 to 12-23), and one foreign VM was up at the start of the
  step. Taken again alone right after the gate, by the rerun-once rule:
  26 of 26 rows in band, `syscalls_per_s` 7413, `op_null` 63 ns,
  `op_clock_gettime` 79, `op_read` 389, `op_write` 67. On the boot of
  the gate: `op_write` 68 (86 on the first run), `op_null` 64,
  `op_clock_gettime` 87, `op_read` 408.
- Tier 2, three pairs: `p1_null` 0.050 µs and `p1_clock` 0.060 µs at the
  median on all six boards. Rows outside 20%: slower in one pair only,
  `p5b_dgram_send` 0.681 against 0.561 µs (main's other boards read
  0.661 and 0.681); faster in two pairs, `p6_mkdrmdir` 25.9 and 26.2
  against 47.3 and 33.6 µs. No row is slower in two pairs.
- The stock OH image: three boots of each kernel in each of the two
  runs, twelve at the lock screen, no panic.

## Still open

- `dio_truncate` (a direct read against a truncate that frees the
  blocks it resolved): FAIL in the scan of the first run of the gate, in
  two of the three family runs of the second, and in three of four runs
  alone, two of them on main's kernel. A reader was handed the bytes
  another file had put into the blocks the truncate freed under its
  device request. The reference waits for the direct requests in flight
  before it frees a block (`inode_dio_wait`); here a direct read takes
  no lock and nothing waited for it. A probe with a growing direct
  writer and no truncate read zeros 971 times of 971, so the truncate is
  the step at fault. Not fixed by this round; the first fix of the next
  one.
- `ext4_iget` asks the inode cache first now; the other ways an inode
  object is made (the view a write-back materializes, tmpfs) were not
  examined. The number of an unlinked file that is still open can be
  given to a new file while the old object lives; the reference keeps
  the number until the last reference is gone.
- The layout rule of a direct request takes 512 bytes for the logical
  block size of the device (what the disks this port boots from
  answer); it is not read from the device.
- `get_file_fd_fast` still carries the probes of an earlier lane: a
  lookup of descriptor 3 and a count on every read and write.
- `bind04` (a write after accept answers EIO in the full scan only),
  `ptem01` (TCSBRK and TCSBRKP of a pty), `mmap12` (needs
  `/proc/self/pagemap`), `prctl10` (CR4.TSD), `vma01`: open.
