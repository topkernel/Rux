# The memory manager service of the OH image could not start: the first application of a boot came 3.6 s late

Date: 2026-12-23, landed 2026-12-27. Worktree `irqstack` (branch
`oh-memcg-score`), two commits on main `928b833cb`: the attribute table
of the cgroup control files (`07b20908e`), and the reclaim interface of the
memory controller (`88fd6508e`). Classes: a file of the image's interface that the kernel
lacked, so that a system service failed its init and every later user of
it paid a fixed wait (the list of files for parity had been taken from
the init jobs, not from the service's code); and an off-by-one table that
dropped the chmod of one file.

## Verdict

**The kernel had three files fewer on its memory controller than the
image's memory manager service writes in its init.** The service
(`memmgrservice`, system ability 1901) writes the score and the three
reclaim ratios of the root memcg (`memory.app_score`,
`memory.zswapd_single_memcg_param`) and the available-buffer targets
(`memory.avail_buffers`), and reads the first two back. The kernel
answered ENOENT on each; the init failed (`ReclaimStrategyManager::Init
init failed`, `MemMgrService::OnStart init failed`), the service
published nothing, and it did so in every boot whose log was
read. Every process that asked for the
service then waited six times 200 ms (`GetSystemAbilityWrapper`) and
failed.

The bill was paid by the application manager's init. Its thread calls
the I18n ability (1602) synchronously from
`AppMgrServiceInner::InitGlobalConfiguration`; the I18n ability's
`StartTask` calls `MemMgrClient::SetCritical` and retries it three
times; each try is one of the 1.2 s waits. So the application manager's
init took 3.6 s longer than it should, the first load task of the
application scheduler sat in its queue all that time, and the first
application of the boot started 3.6 s late: the lock screen at 10.1 s in
38 of 43 boots that reached it, against 8.0 s with the files.

With the three files the service starts, answers its first `SetCritical`
in the same millisecond it is asked, and twelve boots of the stock image
reached the lock screen at 8.0 s.

## How it was found

Each step has its line in the serial logs of the instrumented boots
(`run/ohstall-cn10-1-serial.log` to `run/ohstall-cn19-1-serial.log` in
the worktree; `run/ohconn-milestones.py` lists the milestones of a boot).

1. **The load task is queued at 2.46 s and runs at 6.12 s.** The
   application manager's process (`foundation`) logs
   `[app_scheduler79]called` and `SubmitLoadTask: com.ohos.systemui...`
   in the same millisecond; the queue's worker thread (`OS_FFRT_5_0`)
   connects to appspawn 3.657 s later (raw_syscalls trace: `connect` at
   6.116807 s, appspawn's `accept` 33 µs after it). In that time the
   worker is in `futex(FUTEX_WAIT_PRIVATE, 2)`, the wait of a contended
   mutex of the image's thread library.
2. **The application manager's init is what the worker waits for.** The
   thread that runs `AppMgrServiceInner::Init` logs the keys of the
   global configuration and then nothing for 3.67 s; what follows the
   silence is `CompareDifferent`, `Add watcher ...`, `nrFd is: 127`,
   `NativeSpawn Listen fd set[128]`, and then the worker's connect.
3. **The init thread is inside a synchronous call, not behind a lock.**
   At the unblock the same thread logs `IPCObjectProxy: SendRequest:
   DFX_BlockMonitor cost 3606 ms, code:25, desc:*.II18nServiceAbility`,
   immediately followed by its own `CompareDifferent` (cn17 thread 1362,
   cn18 thread 1475). It had asked for system ability 1602 on demand
   (`LoadSystemAbility SA:1602, SendRequest succeed!`).
4. **The I18n ability spends the time in three failed calls.** In the
   process that hosts it (`i18n_service`): `Start OnStart-SA:1602
   finished, spend:1206 ms`, then `I18nServiceAbility::StartTask: Set
   critical true failed.` at 14.900, 16.102 and 17.305 (cn17), every
   1202 ms, and `IPCObjectStub SendRequestInner: ... code:25 cost:3605ms`.
5. **Each failure is the lookup of the memory manager.** In the same
   process: `MemMgrClient::SetCritical called`, `GetMemMgrService
   called`, 1202 ms later `GetMemMgrService get service failed`,
   `SetCritical MemMgrService is null`. The samgr client's
   `GetSystemAbility` retries with a sleep and then fails (measured
   1202 ms a try; the 6.1 sources: six tries 200 ms apart,
   `RETRY_TIME_OUT_NUMBER`, `SLEEP_INTERVAL_TIME`).
6. **The memory manager never started.** Its own lines (cn18, pid 557):
   `AvailBufferManager::WriteAvailBufferToKernel 0 0 0 0`,
   `KernelInterface::WriteToFile file path cannot be canonicalized`,
   `Memcg::WriteToFile_ failed. 300 > /dev/memcg/memory.app_score`,
   `Memcg::ReadScoreAndReclaimRatiosFromKernel_ file not found.
   /dev/memcg/memory.zswapd_single_memcg_param`,
   `ReclaimStrategyManager::Init init failed`, `MemMgrService::OnStart
   init failed`. In the source (foundation/resourceschedule/memmgr):
   `MemMgrService::OnStart` returns before `Publish` when `Init` fails,
   and `ReclaimStrategyManager::Init` fails when
   `MemcgMgr::SetRootMemcgPara` cannot write the two files.

Excluded on the way: appspawn not waking (it accepts 26 to 33 µs after
the connect), a blocking `connect`, a binder transaction lost in the
kernel (the I18n ability's stub reports the same 3605 ms the caller
sees, and the memory manager's lines explain it), and the image's
thread library losing a wake (the worker is released the moment the init
thread returns).

The earlier entry of the patrol's state file, "a mutex held in the
foundation process for 3.65 s by an unknown thread", is the same fact
seen from the waiting worker: the holder is the init thread, in the
call.

## The changes

1. **The three files of the reference's memory controller** (reference
   `mm/memcg_control.c` and `mm/zswapd_control.c`, legacy cgroup files,
   so with the `memory.` prefix), in `kernel/src/fs/cgroup.rs`, the
   values in `CgroupControllers` of `kernel/src/sched/cgroup.rs`:
   - `memory.app_score`: an unsigned number read with `kstrtoull(text,
     0)` (base 0, a leading "+" and no "-"), EINVAL above 1000
     (`MAX_APP_SCORE`); reads the number.
   - `memory.zswapd_single_memcg_param`: three unsigned numbers in the
     order of the reference's `sscanf` (mem2zram ratio, zram2ufs ratio,
     refault threshold), each at most 100 (`MAX_RATIO`), what follows
     the third not looked at; reads the score and the three numbers on
     labelled lines, in the format the service's regular expression
     reads.
   - `memory.avail_buffers`, in the root cgroup alone
     (`CFTYPE_ONLY_ON_ROOT`): "buffers min high swap_mb"; a minimum above
     the target or the high mark and a target above the high mark are
     EINVAL, except over a zero one (`CHECK_BUFFER_VALID`); reads the
     four with their labels.
   - A cgroup starts with the reference's values (`mem_cgroup_css_alloc`):
     score 300, ratios 60 10 50. The reference shows the last two files
     only with `CONFIG_HYPERHOLD_DEBUG`; they read here always, so that a
     stock tool can see what was stored.
   - What is not there: the reference's reclaim daemon that acts on
     these values (`zswapd`), and the other files of its two tables. The
   service did not open one of them in the boots of the day (the views
   of cn19 show no failure of the service after the fix; the
   `memory.pressure_level` family apart). Both are in the gap register
   of the ledger.
2. **The attribute table of the control files** holds a slot for every
   kind of file. A kind is the file's inode offset and starts at 1, so
   the last file's kind is the number of files; the table had one entry
   per file, and the chmod and chown of `memory.pressure_level` (the
   last file since 2026-11-17) were answered 0 and dropped. The table
   was introduced on 2026-12-06; the image's init makes that chmod at
   every boot.

Unit tests, group `cgroup memcg interface`
(`kernel/src/tests/cgroup_memcg.rs`): eight checks that drive the root
cgroup and a child through the write and the read paths (the files of
the root and of a child, the defaults, the service's writes, the bounds
of the score and of the ratios, a child's own values, the buffer file's
writes and its refused crossings). Group `cgroup control file
attributes` (`kernel/src/tests/cgroup_membership.rs`): the chmod of
every control file of the root is stored and read back.

Probe `test/memcgscore.c` (in the probe archive; driver
`scripts/test/memcgscore_boot.py`): mounts the memory controller and
plays the service's writes (the files opened `O_RDWR | O_APPEND`, as
the service opens them) and reads, 38 checks.

