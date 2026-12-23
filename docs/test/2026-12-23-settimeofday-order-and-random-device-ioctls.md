Two differences found by LTP in the order of the checks of a call that sets the clock, and in the ioctls of the random device nodes

Date: 2026-12-23. Worktrees `ltp-exec` and `ltp-small`, two commits on
main `439f52581` (branch `ltp-r10`): the order of the checks of
`clock_settime` and `settimeofday`, and the ioctls of the random device
nodes with the file that shows the same count. Classes: a check made
before the check the reference makes first; a request and a file of the
ABI that were not there.

## Verdict

**1. A call that sets the clock asked for the capability before it
looked at the value.** `settimeofday02` drops CAP_SYS_TIME and passes a
second before the epoch, and expects EINVAL; both entries answered
EPERM, because each asked for the capability first. The order is the
reference's now (`do_sys_settimeofday64`): the clock (EINVAL for a
clock that cannot be set), the pointers (EFAULT), the time (EINVAL),
the capability (EPERM) and the zone (EINVAL, more than fifteen hours
west or east). The time is in range from the epoch to
TIME_SETTOD_SEC_MAX, the last second ktime holds less thirty years,
with a nanosecond field below one second; the two limits the old code
did not have. `settimeofday` reads its zone after a microseconds field
of exactly one second and answers EINVAL after it, the way the
reference does. Nothing changes for a caller that may set the clock
and passes a time in range; the libc of the image routes
`settimeofday` through `clock_settime`.

**2. The random device nodes answered no request, and
`/proc/sys/kernel/random/entropy_avail` did not exist.** `ioctl07`
asks `/dev/urandom` for its entropy count (RNDGETENTCNT) and compares
it with the file; the nodes left every request to the other handlers
of the call. The nodes answer the requests of the reference's
`random_ioctl` now, recognized by the operations of the opened file:
RNDGETENTCNT hands out the count (EFAULT of a pointer that is not
there); RNDADDTOENTCNT, RNDADDENTROPY, RNDCLEARPOOL, RNDZAPENTCNT and
RNDRESEEDCRNG ask for CAP_SYS_ADMIN (EPERM) before they read their
argument; a request the nodes do not know is EINVAL. The bytes of
RNDADDENTROPY are folded into the state the nodes read from. The count
is 256 bits, the figure the reference shows once its pool is credited,
and the file reports the same count.

## How it was found

- The host table of the round before: the static LTP binaries of the
  image run on the host kernel as a plain user. `settimeofday02` and
  `ioctl07` pass there, so the two rows are the kernel's; `settimeofday02`
  with EPERM at its first request, `ioctl07` with ENOTTY at the request
  for the count.
- The reference read before a line was changed: `do_sys_settimeofday64`
  and the two entries in `kernel/time/time.c`, `TIME_SETTOD_SEC_MAX` in
  `include/linux/time64.h`; `random_ioctl` in `drivers/char/random.c`
  and the numbers of the requests in `include/uapi/linux/random.h`.

## The changes

- `syscall/time.rs`: `settod_check`, the checks a call that sets the
  clock makes once it has read its arguments, in the order of the
  reference; `sys_clock_settime` and `sys_settimeofday` read the clock
  and the pointers first and call it; `TIME_SETTOD_SEC_MAX`.
- `fs/devfs/mod.rs`: `rand_file_ioctl` (the nodes by the identity of
  their operations), `rand_ioctl`, and the constants of the requests.
- `syscall/io.rs`: the call reaches `rand_file_ioctl` after the
  dispatch by access token.
- `fs/procfs/sysctl.rs`, `fs/procfs/mod.rs`:
  `/proc/sys/kernel/random/entropy_avail`.
- `kernel/src/tests/settimeofday_order.rs` (through both entries
  without CAP_SYS_TIME, and the shared check with it: the value
  before the capability, the ends of the range of the time, the range
  of the zone), `kernel/src/tests/random_ioctl.rs` (two nodes of a
  tmpfs through `sys_ioctl`: the count with a pointer that is not
  there, the unknown request, the five requests that need the
  capability without it and with it, the file, and a directory that is
  left to the other handlers).

## Verification

