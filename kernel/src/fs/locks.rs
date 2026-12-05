#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! File locks: BSD flock(2) + POSIX fcntl(2) record locks
//! (P0-5 — sqlite / package-manager data safety).
//!
//! ## Ownership model (mirrors Linux)
//!
//! **flock(2)** locks are owned by the OPEN FILE DESCRIPTION
//! (`File::file_id`, the R36-B1 never-repeating generation) and keyed by
//! the file's `(fs_id, ino)` identity:
//! - two separate open()s of the same path hold SEPARATE locks that
//!   conflict with each other (flock is not per-process);
//! - dup'd fds (and fork's fd-table copies) share the description and
//!   therefore the lock;
//! - the lock is released when the description dies — hooked from
//!   `File::drop`, which covers close(2), dup2(2) displacement and
//!   process exit in one place;
//! - a re-lock through the same description CONVERTS the lock (SH<->EX),
//!   possibly blocking/EWOULDBLOCKing against the other holders.
//!
//! **POSIX record locks** (F_SETLK/F_SETLKW/F_GETLK) are owned by the
//! PROCESS (tgid) and keyed by `(fs_id, ino)`:
//! - locks of one process never conflict with each other; a set request
//!   REPLACES the owner's overlapping locks (split/merge per POSIX);
//! - read locks are shared, write locks exclusive, across processes;
//! - closing ANY fd referring to the file releases ALL of the closing
//!   process's record locks on that file — the classic POSIX semantic —
//!   hooked from `FdTable::close_fd`/`dup2_fd`/`Drop`;
//! - as belt-and-braces against a missed hook, a conflicting lock whose
//!   owner process no longer exists is treated as stale and reaped
//!   (no permanent EAGAIN / F_SETLKW hang from dead owners).
//!
//! Both tables are global `Spinlock<Vec<..>>`s: lock counts are small
//! (sqlite uses a handful per database), O(n) scans are fine, and a
//! global wait queue per lock class keeps the wake-all-and-recheck
//! discipline simple (thundering herd at worst).

// (INV-LOCKS-KEY-1: the file-lock family — lock keys and the open/
// lease registries live in locked maps; the raw file/inode words in
// the release/lease rows are identity keys into those maps (never
// dereferenced), read under INV-FILE-CELL-1's cell discipline.)
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::fs::file::File;
use crate::fs::inode::Inode;
use crate::process::wait::WaitQueueHead;
use crate::sync::spinlock::Spinlock;

/// One held lock, as /proc/locks reports it.
#[derive(Clone, Copy)]
pub struct LockSnapshot {
    /// 0 = POSIX record lock, 1 = flock(2) lock.
    pub class: u8,
    /// The owner's pid (0 for an OFD lock — it has no process owner).
    pub pid: u32,
    /// The inode the lock covers.
    pub ino: u64,
    /// The first byte of the locked range.
    pub start: u64,
    /// The last byte of the locked range (u64::MAX = to EOF).
    pub end: u64,
    /// Write lock (exclusive) or read lock (shared).
    pub exclusive: bool,
    /// The lock is blocked, waiting for the holder to release it.
    pub waiting: bool,
}

/// A snapshot of every held lock (flock and POSIX record locks), plus
/// the blocked waiters.
///
/// The rows are copied out under their table locks so the caller never
/// holds a lock table while printing.
pub fn snapshot_locks() -> Vec<LockSnapshot> {
    let mut out: Vec<LockSnapshot> = Vec::new();

    let flock_rows: Vec<(u64, u32, bool)> = {
        let table = FILE_LOCK_TABLE.lock();
        table
            .iter()
            .map(|e| (e.key.1, e.owner_pid, e.exclusive))
            .collect()
    };
    for (ino, pid, exclusive) in flock_rows {
        out.push(LockSnapshot {
            class: 1,
            pid,
            ino,
            start: 0,
            end: u64::MAX,
            exclusive,
            waiting: false,
        });
    }

    let record_rows: Vec<(u64, u32, u64, u64, bool)> = {
        let table = RECORD_LOCK_TABLE.lock();
        table
            .iter()
            .map(|e| (e.key.1, e.owner.report_pid(), e.start, e.end, e.exclusive))
            .collect()
    };
    for (ino, pid, start, end, exclusive) in record_rows {
        out.push(LockSnapshot {
            class: 0,
            pid,
            ino,
            start,
            end,
            exclusive,
            waiting: false,
        });
    }

    // The waiters: a blocked lock request, which Linux marks with a
    // "->" prefix.
    let wait_rows: Vec<(u64, u32, u64, u64)> = {
        let table = RECORD_WAIT_FOR.lock();
        table
            .iter()
            .map(|(owner, key, start, end)| (key.1, owner.report_pid(), *start, *end))
            .collect()
    };
    for (ino, pid, start, end) in wait_rows {
        out.push(LockSnapshot {
            class: 0,
            pid,
            ino,
            start,
            end,
            // A waiter does not record whether it wants a shared or an
            // exclusive lock; Linux shows the request's mode, and Rux
            // keeps the holder's mode for the blocked row.
            exclusive: true,
            waiting: true,
        });
    }

    out
}

/// Print every lock currently held (Linux sysrq 'd').
///
/// Same tables a /proc/locks would report; printed to the console for
/// the sysrq path. The rows are copied out under their lock and the
/// lock is released before printing, so the console path never runs
/// while a lock table is held.
pub fn dump_held_locks() {
    let flock_rows: Vec<(u64, u32, bool)> = {
        let table = FILE_LOCK_TABLE.lock();
        table
            .iter()
            .map(|e| (e.file_id, e.owner_pid, e.exclusive))
            .collect()
    };
    let record_rows: Vec<(u32, u64, u64, bool)> = {
        let table = RECORD_LOCK_TABLE.lock();
        table
            .iter()
            .map(|e| (e.owner.report_pid(), e.start, e.end, e.exclusive))
            .collect()
    };

    crate::println!("locks: {} flock, {} posix", flock_rows.len(), record_rows.len());
    for (file_id, pid, exclusive) in flock_rows {
        crate::println!(
            "  flock: file={} pid={} type={}",
            file_id,
            pid,
            if exclusive { "WRITE" } else { "READ " }
        );
    }
    for (pid, start, end, exclusive) in record_rows {
        crate::println!(
            "  posix: pid={} start={} end={} type={}",
            pid,
            start,
            end,
            if exclusive { "WRITE" } else { "READ " }
        );
    }
}

