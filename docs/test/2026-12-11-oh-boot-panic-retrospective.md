# Retrospective: OH-boot panic after the ACL revert and the symlink-walk rewrite (2026-12-11)

## What happened

The OH debug-image boot panics immediately after "fs: sysfs mounted
/sys" with an illegal-instruction (BUG) inside `path_lookup` — an
`Option::unwrap()` on `None` in the dentry-walk loop. The panic site
moves by a few hundred bytes every time one unwrap site is fixed
(+0x456f → +0x45d2 → +0x4693), which is the signature of a code path
whose guard conditions changed under it, not of a single bad
instruction.

The same kernel shape also trips a debug-build multiply-overflow panic
at `drivers/timer/x86_64.rs:283` (`get_jiffies() * TIME_SLICE_TICKS`)
in the HPET-not-ready fallback — `JIFFIES` carries a scribbled value at
that point instead of the ~12 ticks a 0.12-second boot should have.

## Timeline (all times 12-10/12-11, commits on origin/main)

| when | commit | what |
|------|--------|------|
| 11-01/02 | 5542a7b69, 3f377d133 + 724867a09 (revert) + 692e76238 | perf-path lane: lock-free dentry walk lands, is reverted once, re-lands. Introduces the hit arm that sets `current = None` ("position map-held"). |
| 12-09/10 | 41f48b8d3, e55562fc2, e5bec67b4 (merged 3d306e4ab) | ACL round: xattr read at iget, ACL permission check, default-ACL inheritance — all eagerly done inside `create_vfs_inode_in` under EXT4_BIG_LOCK. |
| 12-10 | 8b126f3ce | deadlock watchdog prints its task snapshot unconditionally (this lane). |
| 12-11 00:26 | 9b417b45b (fsfix/defect-fix lane) | **symlink walk rewritten iteratively (468 lines changed in vfs.rs)** — reworks how `current` is threaded through the loop, including where it may be `None`. |
| 12-11 08:36 | 4de46184a (defect-fix lane) | **Revert of the ACL three** — convicted by an OH-boot A/B battery (userdata disk wedge, init D-sleeps inside EXT4_BIG_LOCK, 3/3 boots; the same kernel minus the three reaches appspawn with 26.4K requests). Removes the eager per-inode xattr/ACL work from `create_vfs_inode_in`. |
| 12-11 09:19 | 08ff90452 | defect-fix merges origin/main — **9b417b45b's rewritten walk and 4de46184a's revert now coexist on main for the first time**. |
| 12-11 11:06 | c97e19048 | hunt-machinery removal; main is now the tree this lane rebased onto. |
| 12-11 11:40+ | (this lane) | first OH boot on the rebased kernel reproduces the path_lookup panic; three unwrap sites fixed, panic moves each time; JIFFIES scribble found via the timer overflow panic. |

## Why main panicked: the two changes met

Neither commit alone panics on the hardware:

- Before 12-11, the tree had the eager ACL population plus the
  pre-rewrite walk. OH boots reached the launcher (with the EXT4_BIG_LOCK
  stall the A/B battery later convicted, but no path_lookup panic).
- The A/B battery's control kernel (the three ACL commits removed, the
  walk rewrite absent) booted to appspawn cleanly (26,449 requests).

The panic appeared when **both** landed on main:

1. **4de46184a** removed the eager per-inode work from the
   EXT4_BIG_LOCK section, which changed the boot's allocation and
   scheduling interleaving (the timings this lane measured — the
   setattr storm, the dcache churn — all shifted).
2. **9b417b45b** rewrote the walk's `current` management with a new
   invariant (current may be None across a hit arm, re-materialized
   from `current_raw` at specific points). Several arms of the loop
   still call `.unwrap()`/`.expect()` on `current` at points the new
   interleaving can reach with `current == None`.

The result is an Option::unwrap panic inside `path_lookup` on the OH
boot's sysfs-era walk sequence — reachable only with both changes
present, which is why no single-commit test caught it.

## Were the merges tested?

- **9b417b45b**: the author ran the LTP suite on the kernel (first-200
  rescan PASS 87 / TCONF 56 / FAIL 20 / CRASH 13 / EXECFAIL 22 /
  TIMEOUT 2; symlink01/lstat01/linkat01 green) and reported zero stack
  overflows and zero deadlocks. **No OH boot** was part of that
  validation — the panic's trigger sequence (sysfs-era walk with the
  post-revert interleaving) does not occur in the LTP path set.
- **4de46184a**: validated by the A/B battery (OH boot with and
  without the three commits) — the control booted to appspawn **with
  the pre-rewrite walk**, so the interaction was invisible there too.
- The mainline merge (08ff90452/c97e19048) carried both into main
  without a combined OH-boot run on the merged tree.

## Why the panic message is missing from serial

The BUG dump prints, then `panic_on_oops` fires `panic!("Fatal
exception")`, the panic handler sees `current == None`/pid 0 (idle
task) and re-panics with "Attempted to kill the idle task!" — which
overwrites the first panic's message in the report. The original
`Option::unwrap` message ("called `Option::unwrap()` on a `None`
value" at vfs.rs:3028/2557) is only recoverable from the register
window (RDI names the Location pair pointing at "kernel/src/fs/vfs.rs").

## Fixes applied so far (this lane)

1. Three `current == None` guards added in the walk loop (loop-start
   claim re-acquire, tail re-acquire, symlink arm, trace branch) — each
   rebuilds the owned Arc from the `current_raw` mirror instead of
   unwrapping None.
2. The timer fallback multiply saturated (`get_jiffies().saturating_mul`)
   so a scribbled JIFFIES degrades to a clamped time instead of
   panicking.
3. grq_layout/task_layout audit tests added (repr(Rust) reordering
   pinned: GRQ rt_rq@0/lock@1768; the RT-HEADS re-link's init cycle is
   legal against the real layout — the earlier "GRQ scribbled" reading
   was a layout-assumption error, not corruption).

## Open items

1. After the three guards, the panic still moves (a fourth unwrap or a
   None-propagation path remains) — the walk's `current` management
   needs a single-owner redesign rather than per-site guards.
2. The JIFFIES scribble source is unidentified (same family as the
   lock-word scribbles: pid-sized values in unrelated statics).
3. The root-cause conviction of the ACL three is a working hypothesis
   ("the added per-inode work inside the global-mutex section"), not a
   proven chain — the lazy re-implementation will confirm it.
4. The ACL feature returns as a lazy, reference-shaped read path
   (ext4_get_acl at permission-check time); the persist write-back in
   this lane's stash depends on that shape and will be re-done on top
   of it.
