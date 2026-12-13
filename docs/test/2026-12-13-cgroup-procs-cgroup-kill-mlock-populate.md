# cgroup.procs, cgroup.kill and the populate loop of mlock

Date: 2026-12-13. Lane: ltp-fixes, branch `leak-conviction`, five
commits from `0ecec029e` to `7ddc68a06` on `6c8f49e14`. Order of
work: the tests of the list that hang or crash first.

## Verdict

| LTP test | Before | After |
| --- | --- | --- |
| `cgroup_core01` | CRASH (139) | PASS (1 passed) |
| `cgroup_core02` | CRASH (139) | FAIL (1 failed), the rest is open (section "What is still open") |
| `cgroup_core03` | CRASH (139) | PASS (2 passed) |
| `oom01` | CRASH (139): killed at the harness's 30 s limit in its mlock stage | PASS (4 passed), about 9 s |
| `oom02`, `oom03`, `oom04` | "fork-failed": no memory left to fork into | TCONF (NUMA was disabled when the LTP binaries were built) |

The full list of 1795 tests on the debug kernel of `7ddc68a06`
(scan r24), against the last accepted scan of main (r22, kernel
`b21aa0415`): PASS 1097 against 1097, CRASH 26 against 33, FAIL 186
against 182, TCONF 448 against 446, TIMEOUT 5 against 4, EXECFAIL 28
against 28, WARN 4 against 4. Seven tests are reported better and
five worse; the five were each run alone, twice, in boots of their
own, on this kernel and on the one before it, and they answer the
same on both (section "The full list").

## The cgroup files: four defects behind three crashing tests

`cgroup_core01`, `cgroup_core02` and `cgroup_core03` ended with
rc=139 in every scan. All three build their tree of cgroups with a
write of "0" to `cgroup.procs`, and the test library's cleanup
answers a directory it cannot remove by cleaning up again, until its
8 MB stack is gone: about 18700 levels of recursion in the output.

**A write of 0 to `cgroup.procs` attached a per-CPU idle task
(`0ecec029e`).** The reference's `cgroup_procs_write_start` reads "0"
as the task that writes. Here the write path looked the literal pid
up in the pid hash, where the idle tasks sit under pid 0: the first
CPU's idle task became a member of the destination cgroup. A member
never leaves, so `rmdir(2)` on the directory answered EBUSY for
good, and `cgroup.events` reported the cgroup populated. The attach
is split along the reference's shape: `cgroup_migrate_target` resolves
the pid, `cgroup_attach_task` moves a task.

**`cgroup.kill` answered EINVAL (`eab4f3f9e`).** The file is in every
cgroup directory, and a write fell through the default arm of the
content dispatcher. `cgroup_core03` is built on it: the children the
test expects "1" to take down stayed alive. `cgroup_kill_write` and
`__cgroup_kill` are ported: 1 is accepted, anything else is ERANGE,
and every member task of the cgroup and of its descendants gets
SIGKILL. The member lists are copied out under their locks and the
signals are sent with none held.

**The number was parsed as decimal only (`08bdbffd0`).** The reference
reads both files with `kstrtoint(strstrip(buf), 0)`. Here "0x10" and
"010" named no pid, a value outside the range of an int answered
EINVAL where the reference answers ERANGE, and `str::trim` also strips
bytes outside ASCII. The three inputs are checked from userspace:
"0x0" to `cgroup.procs` names the caller, `cgroup.kill` answers ERANGE
for 99999999999 and for 2.

**A migration was not checked at all (`19b4b4ad2`).** Any task that
could write `cgroup.procs` moved any pid into any cgroup. The
reference gates it in `cgroup_procs_write_permission`: the writer must
be allowed to write the `cgroup.procs` of the common ancestor of the
task's cgroup and of the destination, and the check runs with
`of->file->f_cred`, the credentials of the task that opened the file.
`cgroup_core01` is that case: a child opens a `cgroup.procs` as an
unprivileged user and writes to it after it is root again; the
reference answers EACCES. `cgroup_procs_write_permission` and
`cgroup_may_write` are ported, and the opener's credentials are
recorded at open for the two migration files (`cgroup.procs`,
`tasks`), the way the procfs namespace files keep their opener.