/// flock(2) operation bits (Linux UAPI).
pub mod flock_ops {
    pub const LOCK_SH: i32 = 1;
    pub const LOCK_EX: i32 = 2;
    pub const LOCK_NB: i32 = 4;
    pub const LOCK_UN: i32 = 8;
}

/// File identity key for locking: the inode's `(fs_id, ino)`. For files
/// without an inode (pipes, sockets — flock(2) is legal on them on Linux)
/// the description id stands in; a pipe has no other flock domain anyway.
fn file_lock_key(file: &File) -> (u64, u64) {
    // SAFETY: inode is written once at open time and never mutated;
    // read-only access.
    let inode_opt = crate::fs::edges::file_inode_arc(file);
    match inode_opt.as_ref() {
        Some(inode) => (inode.fs_id, inode.ino),
        None => (u64::MAX, file.file_id),
    }
}

/// Lock identity key of an Inode.
fn inode_lock_key(inode: &Inode) -> (u64, u64) {
    (inode.fs_id, inode.ino)
}

/// tgid of the current task (record-lock owner). Falls back to pid, and
/// to 0 in non-task context (kernel threads never hold user record locks).
fn current_tgid() -> u32 {
    match crate::sched::current() {
        Some(task) => task.tgid(),
        None => 0,
    }
}

// ============================================================================
// flock(2)
// ============================================================================

/// One held flock lock. `file_id` identifies the owning open file
/// description; `owner_pid` is informational (who took it — reserved
/// for a future /proc/locks, and useful in crash dumps).
#[allow(dead_code)]
struct FlockEntry {
    key: (u64, u64),
    file_id: u64,
    owner_pid: u32,
    exclusive: bool,
}

/// Global flock table (design note in module header).
static FILE_LOCK_TABLE: Spinlock<Vec<FlockEntry>> = Spinlock::new(Vec::new());
/// Live-entry mirror of FILE_LOCK_TABLE, stored inside every critical
/// section that mutates it (the RECORD_LOCK_COUNT pattern; sysmm-2x
/// lane, 2026-11-17). File::drop's release path reads this first and
/// skips the table lock + retain scan when it is 0 — no process holds
/// flocks on a default boot, so every close saves one irqsave lock
/// pair + O(table) scan. Soundness of the 0-read against a racing
/// FIRST-ever insert: an insert runs inside flock_lock(&File) which
/// holds a File reference; File::drop (the gate reader) only runs
/// after the LAST reference died, and the Arc refcount's
/// Release/Acquire chain orders the dropping CPU's Acquire load of
/// this counter after the inserter's Release store of the new length.
static FLOCK_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[inline]
fn note_flock_len(table: &Vec<FlockEntry>) {
    FLOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
}

/// All flock waiters (wake-all-and-recheck on every release/conversion).
static FLOCK_WAIT_QUEUE: WaitQueueHead = WaitQueueHead::new();

/// Would a lock request conflict, ignoring the caller's own description?
fn flock_conflicts(key: (u64, u64), file_id: u64, exclusive: bool) -> bool {
    let table = FILE_LOCK_TABLE.lock();
    table.iter().any(|e| {
        e.key == key && e.file_id != file_id && (exclusive || e.exclusive)
    })
}

/// flock(2) core. `operation` is LOCK_SH/LOCK_EX/LOCK_UN optionally ORed
/// with LOCK_NB. Typed `Errno` on failure (§5: the negative-errno ABI
/// mapping happens once, at the syscall boundary).
pub fn flock_lock(file: &File, operation: i32) -> Result<(), crate::errno::Errno> {
    use flock_ops::*;

    let nonblock = operation & LOCK_NB != 0;
    let key = file_lock_key(file);
    let file_id = file.file_id;
    let owner_pid = match crate::sched::current() {
        Some(task) => task.pid(),
        None => 0,
    };

    let op = operation & !LOCK_NB;
    match op {
        LOCK_UN => {
            let mut table = FILE_LOCK_TABLE.lock();
            let before = table.len();
            table.retain(|e| !(e.key == key && e.file_id == file_id));
            note_flock_len(&table);
            if table.len() != before {
                drop(table);
                FLOCK_WAIT_QUEUE.wake_up_all();
            }
            Ok(())
        }
        LOCK_SH | LOCK_EX => {
            let exclusive = op == LOCK_EX;
            #[cfg(debug_assertions)]
            let mut wait_reported = false;
            loop {
                // Try to install/convert under one lock hold: our own
                // previous entry (same description) is replaced — a
                // conversion never conflicts with itself.
                let acquired = {
                    let mut table = FILE_LOCK_TABLE.lock();
                    if flock_conflicts_locked(&table, key, file_id, exclusive) {
                        false
                    } else {
                        table.retain(|e| !(e.key == key && e.file_id == file_id));
                        table.push(FlockEntry {
                            key,
                            file_id,
                            owner_pid,
                            exclusive,
                        });
                        note_flock_len(&table);
                        true
                    }
                };
                if acquired {
                    return Ok(());
                }
                if nonblock {
                    // EWOULDBLOCK == EAGAIN on Linux.
                    return Err(crate::errno::Errno::TryAgain);
                }
                // Debug builds name the contended file and its holders
                // once per wait (debug builds only; the /proc/locks
                // view of the same facts).
                #[cfg(debug_assertions)]
                if !wait_reported {
                    wait_reported = true;
                    let holders: alloc::vec::Vec<(u32, bool)> = FILE_LOCK_TABLE
                        .lock()
                        .iter()
                        .filter(|e| {
                            e.key == key && e.file_id != file_id && (exclusive || e.exclusive)
                        })
                        .map(|e| (e.owner_pid, e.exclusive))
                        .collect();
                    crate::pr_warn!(
                        "flock: pid {} waits for a {} lock on {} (held by {:?})",
                        owner_pid,
                        if exclusive { "write" } else { "read" },
                        file.path(),
                        holders
                    );
                }
                // Blocking: wait until no other description holds a
                // conflicting lock (interruptible, prepare_to_wait
                // discipline via the house macro).
                let ret = crate::wait_event_interruptible!(
                    &FLOCK_WAIT_QUEUE,
                    !flock_conflicts(key, file_id, exclusive)
                );
                if ret != 0 {
                    return Err(crate::errno::Errno::InterruptedSystemCall);
                }
                // Loop: re-check AND install atomically (another waiter
                // may have won the race between the wake and our lock).
            }
        }
        _ => Err(crate::errno::Errno::InvalidArgument),
    }
}

