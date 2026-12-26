#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! FIFO (named pipe) support — P1 mknod/mkfifo.
//!
//! A FIFO is a directory entry with S_IFIFO type whose data path is the
//! anonymous-pipe machinery (`fs::pipe`). The link between the on-disk /
//! in-memory inode and the live pipe is a global registry keyed by the
//! inode identity `(fs_id, ino)`:
//!
//! - `mknod(path, S_IFIFO|mode, ...)` creates the file (regular create on
//!   the parent FS), retypes it to S_IFIFO and registers a fresh FifoPeer.
//! - `open(fifo)` looks the peer up by the resolved inode's (fs_id, ino)
//!   and applies POSIX open semantics (see `fifo_open_file`).
//! - `unlink(fifo)` drops the registry entry; fds that still hold the pipe
//!   keep it alive through their private_data Arc (POSIX: an unlinked FIFO
//!   that is still open keeps working).
//!
//! Re-creation of the same path allocates a NEW inode number → a new peer,
//! matching Linux (the old inode's pipe dies with its last fd).

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::errno;
use crate::fs::file::{File, FileFlags, FileOps};
use crate::fs::pipe::Pipe;
use crate::process::wait::WaitQueueHead;
use crate::sync::spinlock::Spinlock;

/// Live state of one FIFO inode.
pub struct FifoPeer {
    /// The shared pipe buffer + data wait queues.
    pub pipe: Arc<Pipe>,
    /// Open reader fds (O_RDONLY / O_RDWR).
    readers: AtomicUsize,
    /// Open writer fds (O_WRONLY / O_RDWR).
    writers: AtomicUsize,
    /// Opens of each end since the peer was made (the reference's
    /// r_counter and w_counter). A blocking open waits for the number of
    /// opens of the other end to move: it moves when a partner opens,
    /// even when the partner closes again at once.
    reader_opens: AtomicUsize,
    writer_opens: AtomicUsize,
    /// Wait queue for blocking opens (a reader waiting for a writer and
    /// vice versa), woken when an end goes from no descriptor to one.
    open_queue: WaitQueueHead,
}

impl FifoPeer {
    fn new() -> Self {
        Self {
            pipe: Arc::new(Pipe::new()),
            readers: AtomicUsize::new(0),
            writers: AtomicUsize::new(0),
            reader_opens: AtomicUsize::new(0),
            writer_opens: AtomicUsize::new(0),
            open_queue: WaitQueueHead::new(),
        }
    }

    pub fn readers(&self) -> usize {
        self.readers.load(Ordering::Acquire)
    }

    pub fn writers(&self) -> usize {
        self.writers.load(Ordering::Acquire)
    }
}

/// Global FIFO registry: (fs_id, ino) → live peer.
static FIFO_REGISTRY: Spinlock<BTreeMap<(u64, u64), Arc<FifoPeer>>> =
    Spinlock::new(BTreeMap::new());

/// Get (or lazily create) the peer for a FIFO inode. The lazy creation
/// covers FIFO inodes that predate the registry entry (e.g. a FIFO created
/// before this wave, or a rootfs tree built at boot): they get a fresh
/// empty pipe, which is the best possible reconstruction.
pub fn peer_for(fs_id: u64, ino: u64) -> Arc<FifoPeer> {
    let mut reg = FIFO_REGISTRY.lock();
    reg.entry((fs_id, ino)).or_insert_with(|| Arc::new(FifoPeer::new())).clone()
}

/// Drop the registry entry for an unlinked FIFO inode. The peer (and its
/// pipe) survive while open fds hold their Arc; only future opens of the
/// same inode number (impossible after unlink frees the inode) would miss.
pub fn forget(fs_id: u64, ino: u64) {
    FIFO_REGISTRY.lock().remove(&(fs_id, ino));
}

/// Blocking wait until `pred()` holds, interruptible by signals.
/// Mirrors the pipe read/write wait discipline (prepare_to_wait + recheck
/// to avoid the lost-wakeup race). Returns Err(EINTR) on a pending signal.
/// The caller counts its own end before it calls this (fifo_open_file).
fn wait_event_open(peer: &FifoPeer, pred: impl Fn() -> bool) -> Result<(), i32> {
    loop {
        if pred() {
            return Ok(());
        }
        let current = match crate::sched::current() {
            Some(t) => t,
            None => return Ok(()), // no task context: don't block
        };
        peer.open_queue.prepare_to_wait(current, false, true);
        // Re-check AFTER registering (lost-wakeup discipline).
        if pred() {
            peer.open_queue.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            return Ok(());
        }
        if crate::signal::signal_pending() {
            peer.open_queue.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            return Err(errno::Errno::InterruptedSystemCall.as_neg_i32());
        }
        // R54: re-arm IRQs across the schedule so timers/IPIs reach this CPU.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();
        peer.open_queue.finish_wait(current);
        if crate::signal::signal_pending() {
            return Err(errno::Errno::InterruptedSystemCall.as_neg_i32());
        }
    }
}

