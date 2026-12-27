The program of an exec was read in one block the size of the file: on a fragmented kernel heap no exec of a large program succeeded

Date: 2026-12-27. Worktree `irqstack` (branch `exec-image-pieces`), two
commits on main `bc473b51c`: `cf71e4a6e` (the change) and `94cd2c4cc` (a
file of no bytes is ENOEXEC). Class: a file's size taken for an
allocation's size.

## Verdict

**The exec path read the whole program file, and then its dynamic
loader, into one allocation of the file's size.** The kernel heap is a
fixed region of one gigabyte under a buddy allocator, and nothing in it
moves, and a block is a power of two: a file of 538624 bytes needs a
whole megabyte. Under the load of the 72-hour soak the free memory of
the heap ended up in pieces inside two minutes. At the first failure of
each boot 467 to 632 MB were free and the largest block was 256 KB
(61 of them in one boot) or 512 KB (5 in another); the stress program
is 538624 bytes and the binary it execs 327384. From then on every
exec of a file above the largest block failed: 8542 failures in the
boot that hung and 2444, 5206, 2398 and 2872 in the four that lost
their heartbeat; the allocation error path killed the task that was
exec'ing, and each failure printed some twenty lines. The shell's own
commands went the same way (538624 and 977592 bytes under `comm=sh`),
so the heartbeat of the soak lost its numbers (`SOAK-HB 40 up= cpu=?
procs=`): one boot hung, three did not pass their boot check and one
ended without a word on the console.

The reference never needs the file contiguous: it reads the headers
through the file and maps the segments from the page cache.

## How it was found

The first run of the 72-hour soak (2026-12-27, 06:13 to 06:59, the
kernel of main `bc473b51c`, `run/soak72-k1-lm2rel/` of the worktree):
six boots, one hang, three that did not pass their boot check, one
exit of the machine. The console of every boot showed the same picture
after one to two minutes: `ALLOCTHROW size=538624 comm=soak:exec` and
the census under it, `heap: size=999424K free=467328K
blocks[o0..]=56 5990 2011 4780 2095 659 61 0`, then
`ALLOCTHROW -> SIGKILL current task`, and then the same for the shell
(`comm=sh`). exec was the largest consumer of contiguous memory in the
workload, and the only one whose failure took the machine's commands
away.

## The changes

`kernel/src/fs/file_image.rs` (new): `FileImage`, a row of pieces of
at most 32 KB, filled in order from the file; every piece is reserved
on its own and fallibly (`try_reserve_exact`), and a piece that cannot
be allocated is `Err(ENOMEM)`. The accessors of the old slice reader
are the same names on the image: `len`, `contains`, `read_at` (a copy
across the ends of pieces), `ehdr`, `phdr_at`, `phdr_count`,
`interpreter_path`, and `copy_to_user`, which copies a range into the
new address space one piece a time through the page tables (the old
`exec_copy_user_image`).

- `syscall/process.rs`: `read_exec_file` reads through the VFS into an
  image; the raw readers below the VFS hand out the whole file and
  their buffer is split (`from_vec`). The ELF header, the entry, the
  header count and the interpreter path come out of the image; the
  validation is the old one (the header's size, type and machine; the
  whole header table inside the image). A read that returns nothing
  is retried as before.
- `process/exec.rs`: `do_execve_elf` takes the program and the
  interpreter as images; the thirteen header reads and the two copies
  of the segments go through the image.
- `init.rs`: the first program is wrapped with `from_vec`.
- `process/unsafe.rs`: the two wrapper functions that read a header out
  of a slice had no caller left and go.
- `fs/file_image.rs`: an empty buffer is an empty image (the second
  commit; see "Found on the way").

## Verification

- **Unit tests** (`kernel/src/tests/file_image.rs`, the group
  `file-image`, nine rows): the bytes across the ends of pieces; a
  short read past the end; the bounds; a header table that straddles
  two pieces (28 bytes before the end of the first piece: every header
  half in one piece, half in the next), with PT_INTERP and PT_LOAD read
  whole; a header table that runs past the image gives no count; bytes
  that are not an ELF header give none; an empty buffer is an empty
  image; a file of three pieces and 12345 bytes read whole through
  the real reader (a memfd); an empty file reads as no image. All nine
  pass; the suites of the first gate carried the first eight: x86_64
  3707 of 3707, riscv64 3804 of 3804, aarch64 3533 of 3533; the
  landing tree, with the ninth row and the group of the next round,
  reads 3719, 3816 and 3545.
- **The LTP image**: toybox's commands, a shebang script and sixty
  execs in a row run as before.
- **The soak on the kernel with the change** (`run/soak72-k6-pieces/`):
  the first boot reached its heartbeat at 93.4 s with complete numbers
  and no exec allocation failure; that boot ended at 162 s on a UDP
  datagram, which is the next round ("A block the kernel heap has no
  contiguous room for comes from the page allocator").
- **The LTP full list and the OH boot series**: see "The merge gate".

## Found on the way

**A file of no bytes answered ENOMEM instead of ENOEXEC** (LTP
execve03, PASS on main and FAIL in the first gate of this change,
1166 against 1167 PASS; alone on each kernel three times: main PASS
three times, the tree FAIL three times). The test execs a file of no
bytes and wants ENOEXEC. The whole-file reader handed an empty buffer
on and the header check answered ENOEXEC. In the image in pieces the
empty buffer of the raw readers went through `FileImage::from_vec`,
which answered `None` for no bytes (its answer for "nothing to split"),
and `read_exec_file` turned that `None` into ENOMEM. An empty buffer is
an empty image now; `from_vec` answers `None` only when a piece cannot
be allocated. execve01 to execve05 alone on both kernels after the
fix: PASS three times each.

## The merge gate (2026-12-27)

The first gate of this tree alone (`run/gate-pc.log`): the host checks
rc=0 (1158 model tests); the builds of x86_64 (debug and release),
riscv64 and aarch64 rc=0; the minimal rootfs boots with 2G, 4G and 8G
rc=0; the riscv64 regression boot rc=0; the LTP full list 1166 PASS,
148 FAIL, 26 CRASH, 3 TIMEOUT, 3 EXECFAIL, 2 WARN, 447 TCONF against
main's 1167, 147, 26, 3, 3, 1, 447 (the one row is execve03 above);
twelve boots of the OH image at the lock screen (one slow start at
12.0 s, eleven at 8.0 s) and a thirteenth at 11.1 s with a crash of
`ffrtlog` on the way. Its performance tiers were not run: the fix of
execve03 changed the tree, and the tree that lands is this one together
with the blocks from the page allocator. The gate of the landing tree is
in the report of that round ("The merge gate" of
`2026-12-27-heap-blocks-from-the-page-allocator.md`).