## Verification

Rig: x86_64 on q35 with KVM; the stock OH image with `-snapshot`; the
release kernel of this tree against main's release kernel of the day
(built in a worktree of its own).

- **The probe.** Main `4c7ea6a03`: `MEMCG PROBE RESULT: FAIL`, 36 of 38
  checks (the three files ENOENT). This tree: `PASS`, 38 of 38.
- **Instrumented boots** (`run/ohconn.py`; uptime in seconds):

  | | cn17, before | cn18, before | cn19, after |
  |---|---|---|---|
  | the request for the first application | 2.449 | 3.405 | 2.268 |
  | the I18n ability loaded on demand | 2.426 | 3.381 | 2.251 |
  | the I18n ability's start finished | 3.698 | 4.654 | 2.313 |
  | the memory manager answers `SetCritical` | never | never | 2.313 |
  | the memory manager's init failed (line) | not in the ring | 3.101 | none |
  | the application manager's init done | 6.103 | 7.086 | 2.314 |
  | the caller's report of the I18n call | 3606 ms | 3632 ms | none |
  | SystemUI `onCreate` | 8.538 | 9.534 | 2.432 |
  | request to `onCreate` | 6.089 | 6.129 | 0.164 |

- **The boot series** (`run/ohseries2.py`, the screen read once a
  second, 12 or more boots): before, the patrol's 48 boots on main's
  kernels: 43 at the lock screen, 38 of them at 10.1 s and the others at
  8.0 s; after, `run/ohseries-memcg1.out`: 12 of 12 at the lock screen,
  all at 8.0 s. The two kernels of the same hour side by side are in
  the gate below.