Checked from userspace with a probe (`run/cgp/cgp1.c`): root as
opener and writer is admitted; an unprivileged opener with a root
writer gets EACCES; an undelegated user gets EACCES; the same user is
admitted inside a subtree whose `cgroup.procs` was given to it, and
refused across the boundary of that subtree.

## The oom01 hang: the populate loop of mlock (`7ddc68a06`)

`oom01` allocates 3 GB with child processes and waits for the OOM
killer, stage by stage. In every scan before the fix the last line
of its output is the stage that starts for mlocked pages, and the
test ends with rc=139 at the harness's 30 s limit.

What the scans and the reruns showed, on the kernels before the fix
(r22 on main; four boots of `19b4b4ad2`, the cgroup commits alone):

- In the boots that went on, the memory stayed taken after the test:
  `oom02` to `oom04` fail to fork right after it, and in r23 so do 22
  tests from `open*` on.
- In one boot on each kernel the runner itself, which is pid 1 of the
  guest, exited in the middle of the test: r22, chunk 800, at 69.09 s;
  the rerun of `19b4b4ad2`, at 5.015 s. The kernel printed
  `init exited — powering system down` and `Power down`, and the guest
  went on: no test reported anything, and after 240 s without a
  result the scan gave the boot up. That part is a second defect and
  is not fixed by this commit (section "What is still open").
- In that boot, after the runner was gone, the kernel printed nothing
  but the report line of the deep pre-OOM drain for 240 s: 19322 runs
  until 244.8 s, 0 pages freed, and no line of the OOM killer.

The cause of the hang is in `mlock_impl`. `mlock()` and `mlock2()`
prefault their range inside the syscall, and that loop called
`handle_mm_fault` for each page and dropped the result, without
looking at the pending signals. While memory is left, a fault is
resolved and the loop goes on. Once the last page is gone, every
fault goes down the reclaim slow path, fails, and returns to the
loop, which faults the same address again: nothing in that loop can
end it. The trap layer's arm for a user fault (`MmFaultResult::OutOfMemory`,
which calls the OOM killer) is never reached, because the fault came
from a syscall.

The populate now follows `__get_user_pages` as
`populate_vma_page_range` calls it (mm/gup.c):

- a pending fatal signal ends it with EINTR;
- a fault that cannot be resolved ends it with the errno of
  `faultin_page` (`vm_fault_to_errno`: OOM is ENOMEM, SIGSEGV and
  SIGBUS are EFAULT), and `__mlock_posix_error_return` maps that for
  POSIX mlock (EFAULT to ENOMEM, ENOMEM to EAGAIN);
- an OOM fault makes the decision the trap layer makes for a user
  fault: the global OOM killer gets its chance, and a task that has
  struck out dies;
- `cond_resched()` once per page.

The fault type per VMA is the one `populate_vma_page_range` picks: a
writable private mapping takes a write fault, a readable one a read
fault. With that rule alone `mlock04` failed: its mapping is a
write-only shared file mapping, which takes a read fault and is
refused by its own protection. The fault path has no `FOLL_FORCE`
form, so a write-only VMA takes the one access it does admit, a write
fault; a VMA that is neither readable nor writable keeps the read
fault and the call fails with ENOMEM, as `check_vma_flags` does.

`oom01` alone in a boot of its own (`run/oom-mlock-repro.sh`, no 30 s
limit), on the kernel before and after:

| | Before | After |
| --- | --- | --- |
| OOM killer | two kills at 4.88 s in the boot whose log was kept; the mlock stage then runs until the guest is killed | three kills: 5.17 s, 7.22 s, 9.14 s |
| The test | killed at 30 s | rc=0, 4 passed; last OOM kill at 9.14 s |

And in the scans, the 30 tests from `oom01` on:

| Scan | `oom01` | `oom02` to `oom05` | the 25 tests after them |
| --- | --- | --- | --- |
| r22, main | CRASH | CRASH, CRASH, CRASH, TCONF | as in r22 |
| r23, without the fix | CRASH | CRASH, CRASH, CRASH, CRASH | 22 of them CRASH instead of their r22 class |
| r24, with the fix | PASS | TCONF, TCONF, TCONF, TCONF | every one in its r22 class |

Unit tests: the fault type table, the stop on a pending SIGKILL, the
errno mapping. x86_64 unit suite 3215 of 3215.

## The full list