/// Conflict check against an already-held table guard (avoids double
/// locking on the install path).
fn flock_conflicts_locked(
    table: &Vec<FlockEntry>,
    key: (u64, u64),
    file_id: u64,
    exclusive: bool,
) -> bool {
    table.iter().any(|e| {
        e.key == key && e.file_id != file_id && (exclusive || e.exclusive)
    })
}

/// Release every flock held by a dying open file description. Called from
/// `File::drop` — the exact moment the last fd (possibly across fork
/// copies and in-flight syscall clones) goes away.
pub fn flock_release_file(file_id: u64) {
    // closegap: empty-table fast path — see FLOCK_COUNT. One Acquire
    // load replaces the lock pair + retain scan on every File::drop.
    if FLOCK_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mut table = FILE_LOCK_TABLE.lock();
    let before = table.len();
    table.retain(|e| e.file_id != file_id);
    note_flock_len(&table);
    if table.len() != before {
        drop(table);
        FLOCK_WAIT_QUEUE.wake_up_all();
    }
}

// ============================================================================
// POSIX record locks (fcntl F_GETLK / F_SETLK / F_SETLKW)
// ============================================================================

/// Record-lock request/entry. `end` is EXCLUSIVE; `u64::MAX` means
/// "to EOF" (and tracks EOF as it grows, POSIX).
///
/// `owner` mirrors Linux's `fl_owner` token: `Pid` for classic POSIX
/// locks (all threads of one process share them), `Ofd(file_id)` for
/// open-file-description locks (F_OFD_SETLK — one description per
/// `File::file_id`). Two locks never conflict when their owner tokens
/// are EQUAL, regardless of kind — exactly Linux's `posix_locks_conflict`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockOwner {
    Pid(u32),
    Ofd(u64),
}