/// Open one end of a FIFO, in the order of the reference's `fifo_open`: the
/// end is counted and the partners are woken before anything is waited for.
/// - O_RDONLY blocking: waits, when no writer is open, until a writer has
///   opened; O_RDONLY|O_NONBLOCK: succeeds at once (a later read blocks
///   or answers EAGAIN).
/// - O_WRONLY blocking: waits, when no reader is open, until a reader has
///   opened; O_WRONLY|O_NONBLOCK with no reader: ENXIO.
/// - O_RDWR: both ends are counted and nothing is waited for.
pub fn fifo_open_file(peer: &Arc<FifoPeer>, flags: u32) -> Result<Arc<File>, i32> {
    let nonblock = flags & FileFlags::O_NONBLOCK != 0;
    let accmode = flags & FileFlags::O_ACCMODE;

    // Each end is counted before anything is waited for, and the partners
    // are woken when its count leaves zero: the reference's fifo_open raises
    // r_counter and readers (or w_counter and writers) and calls
    // wake_up_partner before wait_for_partner. The wait came first here: a
    // reader waited for a writer and the writer for the reader, neither was
    // counted, and both slept for good (LTP pipeio, killed at the time
    // limit of the runner in every run).
    let count_reader = |peer: &Arc<FifoPeer>| {
        peer.reader_opens.fetch_add(1, Ordering::AcqRel);
        let prev = peer.readers.fetch_add(1, Ordering::AcqRel);
        // Mirror on the shared pipe: this count survives an unlink of the
        // FIFO (the registry entry does not) and drives the close decision.
        peer.pipe.fifo_readers.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            peer.pipe.reopen_read();
            peer.open_queue.wake_up_all();
        }
    };
    let count_writer = |peer: &Arc<FifoPeer>| {
        peer.writer_opens.fetch_add(1, Ordering::AcqRel);
        let prev = peer.writers.fetch_add(1, Ordering::AcqRel);
        peer.pipe.fifo_writers.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            peer.pipe.reopen_write();
            peer.open_queue.wake_up_all();
        }
    };
    // An open that is interrupted after it was counted takes its count
    // back (the reference's err_rd and err_wr): the same state as an open
    // followed by a close.
    let uncount_reader = |peer: &Arc<FifoPeer>| {
        peer.reader_opens.fetch_sub(1, Ordering::AcqRel);
        peer.readers.fetch_sub(1, Ordering::AcqRel);
        if peer.pipe.fifo_readers.fetch_sub(1, Ordering::AcqRel) == 1 {
            peer.pipe.close_read();
        }
    };
    let uncount_writer = |peer: &Arc<FifoPeer>| {
        peer.writer_opens.fetch_sub(1, Ordering::AcqRel);
        peer.writers.fetch_sub(1, Ordering::AcqRel);
        if peer.pipe.fifo_writers.fetch_sub(1, Ordering::AcqRel) == 1 {
            peer.pipe.close_write();
        }
    };

    match accmode {
        FileFlags::O_RDONLY => {
            count_reader(peer);
            if !nonblock && peer.writers() == 0 {
                // wait_for_partner on the counter of the writers.
                let cur = peer.writer_opens.load(Ordering::Acquire);
                if let Err(e) = wait_event_open(peer, || peer.writer_opens.load(Ordering::Acquire) != cur) {
                    uncount_reader(peer);
                    return Err(e);
                }
            }
        }
        FileFlags::O_WRONLY => {
            // POSIX: a writer that does not block answers ENXIO when
            // nobody has the FIFO open for reading.
            if nonblock && peer.readers() == 0 {
                return Err(errno::Errno::NoSuchDeviceOrAddress.as_neg_i32()); // ENXIO
            }
            count_writer(peer);
            if peer.readers() == 0 {
                // wait_for_partner on the counter of the readers.
                let cur = peer.reader_opens.load(Ordering::Acquire);
                if let Err(e) = wait_event_open(peer, || peer.reader_opens.load(Ordering::Acquire) != cur) {
                    uncount_writer(peer);
                    return Err(e);
                }
            }
        }
        _ => {
            // O_RDWR (or O_PATH, whose access mode is 3): both ends.
            count_reader(peer);
            count_writer(peer);
        }
    }

    let file = Arc::new(File::new(FileFlags::new(flags)));
    file.set_ops(&FIFO_OPS);
    // One Arc reference per open File — fifo_file_close consumes it.
    file.set_private_data(Arc::into_raw(Arc::clone(&peer.pipe)) as *mut u8);
    // EPOLLET peer-notify binding (see Pipe::epoll_read_fid): a write
    // through ANY fifo description must be able to re-arm the READ
    // end's ET interests. Limitation: a fifo may have several reader
    // descriptions open, but the Pipe carries one id per direction —
    // the most recent reader open is the notified one (anonymous
    // pipes, the overwhelming case, have exactly one File per end).
    // The reference registers per-description wait-queue callbacks;
    // exact parity would need a per-direction id list.
    if accmode == FileFlags::O_RDONLY || accmode == FileFlags::O_RDWR {
        peer.pipe.set_epoll_read_fid(file.file_id);
    }
    if accmode == FileFlags::O_WRONLY || accmode == FileFlags::O_RDWR {
        peer.pipe.set_epoll_write_fid(file.file_id);
    }
    Ok(file)
}