- The unit suites of the three architectures on the rebased tree:
  x86_64 3610 of 3610, riscv64 3711 of 3711, aarch64 3440 of 3440 (the
  counts of the round before plus the 37 checks of the two new tests on
  each architecture).
- The time, timer, ioctl and polling families of LTP (57 tests), nine
  runs on each kernel in turn, this tree against the kernel of main
  `439f52581`: 46 PASS, 5 FAIL and 6 TCONF against 44 PASS, 7 FAIL and 6
  TCONF, the same in every run of each; `settimeofday02` and `ioctl07`
  are the two rows that changed, FAIL to PASS in all nine runs. Two
  precision rows change between runs of one kernel: `clock_gettime01`
  FAIL in 2 of the 9 runs of main and in none here, `select02` FAIL in
  1 of the 9 runs of main and in 4 of the 9 here (alone thirteen times on each kernel after the gate: FAIL 5 times on main and 4 here); both PASS in
  the two full scans.

## The gate

The gate ran once, on the tree of the two commits (`4b554c44c`).

- Builds: x86_64 debug and release, riscv64, aarch64, rc 0. The minimal
  image boots with 2G; the riscv64 regression boot is clean.
- Unit suites: x86_64 3610 of 3610, riscv64 3711 of 3711, aarch64 3440
  of 3440.
- The probe `selfdiscard` on the debug and on the release kernel:
  PASSED.
- LTP over the full list (1,795 tests): 1161 PASS, 143 FAIL, 26 CRASH,
  3 TIMEOUT, 3 EXECFAIL, 2 WARN, 0 POISON, 457 TCONF, against 1158,
  157, 26, 3, 3, 1, 0, 447 on main `439f52581`. Better: `settimeofday02`
  and `ioctl07` from FAIL to PASS, the two of this round;
  `clock_gettime01` and `send02` from FAIL to PASS (two rows that
  change between scans of one kernel); the nine `fanotify14` to
  `fanotify23` rows from FAIL to TCONF, the class they have when
  `fanotify13` is not stopped at the time limit (it reached its TCONF
  in this scan, as on the scan before the round before). Worse by
  class: `sigwaitinfo01` from FAIL to TIMEOUT, the same kill at the 30 s
  limit in both scans (the libc of the image retries `sigtimedwait` on
  EINTR and the test waits for EINTR; it is killed on the host kernel
  too); `msgstress01` from PASS to WARN, its own runtime running out
  while it forked; alone twice on
  each kernel it passes twice here and passes once and warns once on
  main.
- Tier 1: 25 of 26 rows in band; `op_clock_gettime` read 120 ns against
  a band of 85.5 ± 17.1 ns. The row has two levels on this host, about
  80 and about 110 ns; taken again in turn with main's kernel the same
  evening, main read 103 and this tree 107, both at the upper level;
  `op_null` 59 on main and 58 here.
- Tier 2, three pairs: `p1_null` 0.050 µs on both kernels in the three
  pairs (means over the million calls 0.047 here, 0.048 and 0.049 on
  main), `p1_clock` equal. Rows outside 20%: in the first pair
  `p5b_dgram_recv_peek` 0.681 against 0.892 µs and
  `p5c3_stream_wrecv` 0.220 against 0.521; the second pair clean; the
  third `p5a_pipe` 0.200 against 0.321 (main's other two boards read
  0.321 and 0.331), `p5c_stream_write` 0.341 against 0.431, and
  `p6_mkdrmdir` 40.6 against 33.7 µs (faster). No row is slower in two
  pairs.
- The stock OH image: three boots of each kernel, six at the lock
  screen, no panic.

## Still open

- The four requests that change something in the reference
  (RNDADDTOENTCNT, RNDCLEARPOOL, RNDZAPENTCNT, RNDRESEEDCRNG) are
  accepted and change nothing here: the nodes read a generator that has
  no pool to credit or to clear, and the count stays at 256.
- The nodes themselves read a xorshift* generator seeded from the cycle
  counter, while `getrandom(2)` reads ChaCha20; the reference draws both
  from one pool. Not touched by this round.
- `ioctl02` to `ioctl06` fail on both kernels (they need devices the
  image does not have, or root).