Scan r23 (the four cgroup commits, kernel `19b4b4ad2`) against r22:
PASS 1081, CRASH 54, FAIL 180, TCONF 444, TIMEOUT 3. Three cgroup
tests better (`cgroup_core01` PASS, `cgroup_core02` FAIL,
`cgroup_core03` PASS); 23 tests worse, all from `oom02` on, all
"fork-failed": what `oom01` leaves behind holds the memory of that
boot. Run alone on the same kernel (30 tests from `oom01` on, two
boots), every test that answers is in its r22 class.

Scan r24 (all five commits): the totals in the verdict, no kernel
panic, no boot lost. The five tests reported worse:

| Test | r22 | r24 | Alone, this kernel | Alone, kernel before | Reading |
| --- | --- | --- | --- | --- | --- |
| `getrusage04` | PASS | FAIL | FAIL, PASS | PASS, FAIL | a timing check that fails in about half of the runs on either kernel |
| `kmsg01` | FAIL | FAIL | FAIL, FAIL | FAIL, FAIL | the same failure in every run; the scan's class differs (TIMEOUT against FAIL) |
| `renameat01` | TCONF | FAIL | TCONF, TCONF | TCONF, TCONF | the scan's one run differs from four runs alone |
| `select02` | PASS | PASS | PASS, PASS | FAIL, PASS; FAIL, FAIL in a third boot | a timing check with a threshold of 401 µs on a 1000 µs sleep |
| `send02` | PASS | FAIL | PASS, PASS | PASS, PASS | not reproduced in four runs alone |

None of the five touches a path this batch changes (the cgroup files,
the populate loop of mlock).

## Gates

All on the tip of the batch (`7ddc68a06`). The kernel before it is
main `6c8f49e14`, built for the comparison in a worktree of its own.

| Check | Result |
| --- | --- |
| Builds | x86_64 release, x86_64 debug, riscv64: rc 0 (`make ci`); aarch64: rc 0 |
| Unit suites | x86_64 3215 of 3215; riscv64 3330 of 3330 |
| Boot regression of `make ci` | x86_64 with KVM and riscv64 with TCG: one banner, no panic, the script runs (PASS) |
| Stress phase of `make ci` | fsfuzz window of 240 s, no panic (PASS) |
| LTP, the full list of 1795 tests, debug kernel (r24) | PASS 1097 against 1097 on main, CRASH 26 against 33; no kernel panic, no boot lost |
| LTP sample of `make ci` (release kernel, 8 GB, 8 vCPUs) | 11 of 11 rc 0, in the automated run and in a run alone; the phase's own verdict was SKIP, a defect of the tool (below) |
| Tier 1, release kernel (`make ci`) | 25 of 26 rows in band: boot clean, census TERM 8 and REFUSED 0, tick 100 per second on both CPUs, idle share 96.5 (floor 91.3), context switches 2912 per second, reclaim 0, free memory 1592 MB (floor 1441); null 70 ns, clock_gettime 88 ns, read 417 ns, write 74 ns, nanosleep of 1 ms p99 1.062 ms. The 26th row is the syscall rate, 3723 against a band of 7067 ± 1413: the row divides the records left in the trace ring by the window while the ring drops records (35,185 here), the defect recorded in the report of 2026-12-12; it reads below the band on main as well, and the batch does not touch the syscall entry |
| Tier 2, pbench | every row within ± 20 percent of main, same hour, two boards each, interleaved (the table below) |

Tier 2 against the tool's own anchors: eight rows FAIL, all on the
fast side (null 0.050 against 0.300 µs, mkdir + rmdir 55.5 against
216.7). The anchors are the round-7 re-bank, and the tool says so
("treat FAIL as a lead"); the comparison that decides is the one
against the kernel before, in µs, medians:

| Row | Main, two boards | This batch, two boards | Mean |
| --- | --- | --- | --- |
| null call | 0.050, 0.050 | 0.050, 0.050 | 0 |
| clock_gettime | 0.070, 0.070 | 0.070, 0.070 | 0 |
| context switch | 0.235, 0.235 | 0.235, 0.235 | 0 |
| fork + exit | 49.5, 47.4 | 47.7, 47.3 | − 1.9 % |
| fork + exec | 86.7, 86.9 | 88.3, 86.0 | + 0.4 % |
| COW fault | 0.661, 0.631 | 0.661, 0.641 | + 0.8 % |
| pipe round trip | 0.240, 0.230 | 0.230, 0.210 | − 6.4 % |
| stat | 0.391, 0.391 | 0.381, 0.391 | − 1.3 % |
| open + close | 0.791, 0.822 | 0.791, 0.741 | − 5.0 % |
| open + cached read + close | 1.122, 1.162 | 1.182, 1.192 | + 3.9 % |
| getdents | 36.2, 36.7 | 36.6, 35.7 | − 0.9 % |
| append | 0.741, 0.741 | 0.761, 0.771 | + 3.4 % |
| mkdir + rmdir | 42.7, 46.7 | 50.3, 49.5 | + 11.7 % |
| unlink | 13.2, 11.5 | 11.2, 11.6 | − 8.0 % |
| write + fsync | 6433, 6064 | 5820, 6003 | − 5.4 % |
| sleep of 1 ms | 3.588, 3.588 | 3.611, 3.588 | + 0.3 % |

The eleven rows of P5 (pipes and sockets) read 0.210 to 0.551 µs and
differ by at most 2 percent; tick rate 200 per second on both. The
row on the slow side beyond the noise of the others is mkdir + rmdir:
the same image of this batch read 55.5 in the first board of the
evening and 50.3 and 49.5 in these two, and yesterday's two kernels
read 57.0 and 41.5; the batch changes nothing on that path.

Two things the gates showed that are not this batch's:

- **The LTP sample's verdict.** After `SCAN_DONE` the kernel of that
  boot printed hard-lockup reports from two CPUs at once, through the
  writer that does not lock, and the report carried bytes that are not
  text. `grep` then took the log for a binary file, printed no result
  line, and the phase read "no RES rows". The sample had passed: 11
  result rows, all rc 0. `run1.sh` and `run1-x86.sh` read the log as
  text now (`grep -a`).
- **The reports themselves.** `BUG: hard lockup - CPU#N ... ticks
  frozen` on the NMI watchdog's own sender threads (`nmiwd/5`,
  `nmiwd/7`), RIP in `nmiwd_fn` (`send_pass`), interrupts enabled at
  the interrupted instruction. They come after the tests are over, on
  the release kernel with 8 vCPUs in two boots of two, and on main's
  own debug kernel with 8 vCPUs in one of one; not in one boot of this
  batch's debug kernel with 8 vCPUs, not in a boot with the same
  release kernel and nothing run (140 s), and not with 2 vCPUs on
  either kernel. It is on main before this batch. Whether the thread
  is stuck or the CPU's tick stopped is open.

## What is still open

- `cgroup_core02` fails at `test_lesser_ns_open`: the write must be
  judged with the cgroup namespace of the task that opened the file
  (`ctx->ns` in `__cgroup_procs_write`; with `nsdelegate` on the
  hierarchy the answer is ENOENT). There is no cgroup namespace here,
  and `CLONE_NEWCGROUP` is accepted as a no-op, which is also why the
  test runs instead of skipping.
- `cgroup.procs` migrates one task, not the thread group.
- **The runner of a scan, pid 1 of the guest, exited during `oom01` on
  the kernels before the fix** (two boots, section above). On the
  fixed kernel none of the 19 boots of r24 shows it; the fix does not
  address it, and the mechanism is not established: the exit came
  right after a page fault of pid 1 that found no memory, without a
  line of the OOM killer. `fault_oom_kill_or_retry` lets the faulting
  task die after three kill attempts of its own; whether that rule
  took pid 1 here is to be settled with a reproducer.
- **On x86_64 a power off parks the calling CPU and nothing else.**
  After the line `Power down` the other tasks of the guest run on (the
  same two boots). `machine_park()` is the stand-in the restart path
  replaced with a real reset; the power-off path still uses it. It is
  also why a unit-suite run on x86_64 returns at the wrapper's 600 s
  limit and not when the kernel halts.
- The hard-lockup reports of the watchdog's sender threads with 8
  vCPUs (section "Gates").
- A failed allocation runs the deep pre-OOM drain about 80 times per
  second and frees nothing when nothing is clean; 19322 runs in the
  wedged boot. The drain prints one line per 100 ms, so the line
  count is not the run count.
- `populate_span` skips an address whose page-table walk returns an
  entry. If the walk answers for a swap entry as well, a locked page
  that is in swap stays there until its next access (not checked).
- A fork of a process with pages in swap: the child got blank pages
  (data loss; the next round).