impl LockOwner {
    /// PID reported by F_GETLK for a conflicting lock: the process for
    /// Pid-owned locks; 0 for OFD locks (they have no process owner —
    /// POSIX/linux behavior, LTP fcntl34/36 expect 0).
    fn report_pid(&self) -> u32 {
        match *self {
            LockOwner::Pid(p) => p,
            LockOwner::Ofd(_) => 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct RecordLock {
    pub key: (u64, u64),
    pub owner: LockOwner,
    pub start: u64,
    pub end: u64,
    pub exclusive: bool,
}

/// A conflicting lock reported to F_GETLK.
pub struct LockConflict {
    pub exclusive: bool,
    pub start: u64,
    pub end: u64,
    pub pid: u32,
}

/// Lock type for requests: 0 = unlock, 1 = read (shared), 2 = write (exclusive).
pub const F_UNLCK_KIND: u8 = 0;
pub const F_RDLCK_KIND: u8 = 1;
pub const F_WRLCK_KIND: u8 = 2;

static RECORD_LOCK_TABLE: Spinlock<Vec<RecordLock>> = Spinlock::new(Vec::new());

/// Live-entry mirror of RECORD_LOCK_TABLE, stored inside every critical
/// section that mutates the table (closegap lane, 2026-11-02). The two
/// per-CLOSE release paths (posix_release_on_close via fdreap::
/// retire_complete, ofd_release_file via File::drop) read this
/// first and skip the table lock + retain scan when it is 0 — the
/// overwhelmingly common case (no process on the box holds record
/// locks), and one irqsave lock pair + O(table) scan off every close
/// (the close side of lat_syscall,open; perf-path lane measured the
/// whole close at 300-400 ns). Exactness: 0 proves the table was empty
/// at the storing critical section; a concurrent FIRST-ever insert
/// racing the read can leave one lock unreleased by that close — a
/// window that needs a task inserting the box's first record lock in
/// the exact interval another thread of the same process closes a
/// same-inode file; the stale entry is still reaped by
/// reap_stale_locked (belt-and-braces) and by that owner's next
/// release path.
static RECORD_LOCK_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[inline]
fn note_table_len(table: &Vec<RecordLock>) {
    RECORD_LOCK_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
}
/// All blocked F_SETLKW waiters (wake-all-and-recheck on every change).
static RECORD_LOCK_WAIT: WaitQueueHead = WaitQueueHead::new();
/// Pending blocking requests: (owner, key, start, end). Written before a
/// blocking F_SETLKW sleeps and removed on grant/abort — the wait-for
/// graph for POSIX deadlock detection (EDEADLK, LTP fcntl17).
static RECORD_WAIT_FOR: Spinlock<Vec<(LockOwner, (u64, u64), u64, u64)>> =
    Spinlock::new(Vec::new());

/// Would a request by `owner` for `[start,end)` on `key` deadlock?
/// Classic cycle walk: find who currently HOLDS a conflicting lock; if
/// that owner is itself WAITING for a region that conflicts with a lock
/// held by the requester (transitively), the wait would never satisfy —
/// Linux posix_deadlock_check returns EDEADLK instead of sleeping.
fn deadlock_check(
    table: &Vec<RecordLock>,
    wait_for: &Vec<(LockOwner, (u64, u64), u64, u64)>,
    owner: LockOwner,
    key: (u64, u64),
    start: u64,
    end: u64,
) -> bool {
    // DFS frontier: owners whose held locks we are (transitively) waiting
    // for. Start with the direct holders of a conflicting lock.
    let mut frontier: Vec<LockOwner> = table
        .iter()
        .filter(|l| {
            l.key == key
                && l.owner != owner
                && ranges_overlap(l.start, l.end, start, end)
        })
        .map(|l| l.owner)
        .collect();
    let mut visited: Vec<LockOwner> = Vec::new();
    while let Some(h) = frontier.pop() {
        if h == owner {
            return true; // the cycle closed on the requester
        }
        if visited.contains(&h) {
            continue;
        }
        visited.push(h);
        // h is waiting for some region; every owner h waits ON that
        // conflicts with a lock HELD by h... no — h waits on a region; the
        // owners of locks conflicting with h's REQUEST advance the walk.
        for (w_owner, w_key, w_start, w_end) in wait_for.iter() {
            if *w_owner != h {
                continue;
            }
            for l in table.iter() {
                if l.key == *w_key
                    && l.owner != h
                    && ranges_overlap(l.start, l.end, *w_start, *w_end)
                {
                    frontier.push(l.owner);
                }
            }
        }
    }
    false
}

/// Ranges [s1,e1) and [s2,e2) overlap. A "to EOF" end of u64::MAX works
/// out naturally. Zero-length requests overlap nothing (POSIX).
fn ranges_overlap(s1: u64, e1: u64, s2: u64, e2: u64) -> bool {
    s1 < e2 && s2 < e1
}

/// True if the owner refers to no live task — such a lock is stale (the
/// owner exited and a release hook was missed) and must not block anyone.
/// Only Pid-owned locks can go stale; OFD locks die with their File.
fn owner_is_dead(owner: LockOwner) -> bool {
    match owner {
        LockOwner::Pid(pid) => pid != 0 && crate::process::find_task_by_pid(pid).is_none(),
        LockOwner::Ofd(_) => false,
    }
}

/// Reap stale locks (owner exited) from the table. Returns true if any
/// were removed. Caller holds the table lock.
fn reap_stale_locked(table: &mut Vec<RecordLock>) -> bool {
    let before = table.len();
    table.retain(|l| !owner_is_dead(l.owner));
    if table.len() != before {
        note_table_len(table);
    }
    table.len() != before
}

/// Find the first lock that conflicts with `(key, owner, start, end,
/// exclusive)`. Locks whose owner token EQUALS the requester's never
/// conflict (own-process POSIX locks, same-description OFD locks).
///
/// Table order: Linux keeps each inode's lock list ordered by start
/// offset (new locks are inserted before the first entry that starts
/// after the new one ends) and F_GETLK reports the FIRST conflicting
/// entry — i.e. the one with the lowest start. `apply_owner_lock`
/// re-sorts after every mutation, so `find` reproduces that order
/// (LTP fcntl11 blocks 1-10 depend on it).
fn find_conflict(
    key: (u64, u64),
    owner: LockOwner,
    start: u64,
    end: u64,
    exclusive: bool,
) -> Option<RecordLock> {
    let mut table = RECORD_LOCK_TABLE.lock();
    // Belt-and-braces: reap locks of exited owners so a missed release
    // hook can never wedge a database forever.
    if reap_stale_locked(&mut table) {
        drop(table);
        RECORD_LOCK_WAIT.wake_up_all();
        table = RECORD_LOCK_TABLE.lock();
    }
    table
        .iter()
        .find(|l| {
            l.key == key
                && l.owner != owner
                && (exclusive || l.exclusive)
                && ranges_overlap(l.start, l.end, start, end)
        })
        .copied()
}

/// F_GETLK: report the first lock that would conflict with the request,
/// or None.
pub fn posix_test_lock(
    file: &File,
    owner: LockOwner,
    exclusive: bool,
    start: u64,
    end: u64,
) -> Option<LockConflict> {
    find_conflict(file_lock_key(file), owner, start, end, exclusive).map(|l| LockConflict {
        exclusive: l.exclusive,
        start: l.start,
        end: l.end,
        pid: l.owner.report_pid(),
    })
}

/// Remove/split the owner's locks overlapping `[start, end)`, inserting
/// the requested lock when `exclusive`/shared kind != unlock. POSIX
/// replacement semantics: an owner's overlapping locks are split around
/// the new region and adjacent same-type pieces coalesce.
/// Caller holds the table lock. Returns true if any entry was REMOVED
/// (wake-worthy).
fn apply_owner_lock(
    table: &mut Vec<RecordLock>,
    key: (u64, u64),
    owner: LockOwner,
    kind: u8,
    start: u64,
    end: u64,
) -> bool {
    let mut removed = false;
    let mut pieces: Vec<RecordLock> = Vec::new();
    let mut i = 0;
    while i < table.len() {
        let l = &table[i];
        if l.key == key && l.owner == owner && ranges_overlap(l.start, l.end, start, end) {
            let l = table.remove(i); // does not shift the unvisited tail
            removed = true;
            // Leading fragment: [l.start, min(l.end, start))
            if l.start < start {
                pieces.push(RecordLock { end: start, ..l });
            }
            // Trailing fragment: [max(l.start, end), l.end)
            if end < l.end {
                pieces.push(RecordLock { start: end, ..l });
            }
        } else {
            i += 1;
        }
    }
    if kind != F_UNLCK_KIND {
        pieces.push(RecordLock {
            key,
            owner,
            start,
            end,
            exclusive: kind == F_WRLCK_KIND,
        });
    }
    // Coalesce adjacent/overlapping same-owner same-type fragments and
    // merge with surviving locks of the same type (POSIX merging).
    for p in pieces {
        let mut merged = false;
        for l in table.iter_mut() {
            if l.key == p.key
                && l.owner == p.owner
                && l.exclusive == p.exclusive
                && l.start <= p.end
                && p.start <= l.end
            {
                l.start = l.start.min(p.start);
                l.end = l.end.max(p.end);
                merged = true;
                break;
            }
        }
        if !merged {
            table.push(p);
        }
    }
    // Keep the table ordered by (key, start, end): F_GETLK reports the
    // FIRST conflicting lock, and Linux's per-inode lists are ordered by
    // start offset (see find_conflict). Stable sort keeps same-start
    // ties in their existing relative order.
    // In-place insertion pass instead of slice::sort_by: the table is
    // nearly ordered after a mutation (one new/merged entry, usually
    // appended at the end), so this is O(n) — and it keeps the
    // driftsort frame (4,152 B for this RecordLock instantiation) off
    // the F_SETLK call chain, which overflowed a 16 KiB task stack when
    // a truncate's lease path ran inside a deep journal chain under a
    // nested timer tick (OH 12-05, OS_FFRT_2_0 overflow-kill →
    // abandoned locks → allocator wedge). Insertion sort is stable, so
    // the same-start tie order is identical to the sort it replaces.
    for i in 1..table.len() {
        let mut j = i;
        while j > 0
            && (table[j - 1].key, table[j - 1].start, table[j - 1].end)
                > (table[j].key, table[j].start, table[j].end)
        {
            table.swap(j - 1, j);
            j -= 1;
        }
    }
    note_table_len(table);
    removed
}

/// F_SETLK / F_SETLKW / F_OFD_SETLK / F_OFD_SETLKW core. `owner` is the
/// requesting owner token (process for POSIX, description for OFD);
/// `kind` is one of F_*_KIND; `wait` selects blocking behaviour.
/// Typed `Errno` on failure (mapped to the ABI at the boundary).
pub fn posix_set_lock(
    file: &File,
    owner: LockOwner,
    kind: u8,
    start: u64,
    end: u64,
    wait: bool,
) -> Result<(), crate::errno::Errno> {
    if start >= end {
        // Zero/negative-length region: POSIX EINVAL for malformed input
        // (empty regions can never hold a lock; callers already reject
        // l_len < 0 making start>end, this catches the residual).
        return Err(crate::errno::Errno::InvalidArgument);
    }
    let key = file_lock_key(file);
    let exclusive = kind == F_WRLCK_KIND;

    loop {
        let outcome = {
            let mut table = RECORD_LOCK_TABLE.lock();
            if exclusive || kind == F_RDLCK_KIND {
                // POSIX deadlock detection (EDEADLK): before blocking,
                // would this request close a wait-for cycle? Only for
                // blocking requests (a non-blocking request returns
                // EAGAIN regardless). Checked under the table lock with
                // the wait-for graph — the graph itself is registered
                // below once we commit to waiting.
                if wait {
                    let wf = RECORD_WAIT_FOR.lock();
                    if deadlock_check(&table, &wf, owner, key, start, end) {
                        drop(wf);
                        drop(table);
                        return Err(crate::errno::Errno::Deadlock);
                    }
                }
                if let Some(conflict) = table.iter().find(|l| {
                    l.key == key
                        && l.owner != owner
                        && (exclusive || l.exclusive)
                        && ranges_overlap(l.start, l.end, start, end)
                }) {
                    // Stale (exited-owner) locks never block: reap and
                    // retry instead of returning EAGAIN.
                    if owner_is_dead(conflict.owner) {
                        reap_stale_locked(&mut table);
                        drop(table);
                        RECORD_LOCK_WAIT.wake_up_all();
                        continue;
                    }
                    drop(table);
                    Outcome::Conflict
                } else {
                    let removed =
                        apply_owner_lock(&mut table, key, owner, kind, start, end);
                    drop(table);
                    if removed {
                        // Our own replaced/split locks may unblock others
                        // holding F_SETLKW on overlapping regions.
                        RECORD_LOCK_WAIT.wake_up_all();
                    }
                    Outcome::Granted
                }
            } else {
                // F_UNLCK never conflicts.
                let removed = apply_owner_lock(&mut table, key, owner, kind, start, end);
                drop(table);
                if removed {
                    RECORD_LOCK_WAIT.wake_up_all();
                }
                Outcome::Granted
            }
        };
        match outcome {
            Outcome::Granted => return Ok(()),
            Outcome::Conflict => {
                if !wait {
                    // Linux returns EAGAIN (== EACCES on some systems).
                    return Err(crate::errno::Errno::TryAgain);
                }
                // Publish the pending request for other waiters' deadlock
                // checks, then sleep until the conflict clears.
                RECORD_WAIT_FOR.lock().push((owner, key, start, end));
                let ret = crate::wait_event_interruptible!(
                    &RECORD_LOCK_WAIT,
                    find_conflict(key, owner, start, end, exclusive).is_none()
                );
                RECORD_WAIT_FOR.lock().retain(|(o, k, s0, e0)| {
                    !(*o == owner && *k == key && *s0 == start && *e0 == end)
                });
                if ret != 0 {
                    return Err(crate::errno::Errno::InterruptedSystemCall);
                }
                // Loop: re-check and grant atomically.
            }
        }
    }
}

enum Outcome {
    Granted,
    Conflict,
}

/// Release ALL record locks `pid` holds on `inode` — the POSIX
/// "close any fd of the file drops the process's locks on it" rule.
/// Called from FdTable::close_fd / dup2_fd / Drop.
pub fn posix_release_on_close(inode: &Inode) {
    // closegap: empty-table fast path — see RECORD_LOCK_COUNT.
    if RECORD_LOCK_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let pid = current_tgid();
    if pid == 0 {
        return;
    }
    let key = inode_lock_key(inode);
    let mut table = RECORD_LOCK_TABLE.lock();
    let before = table.len();
    table.retain(|l| !(l.key == key && l.owner == LockOwner::Pid(pid)));
    if table.len() != before {
        note_table_len(&table);
        drop(table);
        RECORD_LOCK_WAIT.wake_up_all();
    }
}

/// Release every OFD record lock held by a dying open file description
/// (F_OFD_SETLK locks live and die with the description, like flock).
/// Called from `File::drop`.
pub fn ofd_release_file(file_id: u64) {
    // closegap: empty-table fast path — see RECORD_LOCK_COUNT.
    if RECORD_LOCK_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mut table = RECORD_LOCK_TABLE.lock();
    let before = table.len();
    table.retain(|l| l.owner != LockOwner::Ofd(file_id));
    if table.len() != before {
        note_table_len(&table);
        drop(table);
        RECORD_LOCK_WAIT.wake_up_all();
    }
}

/// FdTable close-hook wrapper: releases the closing task's record locks
/// on the inode behind `file` (no-op for inode-less files such as pipes).
pub fn posix_release_for_file(file: &File) {
    // SAFETY: inode is written once at open time and never mutated;
    // read-only access.
    let inode_opt = crate::fs::edges::file_inode_arc(file);
    if let Some(inode) = inode_opt.as_ref() {
        posix_release_on_close(inode);
    }
}

/// Debug/testing helper: total record locks held.
#[allow(dead_code)]
pub fn record_lock_count() -> usize {
    RECORD_LOCK_TABLE.lock().len()
}

/// Debug/testing helper: total flock locks held.
#[allow(dead_code)]
pub fn flock_lock_count() -> usize {
    FILE_LOCK_TABLE.lock().len()
}

// ============================================================================
// File leases (fcntl F_SETLEASE / F_GETLEASE — Linux file leases)
// ============================================================================
//
// Simplified lease model (documented divergence): a lease is remembered
// per open file description and keyed by the inode; F_SETLEASE grant
// checks mirror Linux's (fcntl_setlease → generic_add_lease):
//   - read lease (F_RDLCK): refused with EAGAIN if ANY open description
//     of the inode (including the caller's own) has write access —
//     Linux's i_writecount test (LTP fcntl27);
//   - write lease (F_WRLCK): refused with EAGAIN if ANY OTHER open
//     description of the inode exists, whatever its mode (LTP fcntl32),
//     or another description already holds a lease;
//   - two read leases from different descriptions coexist (readers do
//     not conflict with each other).
// Lease BREAK: a conflicting open/truncate blocks on LEASE_WAIT, the
// holder is signalled (SIGIO), and after fs.lease-break-time seconds
// the kernel force-breaks the lease and lets the opener through —
// Linux's break_lease discipline in miniature (LTP fcntl33).

/// /proc/sys/fs/lease-break-time — seconds the kernel waits for a lease
/// holder to release after SIGIO before breaking the lease by force.
/// Linux default 45; clamp [0, i32::MAX] on sysctl write.
pub static LEASE_BREAK_TIME: AtomicU32 = AtomicU32::new(45);

/// One held lease. `owner_pid` receives the break signal; `owner_fd` is
/// the holder's fd number, reported in /proc/locks-style info (and handy
/// for debugging).
struct LeaseEntry {
    key: (u64, u64),
    file_id: u64,
    owner_pid: u32,
    exclusive: bool,
}

static LEASE_TABLE: Spinlock<Vec<LeaseEntry>> = Spinlock::new(Vec::new());
/// Live-entry mirror of LEASE_TABLE (the RECORD_LOCK_COUNT/FLOCK_COUNT
/// pattern; sysmm-2x lane, 2026-11-17). Every regular-file open runs
/// break_lease -> lease_conflicts and every close runs the unregister
/// lease leg; with no leases on the box (the default) both collapse to
/// one Acquire load instead of a table lock + scan. Soundness against
/// a racing FIRST-ever set_lease: the setter runs inside fcntl on a
/// held File reference; File::drop only runs after the last reference
/// died, and the Arc refcount Release/Acquire chain orders the
/// dropping CPU's Acquire read after the setter's Release length
/// store.
static LEASE_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

#[inline]
fn note_lease_len(table: &Vec<LeaseEntry>) {
    LEASE_COUNT.store(table.len(), core::sync::atomic::Ordering::Release);
}
/// Openers blocked in a lease break.
static LEASE_WAIT: WaitQueueHead = WaitQueueHead::new();

/// Live open-file-description counts live ON the inode
/// (Inode::open_total / open_write / open_breaking / open_breaking_write)
/// — (stat-2x lane) the per-inode i_readcount/i_writecount shape. The
/// former global `Spinlock<BTreeMap<key, (total, write, breaking,
/// breaking_writers)>>` serialized EVERY open() and close() on one lock
/// plus a tree walk; every reader (execve ETXTBSY, F_SETLEASE grant
/// checks, break_lease pending-breaker accounting) arrives with the
/// inode in hand, so per-inode atomics answer directly.
///
/// Snapshot note: the old table handed set_lease one consistent tuple
/// under its lock; the per-inode atomics are individually atomic, not a
/// consistent snapshot. Linux has the same property (per-inode
/// atomic_t i_readcount/i_writecount, no global snapshot), so grant
/// races here are reference-parity, not a regression.

/// Register a new open file description on `inode` (File::set_inode).
/// `write_access` is the description's access mode.
pub fn inode_open_register(inode: &Inode, write_access: bool) {
    inode
        .open_total
        .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    if write_access {
        inode
            .open_write
            .fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    }
}

/// Unregister a dying open file description (File::drop) and release its
/// lease (if any), waking blocked lease breakers.
pub fn inode_open_unregister(file: &File) {
    // SAFETY: inode is written once at open time; read-only access.
    let inode_opt = crate::fs::edges::file_inode_arc(file);
    let inode = match inode_opt.as_ref() {
        Some(inode) => inode,
        None => return,
    };
    // O_ACCMODE = 3; O_WRONLY(1) and O_RDWR(2) count as write access.
    let write_open = file.flags().bits() & 0o3 != 0;
    inode
        .open_total
        .fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    if write_open {
        inode
            .open_write
            .fetch_sub(1, core::sync::atomic::Ordering::AcqRel);
    }
    // Release the dying description's lease and wake lease breakers.
    // closegap: empty-table fast path — see LEASE_COUNT.
    if LEASE_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return;
    }
    let mut table = LEASE_TABLE.lock();
    let before = table.len();
    table.retain(|e| e.file_id != file.file_id);
    note_lease_len(&table);
    let released = table.len() != before;
    drop(table);
    if released {
        LEASE_WAIT.wake_up_all();
    }
}

/// Number of open file descriptions holding `inode` for write access
/// (the i_writecount analogue). execve's ETXTBSY gate reads this
/// (Linux deny_write_access in do_open_execat; LTP execve04): executing
/// a file some open description still writes would alias the text
/// against a concurrent writer's bytes.
pub fn inode_write_open_count(inode: &Inode) -> u32 {
    inode.open_write.load(core::sync::atomic::Ordering::Acquire)
}

/// Live exec text holds per inode key — the NEGATIVE half of the
/// reference i_writecount. deny_write_access() at exec commit takes one
/// hold for the image; allow_write_access() drops it when the last mm of
/// that exec lineage dies (our MmStruct::drop stand-in for the
/// mm->exe_file fput). While any hold is live, a write-mode (or
/// O_TRUNC) open of the file fails ETXTBSY (reference may_open ->
/// get_write_access; LTP creat07).
static TEXT_HOLDS: Spinlock<alloc::collections::BTreeMap<(u64, u64), u32>> =
    Spinlock::new(alloc::collections::BTreeMap::new());

/// Text-hold key of `inode` (same identity as the lease/open tables).
pub fn inode_text_hold_key(inode: &Inode) -> (u64, u64) {
    inode_lock_key(inode)
}

/// Take one text hold on `key` (exec commit / fork's exe_file dup).
pub fn inode_text_hold_acquire_key(key: (u64, u64)) {
    let mut m = TEXT_HOLDS.lock();
    let c = m.entry(key).or_insert(0);
    *c = c.saturating_add(1);
}

/// Drop one text hold on `key` (last-mm death).
pub fn inode_text_hold_release(key: (u64, u64)) {
    let mut m = TEXT_HOLDS.lock();
    if let Some(c) = m.get_mut(&key) {
        *c = c.saturating_sub(1);
        if *c == 0 {
            m.remove(&key);
        }
    }
}

/// Number of live exec text holds on `inode`. may_open's write leg
/// reads this and fails ETXTBSY while any process still executes the
/// file.
pub fn inode_text_hold_count(inode: &Inode) -> u32 {
    let key = inode_lock_key(inode);
    TEXT_HOLDS.lock().get(&key).copied().unwrap_or(0)
}

/// F_SETLEASE core. `lease_type` is the user's flock l_type value:
/// F_RDLCK(0) / F_WRLCK(1) / F_UNLCK(2). Typed `Errno` on failure
/// (mapped to the ABI at the boundary).
pub fn set_lease(file: &File, lease_type: i16) -> Result<(), crate::errno::Errno> {

    // Only regular files can carry leases (Linux fcntl_setlease).
    // SAFETY: inode written once at open; read-only access.
    let inode = match crate::fs::edges::file_inode(file) {
        Some(i) => i,
        None => return Err(crate::errno::Errno::InvalidArgument),
    };
    if !inode.mode.is_regular_file() {
        return Err(crate::errno::Errno::InvalidArgument);
    }
    let key = inode_lock_key(inode);
    let file_id = file.file_id;

    if lease_type == flock_types_late::F_UNLCK {
        // closegap: empty-table fast path — see LEASE_COUNT.
        if LEASE_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
            return Ok(());
        }
        let mut table = LEASE_TABLE.lock();
        table.retain(|e| !(e.key == key && e.file_id == file_id));
        note_lease_len(&table);
        drop(table);
        // Wake blocked breakers: the conflict just disappeared.
        LEASE_WAIT.wake_up_all();
        return Ok(());
    }
    let exclusive = match lease_type {
        flock_types_late::F_RDLCK => false,
        flock_types_late::F_WRLCK => true,
        _ => return Err(crate::errno::Errno::InvalidArgument),
    };

    // Grant checks under both tables (open counts + leases).
    // (stat-2x lane) open counts now load per-inode atomics — same
    // individually-atomic property as the reference's i_readcount.
    {
        use core::sync::atomic::Ordering;
        let (total, writers, breaking_total, breaking_writers) = (
            inode.open_total.load(Ordering::Acquire),
            inode.open_write.load(Ordering::Acquire),
            inode.open_breaking.load(Ordering::Acquire),
            inode.open_breaking_write.load(Ordering::Acquire),
        );
        if !exclusive {
            // Read lease: nobody (not even ourselves) may hold the file
            // open for write — Linux's i_writecount gate — and a WRITE
            // breaker must not be pending (Linux refuses downgrades that
            // would leave the breaker unsatisfied; LTP fcntl33 expects
            // the WRLCK→RDLCK downgrade against an O_WRONLY/O_RDWR open
            // to fail with EAGAIN).
            if writers > 0 || breaking_writers > 0 {
                return Err(crate::errno::Errno::TryAgain);
            }
        } else {
            // Write lease: we must be the ONLY open description and no
            // breaker may be in flight.
            if total > 1 || breaking_total > 0 {
                return Err(crate::errno::Errno::TryAgain);
            }
        }
        let table = LEASE_TABLE.lock();
        // Another description's lease blocks a new lease of either kind
        // when it would conflict (read+read coexist).
        for e in table.iter() {
            if e.key != key || e.file_id == file_id {
                continue;
            }
            if exclusive || e.exclusive {
                return Err(crate::errno::Errno::TryAgain);
            }
        }
    }
    let owner_pid = current_tgid();
    let mut table = LEASE_TABLE.lock();
    table.retain(|e| !(e.key == key && e.file_id == file_id));
    table.push(LeaseEntry {
        key,
        file_id,
        owner_pid,
        exclusive,
    });
    note_lease_len(&table);
    drop(table);
    // A downgrade or replacement changes the conflict set — wake blocked
    // breakers so they re-evaluate (LTP fcntl33 OP_OPEN_RDONLY: the
    // WRLCK→RDLCK downgrade must unblock the pending reader).
    LEASE_WAIT.wake_up_all();
    Ok(())
}

/// flock l_type values for the lease path (uapi F_RDLCK/F_WRLCK/F_UNLCK).
mod flock_types_late {
    pub const F_RDLCK: i16 = 0;
    pub const F_WRLCK: i16 = 1;
    pub const F_UNLCK: i16 = 2;
}

/// F_GETLEASE: the lease type held by THIS description (F_RDLCK=0,
/// F_WRLCK=1, F_UNLCK=2 when none).
pub fn get_lease(file: &File) -> i16 {
    // closegap: empty-table fast path — see LEASE_COUNT.
    if LEASE_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return flock_types_late::F_UNLCK;
    }
    // SAFETY: inode written once at open; read-only access.
    let key = match crate::fs::edges::file_inode(file) {
        Some(i) => inode_lock_key(i),
        // No-inode files can never have a lease — F_UNLCK.
        None => return flock_types_late::F_UNLCK,
    };
    let table = LEASE_TABLE.lock();
    for e in table.iter() {
        if e.key == key && e.file_id == file.file_id {
            return if e.exclusive {
                flock_types_late::F_WRLCK
            } else {
                flock_types_late::F_RDLCK
            };
        }
    }
    flock_types_late::F_UNLCK
}