- **The gate of 2026-12-23** (this tree and main `4c7ea6a03`; logs
  `run/gate-memcg.log`, `run/gate-memcg-ab.log`, `run/gate-memcg-ab3.log`):
  builds for x86_64, riscv64 and aarch64 rc=0; the suites 3538 of 3538
  (x86_64), 3639 of 3639 (riscv64) and 3368 of 3368 (aarch64); the
  riscv64 regression boot rc=0; the minimal boot checks at 2 GB and 8 GB
  rc=0 and the one at 4 GB rc=1 (the boot reached its end, `MemTotal:
  4193772 kB`, no panic; the line the driver waits for was not in the
  capture, and the check was not repeated that day).
- **The full LTP list** (1795 tests): PASS 1150 against 1147 on main,
  FAIL 151 against 163, CRASH 26 against 26, TIMEOUT 2 against 3,
  TCONF 459 against 449, WARN 4, EXECFAIL 3. One test worse, select02;
  fourteen better (fanotify13 and 14 to 23 from FAIL or TIMEOUT to
  TCONF, a class that moves with the host's memory; sched_getparam03,
  sched_rr_get_interval03, sched_setparam04 and starvation from FAIL
  to PASS).
- **select02, the one worse row.** Four isolated runs on each kernel:
  main PASS, FAIL, PASS, PASS; this tree FAIL, PASS, FAIL, PASS. By
  hand, eight runs on each kernel: 1 failed on main, 7 on this tree;
  the sub-test that fails is the 25 ms one. The test fails on main too,
  at a rate that changes from boot to boot; the cause is in the timer
  (a tick skipped now and then), not in this round. It is the next
  round: `docs/test/2026-12-24-tick-jiffy-grid-origin.md`.
