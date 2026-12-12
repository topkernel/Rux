# Retrospective: OH-boot path_lookup panic, 2026-12-11 (corrected after bisection)

> **Correction, 2026-12-12.** The boot verdicts below ("2/2 clean
> boots") were taken in the debug/trace configuration (debug kernel,
> 4 vCPUs, modified system image). On the stock flow the same trees
> never reach the lock screen: the first bad commit is 4de46184a,
> listed below as an innocent ACL revert, and the boot dies of kernel
> heap exhaustion during a directory walk, not of the panic described
> here. See `2026-12-12-oh-boot-stock-image-bisect.md`.

## Final verdict (supersedes the first version of this report)

- **Trigger (why this week and not before): commit e64901a83 (slub_debug
  red zones, pushed 12-11 morning) shifted boot timing/allocation
  cadence enough to make a latent race deterministic.** Proven by a
  four-kernel bisection, two boots each:
  - c97e19048 (removals + ACL revert + walk rewrite, NO red-zone,
    NO printk-time): 2/2 clean boots past sysfs into service start.
  - 04096b841 (c97e19048 + printk time stamps only): 2/2 clean.
  - any tree containing e64901a83: 100% panic at the same walk, same
    victim address, across six kernel builds and dozens of boots.
- **The defect itself is NOT new code: it is the reader-bank walk
  machinery's liveness protocol (692e76238, 11-02) holding a raw
  mirror across a window where the retirement drain can free the
  object.** e64901a83 only widened the window to always-hit. With
  slub_debug absent from the OH cmdline, slub_on() is false and the
  red-zone is behavior-neutral: its per-handout check call and the
  binary layout shift are pure timing.
- **The first attribution in this report (commit 9b417b45b, the
  symlink-walk rewrite) was wrong and has been rolled back.** Evidence:
  (a) the panic persisted after reverting 9b417b45b; (b) two
  independent clean-boot proofs with the rewrite present (the other
  lane's 08:36 A/B control reaching appspawn; this lane's c97e19048
  bisection 2/2). The rewrite fixed a real bug (acct01
  symlink-recursion stack overflow) and is re-applied.

## What the panic actually is

`BUG: kernel illegal instruction` at a shared ud2 in path_lookup's
cold tail: panic=abort compiles every Arc::clone underflow check
(`lock incq` result <= 0) to that one trap; 31 inlined clone sites
jump to it. Pristine-register capture (hardware breakpoint at the
ud2, stopped-boot session) shows the failing clone's target pointer
is either the physmap base (0xffff888000000000) or a live object's
interior (base+0x98), i.e. an Arc pointer read from a word whose
low half holds a u32 lock value (0/1) and whose high half holds the
0xffff8880 remnant of a previously stored heap pointer. A reader
using a field layout inconsistent with the writer's turns that word
into a bogus Arc and clones it. Hardware watchpoints on the word saw
only legitimate writes (construction, set_inode, walk locks); the
victim memory was never painted by a free in the observed window
(slub_debug is off in these boots, so free-paint is blind), so the
faulting reader derives its pointer from a stale mirror, not from
watching the victim mutate.

## Timeline

| when | commit | what |
|------|--------|------|
| 11-01/02 | 5542a7b69, 3f377d133 + 724867a09 (revert) + 692e76238 | perf-path lane: lock-free dentry walk lands, reverted once, re-lands. Introduces WalkClaim reader banks, child memo slots, deferred retirement. |
| 12-09/10 | 41f48b8d3, e55562fc2, e5bec67b4 | ACL round lands eagerly inside create_vfs_inode_in under EXT4_BIG_LOCK. |
| 12-11 00:26 | 9b417b45b | symlink walk rewritten iteratively (acct01 recursion fix). Innocent, see above. |
| 12-11 05:45-08:06 | d3a2b2e41, cac0ed463, 4f1434d43, a65ed08d8 | hunt/instrument removals (mainline session). |
| 12-11 08:36 | 4de46184a | ACL revert, convicted by the other lane's OH A/B battery (EXT4_BIG_LOCK stall). |
| 12-11 ~06:00 | e64901a83 (this lane) | **slub_debug red zones + layout audits: the bisection trigger.** |
| 12-11 ~06:00 | 04096b841 (this lane) | printk.time boot stamps, bisects clean. |
| 12-11 09:19/11:06 | 08ff90452, c97e19048 | defect-fix merges origin/main; the lane rebases onto c97e19048. |
| 12-11 11:40+ | (this lane) | first OH boots on the rebased kernel panic 100% at the same site. |

## Process gaps this exposed

1. **e64901a83 landed without an OH boot.** It passed the suite and
   dual-arch builds, and is behavior-neutral with slub_debug off,
   but the merge gate's boot dimension was not executed for it. The
   red-zone returns to main only together with the real liveness fix
   and an OH-boot run.
2. **The first attribution was published before a falsification test
   ran.** The revert of 9b417b45b was committed on the strength of
   timeline correlation; a single revert-and-boot falsified it. The
   corrected sequence is: revert -> boot -> only then update the
   written record.
3. **Timing-sensitive races need a deterministic on/off reproduction
   lever.** The red-zone commit accidentally became one (present =
   panic, absent = clean), which turned every later experiment into a
   five-minute boot instead of a lottery.

## Fixes landed in this correction round (this lane)

1. Revert of the revert: 9b417b45b's iterative walk is re-applied.
2. INV-VFS-WALK-2/3 (vfs.rs): the walk position and the carried inode
   are owned Arcs end to end: no raw-only states, no raw mirror held
   across claim-drop windows. This shrinks the exposed surface but is
   NOT the full fix for the machinery hole.
3. The red-zone commit e64901a83 reverted (interim); OH boots clean
   again 2/2. It re-lands with the liveness fix.
4. Timer saturation in the HPET-not-ready fallback (scribbled JIFFIES
   no longer panics the debug build).

## Open items

1. **The real fix: defer the LAST release of fs objects (reference
   dput -> RCU-free shape).** The retire park only covers mutator
   paths; any plain Arc drop that reaches zero frees synchronously
   under live readers. The sound form is a fs-scoped refcount type
   (or an RCU-deferred free hook) so no release path can free under a
   WalkClaim. Then re-land the red-zone.
2. The JIFFIES scribble source remains unidentified.
3. The persist write-back (stash) depends on the ACL lazy form.