/// Does the about-to-happen operation conflict with a lease on `inode`?
/// `writer` is true for write-mode opens and truncate; a write lease
/// conflicts with ANY new open, a read lease only with writers
/// (and with truncate).
pub fn lease_conflicts(inode: &Inode, writer: bool) -> bool {
    // closegap: empty-table fast path — see LEASE_COUNT. This runs on
    // EVERY regular-file open (break_lease's conflict probe); with no
    // leases on the box it collapses to one Acquire load.
    if LEASE_COUNT.load(core::sync::atomic::Ordering::Acquire) == 0 {
        return false;
    }
    let key = inode_lock_key(inode);
    let table = LEASE_TABLE.lock();
    table
        .iter()
        .any(|e| e.key == key && (e.exclusive || writer))
}

/// Break leases on `inode` conflicting with the pending operation
/// (`writer` = write-mode open / truncate). Sends SIGIO to every lease
/// holder and blocks until they release/downgrade, the caller is
/// signalled, or fs.lease-break-time elapses (then the kernel breaks
/// the lease by force, as Linux does). Typed `Errno` on interrupt
/// (mapped to the ABI at the boundary); Ok(()) when the open may
/// proceed.
pub fn break_lease(inode: &Inode, writer: bool) -> Result<(), crate::errno::Errno> {
    let key = inode_lock_key(inode);
    // Fast path: no conflicting lease.
    if !lease_conflicts(inode, writer) {
        return Ok(());
    }
    // Signal every holder whose lease conflicts with this open.
    {
        let table = LEASE_TABLE.lock();
        for e in table.iter() {
            if e.key == key && (e.exclusive || writer) {
                let _ = crate::signal::send_signal(
                    e.owner_pid,
                    crate::signal::Signal::SIGIO as i32,
                );
            }
        }
    }
    // Count this pending breaker so set_lease grant checks can refuse a
    // lease that would strand it (the per-inode open_breaking counts).
    {
        use core::sync::atomic::Ordering;
        inode.open_breaking.fetch_add(1, Ordering::AcqRel);
        if writer {
            inode.open_breaking_write.fetch_add(1, Ordering::AcqRel);
        }
    }
    let break_secs = LEASE_BREAK_TIME.load(Ordering::Relaxed);
    let break_msecs = (break_secs as u64).saturating_mul(1000).max(1);
    let deadline = crate::drivers::timer::get_jiffies()
        + crate::drivers::timer::msecs_to_jiffies(break_msecs);

    // One-shot timer so a holder that never releases cannot wedge us.
    let my_pid = current_tgid();
    let timer_id = crate::timer::add_timer_wakeup(deadline, my_pid);

    let ret = loop {
        if !lease_conflicts(inode, writer) {
            break Ok(());
        }
        if crate::drivers::timer::get_jiffies() >= deadline {
            // Lease-break-time expired: break the conflicting leases by
            // force (Linux break_lease → generic_break_lease).
            let mut table = LEASE_TABLE.lock();
            table.retain(|e| !(e.key == key && (e.exclusive || writer)));
            note_lease_len(&table);
            drop(table);
            LEASE_WAIT.wake_up_all();
            break Ok(());
        }
        if crate::signal::signal_pending() {
            // No global ERESTARTSYS restart machinery — report EINTR
            // like the F_SETLKW waiter path does.
            break Err(crate::errno::Errno::InterruptedSystemCall);
        }
        crate::wait_event_interruptible!(&LEASE_WAIT, {
            !lease_conflicts(inode, writer)
                || crate::drivers::timer::get_jiffies() >= deadline
        });
        // wait_event_interruptible returns 0/-ERESTARTSYS; loop re-checks.
    };
    crate::timer::del_timer(timer_id);
    // Uncount the pending breaker (every exit path lands here).
    {
        use core::sync::atomic::Ordering;
        inode.open_breaking.fetch_sub(1, Ordering::AcqRel);
        if writer {
            inode.open_breaking_write.fetch_sub(1, Ordering::AcqRel);
        }
    }
    ret
}