- **Tier 1**, four quiet boots in turn (this tree, main, this tree,
  main; the band in brackets): system calls a second 5707, 5501, 8282,
  7858 (7067 +-1413); idle share 98.6, 99.3, 98.0, 97.1 percent;
  context switches a second 3248, 3080, 2974, 2782 (3446 +-689); null
  61, 65, 62, 67 ns (67 +-13.4); read 369, 391, 396, 387 ns (383
  +-76.6); write 66, 69, 67, 68 ns (68.5 +-13.7); nanosleep of 1 ms,
  p99 1069, 1066, 1074, 1090 us; tick 100 a second on every CPU;
  reclaim slow paths 0; MemFree 1597 and 1598 MB. Out of the band on
  both kernels alike: clock_gettime 108, 110, 111, 111 ns (85.5
  +-17.1), the host's level of that day. A first Tier 1 run of this
  tree read 9282 system calls a second, with one write of 208 ms in its
  trace; the four above are what the rerun read.
- **Tier 2**, six pairs (this tree against main): no row slower by 20
  percent or more in the median of the pairs. p1_null 0.040 against
  0.050 us in five pairs and 0.050 against 0.050 in one; p1_clock 0.060
  against 0.060; p2_ctxsw 0.155 against 0.150; p4_fork_exec 75.1
  against 74.4 ms; p4_fork_exit 41.6 against 42.0; p6_write_fsync 6511
  against 6485 us; p6_mkdrmdir 38.0 against 41.7 ms; p6_unlink 9.41
  against 9.85; p6_read_cached 0.952 against 1.012 us; p6_append 0.581
  against 0.631; p7_sleep1ms 3.355 against 3.425 ms. The file rows of
  pairs 3 and 4 read high on both kernels (p6_mkdrmdir 41.7 and 54.6 ms
  on main): another lane was loading the disk in those minutes.
- **The OH boot series**, in the same hour: this tree 12 boots judged,
  12 at the lock screen (8.0 s in 10, 8.1 in one, 9.1 in one, that one
  with a fault log of the image's `ffrtlog` thread), and one boot more
  that started late and was not judged; main 12 boots, 12 at the lock
  screen (10.1 s in 7, 9.0 s in 4, 13.1 in one). Slow transactions of
  the binder: none on either kernel.
- **The gate was run again on the tree as it lands** (2026-12-27, the
  two commits on main `928b833cb` together with the timer fix and the
  insert half of the inode cache of the next two rounds): its numbers
  are in `docs/test/2026-12-24-tick-jiffy-grid-origin.md`.

## Found on the way

Not fixed here, each its own commit to be:

- `execve` reads the whole program file and the whole interpreter into
  one contiguous kernel-heap buffer each (`read_file_to_vec`,
  kernel/src/syscall/process.rs). The image's `ld-musl-x86_64.so.1` is
  1,295,280 bytes: every `exec` needs a 2 MiB contiguous block, and when
  the heap is fragmented the allocation fails, the kernel reclaims, and
  the task is killed (`ALLOCTHROW size=1295280 ... -> SIGKILL current
  task`). Five logs of the directory have it, all from boots whose guest
  had a few MB free (the host was full); the boots of the day do not
  trigger it.
- A read of `/sys/kernel/tracing/trace` or `trace_pipe` builds the whole
  text as one string (`render_trace`, kernel/src/trace/mod.rs). With a
  large ring the contiguous block never becomes available: the reader
  does not return, and the kernel prints `bigalloc: FAILED` every 2.4 ms
  (cn11: 240 s and more). The reference reads page by page.
- The console: kernel output to the serial line interleaves with the
  shell's own output byte by byte; more than about 1 KB typed at once
  loses characters. The tools wait for the prompt and type one line at a
  time.

## Not verified

- The "second part" of the slow boot (the application taking 2.4 s from
  its fork to `onCreate`) did not appear in cn19. That it was the same
  1.2 s lookup paid by another caller is an inference from its
  disappearance.
- Why 5 of the patrol's boots were at 8.0 s before the fix is not known.
  The guess: the I18n ability had been loaded by an earlier caller, so
  its three waits were over before the application manager asked.
- What the image does between SystemUI's `onCreate` (2.43 s) and the
  lock screen (8.0 s) is not looked at yet; the launcher and the lock
  screen service log their `onCreate` by 2.51 s.
