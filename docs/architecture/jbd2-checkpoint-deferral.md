# JBD2 deferred checkpointing — design

Status: design, not implemented. Root-cause doc for the pbench
p6_unlink stall tail (40-55 ms windows every ~384 unlinks). The 12-10
hand-over round (57ee3406e, which moved the commit off the caller onto
the commit thread) was REVERTED by b8d9811c0: letting revoke-carrying
transactions onto the thread runs the journal-area slow path in kthread
context for the first time and wedges the userdata disk (device stops
completing; init D-sleeps under EXT4_BIG_LOCK; the boot stalls — see
the revert message for the A/B numbers). The write-through stalls this
document targets are therefore still present; the redesign below is
the path that removes them without moving the slow path onto the
thread.

## The measured problem

`PBENCH p6_unlink` (1000 unlinks, ~11 us median) carries three
~40-55 ms stalls at evenly spaced positions (slow_i=161/545/929 on
ticks3, 225/609/993 on ticks1 — the spacing tracks the dirty-buffer
cadence, not the revoke count). The window is the commit thread's
write-through batch: when the running transaction's dirty-buffer count
reaches lazy_commit_max_buffers (1024), the batch hands over to the
thread, and the thread's commit synchronously writes every registered
metadata buffer to its FINAL location before the commit block lands
(~1024 buffers x random-position syncs ~= 40 ms).

## The current shape (commit.rs)

Both commit paths (fast/revoke-free and slow/revoke-carrying) run a
write-through pass BEFORE the journal-area copies and the commit
block:

- fast path: `sync_dirty_blocks_batched(device, &blocks)` — the
  registered buffers to their final positions.
- slow path: identical batch first ("the registered buffers reach
  their final locations identically on both paths"), then the
  journal-area copies (descriptor + data blocks + revoke blocks + commit
  block).

Phase 4 then advances j_tail to j_head immediately: the transaction is
"fully checkpointed the moment it commits" — the log never fills
because every commit is self-checkpointing. That is why the log never
wraps and why there is no checkpoint thread.

## The reference shape (fs/jbd2/commit.c, 6.6)

1. Phase 2: descriptor blocks + metadata copies written to the JOURNAL
   area (jbd2_journal_write_metadata_buffer), sequential log writes.
2. Wait for the journal-area I/O.
3. Commit block.
4. Phase 3+: the written-back buffers move to the transaction's
   CHECKPOINT LIST — their final-position writes happen in the
   checkpoint phase (jbd2_journal_log_do_checkpoint), driven by the
   commit thread after the commit block, and on log-space pressure
   (start_this_handle waits for checkpoints when j_free runs low).
5. j_tail advances only after the checkpoint completes for the
   covered range (jbd2_update_log_tail).

Durability invariant: once the COMMIT BLOCK is durable, the journal
copies alone are authoritative — recovery (jbd2_journal_recover)
replays committed transactions onto final positions, idempotently.
Final-position writes are a redo pass that can run anytime after the
commit block, in any order, repeatedly.

## The redesign

1. Drop both write-through passes from the commit paths. Phase 2 keeps
   ONLY the journal-area copies (descriptor + data copies + revoke
   blocks + commit block). The metadata buffer_heads move to a
   checkpoint list (t_checkpoint_list on the transaction, moved to the
   journal's checkpoint list at commit completion — the reference's
   shape).
2. Checkpoint execution: the commit thread processes the checkpoint
   list after the commit block lands (Phase 3 in the reference), and
   on log-space pressure (start_this_handle finds j_free short ->
   jbd2_journal_log_do_checkpoint equivalent before retrying). A
   background checkpoint pass (idle-time writeback) is optional and
   can come later; the pressure path alone is correct.
3. j_tail semantics change: j_tail advances when the checkpoint
   covering the tail range completes, not when the commit lands.
   start_this_handle's credit computation already bounds by j_free —
   with deferred checkpoints j_free shrinks between commits, so the
   pressure path is load-bearing.
4. Phase 2.5 (data=ordered flush) is UNCHANGED: data blocks still
   reach their final locations before the commit block in ordered
   mode. Only metadata final-position writes are deferred.
5. Recovery (recovery.rs) is unchanged: it replays committed
   transactions from the journal copies onto final positions — which
   is exactly what the checkpoint would have done. No format change:
   the on-disk journal layout is identical to what Phase 2 already
   writes.

## Crash-window analysis (data-corruption P0 doctrine)

- Crash before the commit block: the transaction is not committed;
  recovery ignores it; final positions hold the pre-transaction state.
  Identical to today.
- Crash after the commit block, before checkpoint: final positions
  hold stale data for the committed buffers; recovery replays the
  journal copies over them. Correct — this is the invariant the
  journal exists for. Today this window is empty (write-through
  before the commit block), after the redesign it is the norm and the
  recovery path must be exercised for it.
- Ordering: a buffer's final-position write may only start after its
  journal copy is durable (the commit block). The checkpoint phase
  runs after the commit block by construction. Reordered final
  writes across two committed transactions are safe (redo is
  idempotent and later transactions overwrite earlier ones — the
  reference's checkpoint ordering relies on the same property).
- fsync: an fsync caller's durability obligation covers its OWN
  buffers to final positions in the reference (jbd2_journal_commit +
  the fsync flushes) — the h_sync path's direct per-block syncs stay
  unchanged (they already write through under the caller's own
  obligation).

## Verification plan

1. Suite (3223) — the ext4/journal families.
2. Journal stress patterns from the journal-life fix: create-cfs
   900/900 x3, create-fsync 300/300, create-dirsync 300/300,
   journal-less control, e2fsck clean on the image after power-loss
   points.
3. The fsfuzz fleet (32 classes) — the crash-window classes hit here.
4. Power-loss (reboot without sync) at randomized points during the
   unlink battery, then host e2fsck + replay verification: every
   committed transaction present, no torn metadata.
5. pbench p6_unlink: expect the p99 tail to collapse (the write-through
   batch moves to the checkpoint phase, off the unlink caller's
   critical path) and p_ticks unchanged.

## Effort

- commit.rs: remove both write-through passes, add the checkpoint
  list plumbing (~200 lines, the buffers already flow through the
  journal-copy path that builds the shadow pairing).
- checkpoint execution: the pressure path in start_this_handle + the
  thread-side pass (~300 lines; the reference's
  jbd2_journal_log_do_checkpoint is the map).
- recovery: already compatible (verify only).
- Total: the fs/perf redesign project scoped in the 12-10 round; the
  data-corruption P0 verification battery above is the bulk of the
  work.