// ============================================================================
// File operations — data path is the anonymous-pipe one verbatim; only
// close differs (peer counter bookkeeping + reopen of the pipe ends).
// ============================================================================

fn fifo_file_read(file: &File, buf: &mut [u8]) -> isize {
    crate::fs::pipe::pipe_file_read(file, buf)
}

fn fifo_file_write(file: &File, buf: &[u8]) -> isize {
    crate::fs::pipe::pipe_file_write(file, buf)
}

fn fifo_file_poll(file: &File, events: u16) -> u16 {
    crate::fs::pipe::pipe_file_poll(file, events)
}

/// FIFO close: drop our pipe Arc reference and close the pipe ends ONLY
/// when this was the last open File of that direction (the anonymous-pipe
/// close marks the end closed unconditionally — correct for its one-File-
/// per-end model, wrong for a FIFO with several concurrent readers or
/// writers). The last-of-direction decision reads the reader/writer
/// counters ON THE SHARED PIPE: they survive an unlink of the FIFO (the
/// fifo registry entry does not), so an unlinked FIFO's surviving fds keep
/// the ends logically open — writers keep writing while any reader fd is
/// open (no premature EPIPE) and readers see EOF exactly when the last
/// writer fd closes. The registry entry, when present, only supplies the
/// blocking-open wait counters and wakeups.
fn fifo_file_close(file: &File) -> i32 {
    let accmode = file.flags().bits() & FileFlags::O_ACCMODE;
    let is_reader = accmode == FileFlags::O_RDONLY || accmode == FileFlags::O_RDWR;
    let is_writer = accmode == FileFlags::O_WRONLY || accmode == FileFlags::O_RDWR;

    // Registry-side bookkeeping (open-wait counters), wakeups outside the
    // lock. SAFETY: inode is written once at open time; read-only access.
    let inode_opt = crate::fs::edges::file_inode_arc(file);
    let wake_peer = inode_opt.as_ref().and_then(|inode| {
        let peer = FIFO_REGISTRY.lock().get(&(inode.fs_id, inode.ino)).cloned();
        if let Some(ref p) = peer {
            if is_reader {
                p.readers.fetch_sub(1, Ordering::AcqRel);
            }
            if is_writer {
                p.writers.fetch_sub(1, Ordering::AcqRel);
            }
        }
        peer
    });
    if let Some(peer) = wake_peer {
        // New blocking opens of the other direction may proceed now.
        peer.open_queue.wake_up_all();
    }

    // Pipe end close + Arc drop. The last-of-direction verdict comes from
    // the pipe's own (unlink-proof) counters.
    // private_data was installed by fifo_open_file as Arc::into_raw(Pipe)
    // — the take-arc edge owns the exactly-once reclaim (INV-FS-FILEPRIV-2).
    {
        if let Some(pipe) = crate::fs::edges::file_privdata_take_arc::<Pipe>(file) {
            let last_reader =
                is_reader && pipe.fifo_readers.fetch_sub(1, Ordering::AcqRel) == 1;
            let last_writer =
                is_writer && pipe.fifo_writers.fetch_sub(1, Ordering::AcqRel) == 1;
            if last_reader {
                pipe.close_read();
            }
            if last_writer {
                pipe.close_write();
            }
            drop(pipe);
        }
    }
    0
}

/// FIFO file operations: pipe data path + FIFO-aware close. Unseekable
/// by declared absence — lseek takes the central ESPIPE default in
/// File::lseek.
pub static FIFO_OPS: FileOps = FileOps::builder()
    .read(fifo_file_read)
    .write(fifo_file_write)
    .close(fifo_file_close)
    .poll(fifo_file_poll)
    .splice(true, true)
    .build();
