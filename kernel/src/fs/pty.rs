#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! PTY (pseudo-terminal) pairs — Linux-semantics simplified
//!
//! Data flow:
//! - master write → slave's TtyDevice line discipline (canonical editing,
//!   echo, ISIG) → slave input queue; echo lands in the master read buffer
//! - slave read  → own input queue (line-discipline processed)
//! - slave write → (OPOST/ONLCR) → master read buffer
//! - master read → master read buffer (program output + echo)
//!
//! Lifecycle (drivers/tty/pty.c, fs/devpts/inode.c):
//! - open of a master (/dev/ptmx, or the ptmx of a devpts instance) finds
//!   the instance (devpts_acquire; ENODEV when none is mounted at "pts"
//!   next to the node) and allocates a pair in it: the master fd, and a
//!   slave node named by the index in the instance (devpts_pty_new)
//! - close(last master) → the slave loses its name in the instance
//!   (devpts_pty_kill); slave reads EOF, slave writers get EPIPE/SIGPIPE,
//!   slave fg pgrp gets SIGHUP
//! - close(last slave) → master read/poll get EIO/POLLHUP
//! - the pair is destroyed when both sides are closed
//!
//! Syscall surface (musl):
//! - posix_openpt(flags) = open("/dev/ptmx", flags) — no dedicated syscall
//! - unlockpt = TIOCSPTLCK 0; the slave open fails EIO until then
//! - ptsname_r uses ioctl(TIOCGPTN) on the master + open("/dev/pts/N"),
//!   or TIOCGPTPEER for the slave without a name
//! - TIOCPKT: the master reads a status byte ahead of the data (the
//!   slave's output stopped or started, its queues flushed, its termios
//!   changed); a master in packet mode is what a terminal emulator runs
//!   on (VTE sets it right after posix_openpt)

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};

use crate::fs::dev_t::DevNo;
use crate::fs::file::{File, FileOps, FileFlags};
use crate::fs::tty::{termios_to_kernel_bytes, termios_from_kernel_bytes, TERMIOS_KERNEL_SIZE, 
    termios_from_termio_bytes, termios_from_user_bytes, termios_to_termio_bytes,
    termios_to_user_bytes, TtyDevice, TERMIOS_USER_SIZE, TERMIO_USER_SIZE,
    Termios, IXON, VSTART, VSTOP,
};
use crate::process::wait::WaitQueueHead;
use crate::signal::Signal;
use crate::sync::spinlock::Spinlock;

// ============================================================================
// Device numbers / ioctl numbers
// ============================================================================

/// Linux TTYAUX major; /dev/ptmx is minor 2.
pub const TTYAUX_MAJOR: u32 = 5;
pub const PTMX_MINOR: u32 = 2;
/// /dev/ptmx device number.
pub const DEV_PTMX: DevNo = DevNo::new(TTYAUX_MAJOR, PTMX_MINOR);
/// UNIX98 pty slaves use major 136, minor = pty index.
pub const PTY_SLAVE_MAJOR: u32 = 136;

// ioctl request numbers (asm-generic ABI)
const TCGETS: u32 = 0x5401;
const TCSETS: u32 = 0x5402;
const TCSETSW: u32 = 0x5403;
const TCSETSF: u32 = 0x5404;
const TCGETA: u32 = 0x5405;
const TCSETA: u32 = 0x5406;
const TCSETAW: u32 = 0x5407;
const TCSETAF: u32 = 0x5408;
const TIOCGPGRP: u32 = 0x540F;
const TIOCSPGRP: u32 = 0x5410;
/// TIOCSCTTY — make this tty the caller's controlling terminal
/// (0x540E); the observable part is the foreground-group seeding.
const TIOCSCTTY: u32 = 0x540E;
const TIOCGWINSZ: u32 = 0x5413;
const TIOCSWINSZ: u32 = 0x5414;
const FIONREAD: u32 = 0x541B;
/// TIOCGPTN — _IOR('T', 0x30, unsigned int): pty index (ptsname_r)
const TIOCGPTN: u32 = 0x8004_5430;
/// TIOCSPTLCK — _IOW('T', 0x31, int): lock the slave while the argument
/// is not zero, unlock it otherwise (unlockpt passes zero).
const TIOCSPTLCK: u32 = 0x4004_5431;
/// TIOCGPTPEER — _IO('T', 0x41, int flags): open the SLAVE side of this
/// master's pair; the ioctl return value IS the new slave fd.
const TIOCGPTPEER: u32 = 0x5441;
/// TIOCPKT — _IO('T', 0x20): the master reads a status byte ahead of the
/// data. TIOCGPKT — _IOR('T', 0x38, int): whether it does.
const TIOCPKT: u32 = 0x5420;
const TIOCGPKT: u32 = 0x8004_5438;
/// TIOCGPTLCK — _IOR('T', 0x39, int): whether the slave is locked.
const TIOCGPTLCK: u32 = 0x8004_5439;
/// TIOCSIG — the signal number is the argument: SIGINT, SIGQUIT or
/// SIGTSTP to the foreground process group of the slave (pty_signal).
const TIOCSIG: u32 = 0x4004_5436;
/// TCXONC: stop the output, start it, or send the stop or start
/// character to the other side.
const TCXONC: u32 = 0x540A;
/// TCFLSH: TCIFLUSH 0, TCOFLUSH 1, TCIOFLUSH 2.
const TCFLSH: u32 = 0x540B;
/// TCSBRK (0x5409) and TCSBRKP (0x5445): a break. tcdrain() asks with
/// TCSBRK and a non-zero argument (no break, the output waited for),
/// tcsendbreak() with TCSBRKP and the duration in its argument.
pub(crate) const TCSBRK: u32 = 0x5409;
pub(crate) const TCSBRKP: u32 = 0x5445;
/// IXANY: any character restarts an output that a stop character stopped.
const IXANY: u32 = 0o4000;
/// EXTPROC: the line discipline passes characters through (c_lflag).
const EXTPROC: u32 = 0x0001_0000;

// The status byte of packet mode (TIOCPKT_*).
pub(crate) const TIOCPKT_DATA: u8 = 0;
pub(crate) const TIOCPKT_FLUSHREAD: u8 = 1;
pub(crate) const TIOCPKT_FLUSHWRITE: u8 = 2;
pub(crate) const TIOCPKT_STOP: u8 = 4;
pub(crate) const TIOCPKT_START: u8 = 8;
pub(crate) const TIOCPKT_NOSTOP: u8 = 16;
pub(crate) const TIOCPKT_DOSTOP: u8 = 32;
pub(crate) const TIOCPKT_IOCTL: u8 = 64;

// ============================================================================
// Master read buffer (slave output + echo, waiting for master read)
// ============================================================================

/// Master-side buffer capacity (Linux uses one 8K buffer per pty).
const MASTER_RX_BUF: usize = 8192;

/// Master read buffer. The 8KB storage is Boxed, NOT inline: PtyPair is
/// constructed by value (PtyPair::new → return value → Arc::new copy) and an
/// 8KB inline array made every one of those moves shuffle 8KB through
/// debug-build stack frames — the open("/dev/ptmx") chain then ran past the
/// kernel stack bottom into the adjacent heap page (see the KERNEL_STACK_SIZE
/// note in config.rs). With the buffer boxed, PtyPair shrinks to ~4.5KB and
/// the deepest pty frame drops by ~16KB across the construction chain.
struct MasterRx {
    data: alloc::boxed::Box<[u8; MASTER_RX_BUF]>,
    /// read position (master read side)
    head: usize,
    /// write position (slave write / echo side)
    tail: usize,
}

impl MasterRx {
    fn new() -> Self {
        Self {
            data: alloc::boxed::Box::new([0u8; MASTER_RX_BUF]),
            head: 0,
            tail: 0,
        }
    }

    fn len(&self) -> usize {
        self.tail - self.head
    }

    fn space(&self) -> usize {
        MASTER_RX_BUF - self.len()
    }

    /// Append ALL bytes or nothing (atomic for the ONLCR two-byte pair).
    fn write_exact(&mut self, bytes: &[u8]) -> bool {
        if self.space() < bytes.len() {
            return false;
        }
        for &b in bytes {
            self.data[self.tail % MASTER_RX_BUF] = b;
            self.tail += 1;
        }
        true
    }

    /// Copy out up to buf.len() buffered bytes.
    fn read(&mut self, buf: &mut [u8]) -> usize {
        let n = self.len().min(buf.len());
        for i in 0..n {
            buf[i] = self.data[(self.head + i) % MASTER_RX_BUF];
        }
        self.head += n;
        n
    }

    /// Drop what waits for the master's reads (TCIFLUSH on the master).
    fn clear(&mut self) {
        self.head = 0;
        self.tail = 0;
    }
}

// ============================================================================
// PtyPair
// ============================================================================

pub struct PtyPair {
    /// pty index N → /dev/pts/N (monotonic, never reused)
    pub index: u32,
    /// slave-side terminal: line discipline, termios, input queue
    pub tty: TtyDevice,
    /// slave output + echo waiting for master read
    master_rx: Spinlock<MasterRx>,
    /// master readers blocked on empty master_rx
    master_waitq: WaitQueueHead,
    /// slave writers blocked on full master_rx
    master_space_waitq: WaitQueueHead,
    /// open-file-description refcounts (one per open, not per dup)
    master_refs: AtomicI32,
    slave_refs: AtomicI32,
    /// last master description closed
    master_closed: AtomicBool,
    /// last slave description closed
    slave_closed: AtomicBool,
    /// TTY_PTY_LOCK: a fresh ptmx pair is born LOCKED (reference
    /// ptmx_open); the slave open fails EIO until TIOCSPTLCK 0
    /// (unlockpt) clears it.
    locked: AtomicBool,
    /// TIOCPKT: the master reads a status byte ahead of the data.
    pub(crate) packet: AtomicBool,
    /// Status bits (TIOCPKT_*) waiting for the master's next read: the
    /// reference's ctrl.pktstatus of the slave.
    pub(crate) pktstatus: AtomicU8,
    /// The slave's output is stopped: its writes answer 0 (the
    /// reference's flow.stopped of the slave, pty_write).
    slave_stopped: AtomicBool,
    /// ... and stopped through TCXONC, which IXANY does not undo
    /// (flow.tco_stopped).
    slave_tco_stopped: AtomicBool,
    /// The master's output is stopped (TCXONC on the master): its writes
    /// answer 0.
    pub(crate) master_stopped: AtomicBool,
    /// Where the slave's name lives: the devpts instance of the master
    /// and, in it, the name of the slave — its index (the reference
    /// keeps the slave's dentry in the slave tty's driver_data).
    devpts: Spinlock<Option<DevptsName>>,
}

/// The devpts instance of a pair: the dentry of its root, for the
/// cached names under it, and the slave's inode in it.
struct DevptsName {
    root: Arc<crate::fs::dentry::Dentry>,
    root_inode: Arc<crate::fs::inode::Inode>,
    slave: Arc<crate::fs::inode::Inode>,
}

impl PtyPair {
    fn new(index: u32) -> Self {
        Self {
            index,
            tty: TtyDevice::new(pty_output, 0),
            master_rx: Spinlock::new(MasterRx::new()),
            master_waitq: WaitQueueHead::new(),
            master_space_waitq: WaitQueueHead::new(),
            master_refs: AtomicI32::new(0),
            slave_refs: AtomicI32::new(0),
            master_closed: AtomicBool::new(false),
            slave_closed: AtomicBool::new(false),
            locked: AtomicBool::new(true),
            packet: AtomicBool::new(false),
            pktstatus: AtomicU8::new(0),
            slave_stopped: AtomicBool::new(false),
            slave_tco_stopped: AtomicBool::new(false),
            master_stopped: AtomicBool::new(false),
            devpts: Spinlock::new(None),
        }
    }

    /// TIOCSPTLCK: lock or unlock the slave (pty_set_lock).
    pub(crate) fn set_lock(&self, locked: bool) {
        self.locked.store(locked, Ordering::Release);
    }

    /// Drop the data that waits for the master's reads (TCIFLUSH on the
    /// master).
    pub(crate) fn master_rx_flush(&self) {
        self.master_rx.lock_irqsave().clear();
    }

    /// Report `bits` to a master in packet mode: its next read returns
    /// them, and a reader waiting for data wakes (the reference keeps the
    /// bits in the slave's ctrl.pktstatus and wakes the master's
    /// read_wait).
    pub(crate) fn report_status(&self, bits: u8) {
        if !self.packet.load(Ordering::Acquire) {
            return;
        }
        self.pktstatus.fetch_or(bits, Ordering::AcqRel);
        self.master_waitq.wake_up_all();
    }

    /// Stop or start the slave's output (stop_tty and start_tty on the
    /// slave): the change reaches the master as TIOCPKT_STOP or
    /// TIOCPKT_START.
    pub(crate) fn set_slave_output(&self, stopped: bool, by_tcxonc: bool) {
        if self.slave_stopped.swap(stopped, Ordering::AcqRel) == stopped {
            return;
        }
        self.slave_tco_stopped
            .store(stopped && by_tcxonc, Ordering::Release);
        let gone = if stopped { TIOCPKT_START } else { TIOCPKT_STOP };
        self.pktstatus.fetch_and(!gone, Ordering::AcqRel);
        self.report_status(if stopped { TIOCPKT_STOP } else { TIOCPKT_START });
    }

    /// A byte written to the master that is not input: True when it was
    /// consumed. With IXON on, the stop and start characters stop and
    /// start the slave's output; with IXON and IXANY on, any other byte
    /// starts it again unless TCXONC stopped it
    /// (n_tty_receive_char_flow_ctrl, n_tty_receive_char).
    fn flow_control_byte(&self, c: u8) -> bool {
        let tio = self.tty.get_termios();
        let (start, stop) = (tio.c_cc[VSTART], tio.c_cc[VSTOP]);
        if tio.c_iflag & IXON != 0 && stop != 0 && c == stop {
            self.set_slave_output(true, false);
            return true;
        }
        if tio.c_iflag & IXON != 0 && start != 0 && c == start {
            self.set_slave_output(false, false);
            return true;
        }
        if self.slave_stopped.load(Ordering::Acquire)
            && !self.slave_tco_stopped.load(Ordering::Acquire)
            && tio.c_iflag & IXON != 0
            && tio.c_iflag & IXANY != 0
        {
            self.set_slave_output(false, false);
        }
        false
    }

    /// Whether a termios makes ^S and ^Q the flow control of the output
    /// (pty_set_termios).
    fn flow_is_xon_xoff(tio: &Termios) -> bool {
        tio.c_iflag & IXON != 0 && tio.c_cc[VSTOP] == 0x13 && tio.c_cc[VSTART] == 0x11
    }

    /// The slave's termios changed (pty_set_termios): a master in packet
    /// mode is told whether ^S and ^Q are flow control now, and whether
    /// EXTPROC was set or cleared by the change.
    pub(crate) fn termios_changed(&self, old: &Termios) {
        if !self.packet.load(Ordering::Acquire) {
            return;
        }
        let new = self.tty.get_termios();
        let (old_flow, new_flow) = (Self::flow_is_xon_xoff(old), Self::flow_is_xon_xoff(&new));
        if old_flow != new_flow {
            self.pktstatus
                .fetch_and(!(TIOCPKT_DOSTOP | TIOCPKT_NOSTOP), Ordering::AcqRel);
            self.report_status(if new_flow { TIOCPKT_DOSTOP } else { TIOCPKT_NOSTOP });
        }
        if (old.c_lflag | new.c_lflag) & EXTPROC != 0 {
            self.report_status(TIOCPKT_IOCTL);
        }
    }

    /// TCIOFF and TCION: this side writes its stop or start character to
    /// the other side (send_prio_char). The slave takes it as if the
    /// master had typed it. The master's line discipline consumes it with
    /// IXON on and stops or starts the master's output; otherwise the
    /// master reads it.
    fn send_xchar(&self, from_master: bool, ch: u8) {
        if from_master {
            if !self.flow_control_byte(ch) {
                self.tty.receive_byte(ch);
            }
            return;
        }
        let tio = self.tty.get_termios();
        let flow = tio.c_iflag & IXON != 0 && ch != 0 && (ch == tio.c_cc[VSTOP] || ch == tio.c_cc[VSTART]);
        if flow {
            self.master_stopped
                .store(ch == tio.c_cc[VSTOP], Ordering::Release);
        } else {
            self.master_rx_write_exact(&[ch]);
            self.master_waitq.wake_up_all();
        }
    }

    pub(crate) fn master_rx_len(&self) -> usize {
        self.master_rx.lock_irqsave().len()
    }

    fn master_rx_space(&self) -> usize {
        self.master_rx.lock_irqsave().space()
    }

    fn master_rx_read(&self, buf: &mut [u8]) -> usize {
        self.master_rx.lock_irqsave().read(buf)
    }

    fn master_rx_write_exact(&self, bytes: &[u8]) -> bool {
        self.master_rx.lock_irqsave().write_exact(bytes)
    }
}

/// TtyDevice output sink for a pty slave: program output / echo lands in
/// the master read buffer. `ctx` is the owning PtyPair (set before the pair
/// is published; valid whenever the TtyDevice is reachable).
fn pty_output(ctx: usize, bytes: &[u8]) {
    if ctx == 0 {
        return;
    }
    // SAFETY: ctx is the Arc::as_ptr of the owning PtyPair, set once at
    // alloc time; the pair outlives every File referencing it.
    let pair = crate::fs::edges::raw_ref(ctx as *const PtyPair);
    let _ = pair.master_rx_write_exact(bytes);
}

// ============================================================================
// Global pty table
// ============================================================================

/// Live pty pairs by index.
static PTY_TABLE: Spinlock<BTreeMap<u32, Arc<PtyPair>>> = Spinlock::new(BTreeMap::new());
/// Monotonic pty index allocator (indexes are never reused).
static NEXT_PTY_INDEX: AtomicU32 = AtomicU32::new(0);

/// Make a new pty pair in the devpts instance whose root is `root`, the
/// way the open of a master does (ptmx_open): the pair takes the next
/// index, its slave's device operations are registered for 136:index,
/// and the slave's node is made in the instance under its index
/// (devpts_pty_new). None leaves nothing behind.
pub(crate) fn alloc_pty_of(
    root: &Arc<crate::fs::dentry::Dentry>,
    root_inode: &Arc<crate::fs::inode::Inode>,
) -> Option<Arc<PtyPair>> {
    let index = NEXT_PTY_INDEX.fetch_add(1, Ordering::Relaxed);
    // Leave headroom: minor numbers are u32; 0xFFF_FFFF is effectively
    // "never reached" for a kernel session.
    if index >= 0xFFF_FFFF {
        NEXT_PTY_INDEX.store(0xFFF_FFFF, Ordering::Relaxed);
        return None;
    }

    let pair = Arc::new(PtyPair::new(index));
    // Back-pointer for the tty output sink (before publication).
    pair.tty.set_output_ctx(Arc::as_ptr(&pair) as usize);

    // The slave's device operations, by its device number: the node of
    // the slave is a character node like any other (tmpfs_get_file_ops).
    crate::fs::devfs::registry::register_char_device(
        DevNo::new(PTY_SLAVE_MAJOR, index),
        &PTY_SLAVE_OPS,
    )
    .ok()?;

    match crate::fs::tmpfs::devpts_pty_new(root_inode, index) {
        Ok(slave) => {
            *pair.devpts.lock_irqsave() = Some(DevptsName {
                root: root.clone(),
                root_inode: root_inode.clone(),
                slave,
            });
            // A name cached before the node existed would mask it.
            root.remove_child(&format!("{}", index));
        }
        Err(_) => {
            crate::fs::devfs::registry::unregister_char_device(DevNo::new(PTY_SLAVE_MAJOR, index));
            return None;
        }
    }

    PTY_TABLE.lock_irqsave().insert(index, pair.clone());
    Some(pair)
}

/// Destroy a pair: drop it from the table and unregister its device
/// number. Its name in devpts is gone already, with the master
/// (ptmx_close). Idempotent (concurrent last-master/last-slave closes).
fn destroy_pair(pair: &PtyPair) {
    let removed = PTY_TABLE.lock_irqsave().remove(&pair.index);
    if removed.is_none() {
        return; // someone else already destroyed it
    }
    crate::fs::devfs::registry::unregister_char_device(DevNo::new(PTY_SLAVE_MAJOR, pair.index));
}

// ============================================================================
// devfs integration
// ============================================================================

/// Called from devfs::init() — register the ptmx device ops. (/dev/ptmx
/// is a devtmpfs node; the ptmx of a devpts instance is made with the
/// instance, tmpfs::create_devpts_instance.)
pub fn devfs_register() {
    let _ = crate::fs::devfs::registry::register_char_device(DEV_PTMX, &PTMX_OPS);
}

// ============================================================================
// open hooks (called from the devfs and devpts inode open callbacks)
// ============================================================================

/// open of a master: /dev/ptmx, or the ptmx of a devpts instance. A
/// fresh pair is made in the instance (ptmx_open).
pub fn ptmx_open(file: &File) -> i32 {
    // devpts_acquire: the instance the master belongs to. There is none
    // without a devpts mounted at "pts" next to the ptmx node: ENODEV.
    let Some(instance) = crate::fs::tmpfs::devpts_acquire(file) else {
        return crate::errno::Errno::NoSuchDevice.as_neg_i32();
    };
    let pair = match alloc_pty_of(&instance.0, &instance.1) {
        Some(p) => p,
        None => return crate::errno::Errno::OutOfMemory.as_neg_i32(),
    };
    pair.master_refs.fetch_add(1, Ordering::AcqRel);
    // Ownership of one Arc ref moves into the File's private_data; the
    // close op reconstructs it with Arc::from_raw.
    file.set_private_data(Arc::into_raw(pair) as *mut u8);
    0
}

/// open("/dev/pts/N") — attach this description to the live pair N.
pub fn slave_open(file: &File, minor: u32) -> i32 {
    let pair = PTY_TABLE.lock_irqsave().get(&minor).cloned();
    let pair = match pair {
        Some(p) => p,
        None => return crate::errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
    };
    if pair.master_closed.load(Ordering::Acquire) {
        return crate::errno::Errno::IOError.as_neg_i32();
    }
    // TTY_PTY_LOCK parity: while the master still holds the lock the
    // slave open fails EIO (LTP pty01's pre-unlockpt open must fail).
    if pair.locked.load(Ordering::Acquire) {
        return crate::errno::Errno::IOError.as_neg_i32();
    }
    // Reopen after all previous slaves closed: clear the stale closed flag
    // (0→1 transition), or the master would keep seeing EIO/POLLHUP.
    if pair.slave_refs.fetch_add(1, Ordering::AcqRel) == 0 {
        pair.slave_closed.store(false, Ordering::Release);
    }
    file.set_private_data(Arc::into_raw(pair) as *mut u8);
    0
}

// ============================================================================
// File helpers
// ============================================================================

/// Borrow the PtyPair behind a master/slave File (None after close).
fn pair_of<'a>(file: &'a File) -> Option<&'a PtyPair> {
    // private_data is either null or an Arc::into_raw(PtyPair) installed
    // by ptmx_open/slave_open; the Arc ref held by the File keeps it
    // alive (INV-FS-FILEPRIV-1, the framework edge).
    crate::fs::edges::file_privdata_arc_ref::<PtyPair>(file)
}

fn nonblock(file: &File) -> bool {
    file.flags().bits() & FileFlags::O_NONBLOCK != 0
}

// ============================================================================
// Master file operations (/dev/ptmx)
// ============================================================================

fn ptmx_read(file: &File, buf: &mut [u8]) -> isize {
    use crate::errno::constants::{EAGAIN, EBADF, EINTR, EIO};

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return -(EBADF as isize),
    };
    if buf.is_empty() {
        return 0;
    }
    let nb = nonblock(file);
    // Packet mode (TIOCPKT): every read starts with a status byte.
    let packet = pair.packet.load(Ordering::Acquire);

    loop {
        // A change of state comes first, as a packet of its own — also
        // when the slave side is gone (n_tty_read tests for it first).
        if packet {
            let status = pair.pktstatus.swap(0, Ordering::AcqRel);
            if status != 0 {
                buf[0] = status;
                return 1;
            }
        }
        if pair.master_rx_len() > 0 {
            // In packet mode the status byte of data goes ahead of it.
            let data: &mut [u8] = if packet {
                buf[0] = TIOCPKT_DATA;
                &mut buf[1..]
            } else {
                &mut buf[..]
            };
            let n = pair.master_rx_read(data);
            // Space freed for slave writers.
            pair.master_space_waitq.wake_up_all();
            return (n + usize::from(packet)) as isize;
        }
        // The output the slave left behind is read first; with nothing
        // left, a slave side that is gone fails the read with EIO
        // (n_tty_read tests the input before TTY_OTHER_CLOSED).
        if pair.slave_closed.load(Ordering::Acquire) {
            return -(EIO as isize);
        }
        if nb {
            return -(EAGAIN as isize);
        }

        // Blocking read (pipe.rs wait discipline).
        let current = match crate::sched::current() {
            Some(task) => task,
            None => return 0,
        };

        pair.master_waitq.prepare_to_wait(current, false, true);

        // Re-check AFTER registering (lost-wakeup guard).
        if pair.master_rx_len() > 0
            || pair.slave_closed.load(Ordering::Acquire)
            || pair.pktstatus.load(Ordering::Acquire) != 0
        {
            pair.master_waitq.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            continue;
        }

        if crate::signal::signal_pending() {
            pair.master_waitq.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            return -(EINTR as isize);
        }

        // R54: re-arm interrupts so ticks/IPIs reach this CPU.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();

        pair.master_waitq.finish_wait(current);

        if crate::signal::signal_pending() {
            return -(EINTR as isize);
        }
    }
}

fn ptmx_write(file: &File, buf: &[u8]) -> isize {
    use crate::errno::constants::{EBADF, EIO};

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return -(EBADF as isize),
    };
    // Writing to a master whose slave is gone: EIO.
    if pair.slave_closed.load(Ordering::Acquire) {
        return -(EIO as isize);
    }
    // Output stopped through TCXONC on the master: the write answers 0.
    if pair.master_stopped.load(Ordering::Acquire) {
        return 0;
    }
    // Keyboard input: run each byte through the slave line discipline
    // (canonical editing / echo / ISIG). Never blocks.
    for &c in buf {
        if pair.flow_control_byte(c) {
            continue;
        }
        pair.tty.receive_byte(c);
    }
    buf.len() as isize
}

fn ptmx_poll(file: &File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return 0,
    };
    let mut ready = 0u16;
    // A status packet is there to read as soon as its bits are set.
    if events & POLLIN != 0
        && (pair.master_rx_len() > 0 || pair.pktstatus.load(Ordering::Acquire) != 0)
    {
        ready |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0
        && !pair.slave_closed.load(Ordering::Acquire)
        && !pair.master_stopped.load(Ordering::Acquire)
    {
        ready |= POLLOUT | POLLWRNORM;
    }
    // Slave gone: POLLHUP is reported regardless of requested events.
    if pair.slave_closed.load(Ordering::Acquire) {
        ready |= POLLHUP;
    }
    ready
}

fn ptmx_close(file: &File) -> i32 {
    // Reclaim the Arc installed by ptmx_open (INV-FS-FILEPRIV-1),
    // dropping one ref.
    if let Some(pair) = crate::fs::edges::file_privdata_arc_take::<PtyPair>(file) {

        if pair.master_refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Last master description closed.
            pair.master_closed.store(true, Ordering::Release);
            // devpts_pty_kill: the slave loses its name in the instance,
            // whatever is still open on the slave side.
            if let Some(name) = pair.devpts.lock_irqsave().take() {
                crate::fs::tmpfs::devpts_pty_kill(&name.root_inode, pair.index);
                name.root.remove_child(&format!("{}", pair.index));
            }
            // Slave readers get persistent EOF.
            pair.tty.hungup.store(true, Ordering::Release);
            pair.tty.read_waitq.wake_up_all();
            // Slave writers blocked on a full master buffer: release them
            // into the EPIPE path.
            pair.master_space_waitq.wake_up_all();
            // SIGHUP the slave's foreground process group.
            let pgid = pair.tty.fg_pgrp.load(Ordering::Acquire);
            if pgid != 0 {
                crate::signal::send_signal_to_pgid(pgid, Signal::SIGHUP as i32);
            }
            // Destroy the pair if the slave side is gone too.
            if pair.slave_refs.load(Ordering::Acquire) == 0 {
                destroy_pair(&pair);
            }
        }
        drop(pair);
    }
    0
}

/// /dev/ptmx file operations (every open description allocates its own pty;
/// per-pair state lives in private_data).
pub static PTMX_OPS: FileOps = FileOps::builder()
    .read(ptmx_read)
    .write(ptmx_write)
    .close(ptmx_close)
    .poll(ptmx_poll)
    .splice(true, true)
    .build();

// ============================================================================
// Slave file operations (/dev/pts/N)
// ============================================================================

fn pty_slave_read(file: &File, buf: &mut [u8]) -> isize {
    use crate::errno::constants::EBADF;

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return -(EBADF as isize),
    };
    // Master gone → read_input returns EOF (hungup) — task spec.
    pair.tty.read_input(buf, nonblock(file))
}

fn pty_slave_write(file: &File, buf: &[u8]) -> isize {
    use crate::errno::constants::{EAGAIN, EBADF, EINTR, EIO};

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return -(EBADF as isize),
    };
    // Master hangup: EIO, never SIGPIPE — PTYs are not pipes (the
    // reference's tty_write fails hung-up ttys with -EIO; LTP pty01
    // test2 closes the master first and expects the slave write to
    // merely FAIL).
    if pair.master_closed.load(Ordering::Acquire) {
        return -(EIO as isize);
    }
    // Output stopped (^S with IXON on, or TCXONC with TCOOFF): the write
    // answers 0, as the reference's pty_write does on a stopped tty.
    if pair.slave_stopped.load(Ordering::Acquire) {
        return 0;
    }
    if buf.is_empty() {
        return 0;
    }
    let nb = nonblock(file);

    // Program output path: OPOST/ONLCR translation then master buffer.
    let onlcr = pair.tty.output_translates_nl();

    let mut written: usize = 0;
    let mut i: usize = 0;
    while i < buf.len() {
        let out: &[u8] = if onlcr && buf[i] == b'\n' {
            b"\r\n"
        } else {
            core::slice::from_ref(&buf[i])
        };

        if pair.master_rx_write_exact(out) {
            pair.master_waitq.wake_up_all();
            written += 1;
            i += 1;
            continue;
        }

        // Master buffer full and master gone: EIO (same hangup rule).
        if pair.master_closed.load(Ordering::Acquire) {
            return if written > 0 { written as isize } else { -(EIO as isize) };
        }
        if nb {
            return if written > 0 { written as isize } else { -(EAGAIN as isize) };
        }

        // Block for space (pipe.rs wait discipline).
        let current = match crate::sched::current() {
            Some(task) => task,
            None => return written as isize,
        };

        pair.master_space_waitq.prepare_to_wait(current, false, true);

        if pair.master_rx_space() >= out.len()
            || pair.master_closed.load(Ordering::Acquire)
        {
            pair.master_space_waitq.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            continue;
        }

        if crate::signal::signal_pending() {
            pair.master_space_waitq.finish_wait(current);
            crate::sched::dequeue_task(&*current);
            if written > 0 {
                return written as isize;
            }
            return -(EINTR as isize);
        }

        // R54: re-arm interrupts so ticks/IPIs reach this CPU.
        crate::arch::cpu::restore_irq(true);
        crate::sched::schedule();

        pair.master_space_waitq.finish_wait(current);

        if crate::signal::signal_pending() {
            if written > 0 {
                return written as isize;
            }
            return -(EINTR as isize);
        }
    }

    written as isize
}

fn pty_slave_poll(file: &File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;

    let pair = match pair_of(file) {
        Some(p) => p,
        None => return 0,
    };
    let mut ready = 0u16;
    if events & POLLIN != 0
        && (pair.tty.input_poll_ready() || pair.tty.hungup.load(Ordering::Acquire))
    {
        ready |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0
        && pair.master_rx_space() > 0
        && !pair.slave_stopped.load(Ordering::Acquire)
    {
        ready |= POLLOUT | POLLWRNORM;
    }
    // Master gone: POLLHUP regardless of requested events.
    if pair.tty.hungup.load(Ordering::Acquire) {
        ready |= POLLHUP;
    }
    ready
}

fn pty_slave_close(file: &File) -> i32 {
    // Reclaim the Arc installed by slave_open (INV-FS-FILEPRIV-1),
    // dropping one ref.
    if let Some(pair) = crate::fs::edges::file_privdata_arc_take::<PtyPair>(file) {

        if pair.slave_refs.fetch_sub(1, Ordering::AcqRel) == 1 {
            // Last slave description closed.
            pair.slave_closed.store(true, Ordering::Release);
            // Master read/poll get EIO/POLLHUP.
            pair.master_waitq.wake_up_all();
            // Destroy the pair if the master side is gone too.
            if pair.master_refs.load(Ordering::Acquire) == 0 {
                destroy_pair(&pair);
            }
        }
        drop(pair);
    }
    0
}

/// /dev/pts/N file operations (shared table; per-pair state in private_data).
pub static PTY_SLAVE_OPS: FileOps = FileOps::builder()
    .read(pty_slave_read)
    .write(pty_slave_write)
    .close(pty_slave_close)
    .poll(pty_slave_poll)
    .splice(true, true)
    .build();

// ============================================================================
// Per-fd tty ioctl dispatch
// ============================================================================

/// Handle tty ioctls for pty master/slave Files.
///
/// Returns Some(ret) when `file` is a pty end and the request was handled
/// (or is a pty-specific stub); returns None when the file is not a pty or
/// the request must fall through to the generic handler (FIONBIO, ...).

/// pty's uaccess edges (unsafe-slim L4): thin safe wrappers over the
/// arch copy pair. Sound because the arch copies are exception-table
/// guarded — ANY user address is sound to try (a fault returns the
/// uncopied count instead of faulting); the access_ok pre-checks in
/// each ioctl arm stay as the fast-path validation.
#[inline]
fn copy_out(arg: usize, buf: &[u8]) -> bool {
    // SAFETY: exception-table copy; `arg` was access_ok-validated by
    // the caller arm; returns true on fault (uncopied > 0).
    crate::fs::edges::copy_to_user_bytes(arg as *mut u8, buf) > 0
}

#[inline]
fn copy_in(arg: usize, buf: &mut [u8]) -> bool {
    // SAFETY: exception-table copy into a kernel buffer of exactly
    // buf.len(); returns true on fault.
    crate::fs::edges::copy_from_user_bytes(buf, arg as *const u8) > 0
}

pub fn pty_ioctl(file: &File, request: u32, arg: usize) -> Option<i64> {
    use crate::arch::uaccess::{access_ok, copy_from_user, copy_to_user};
    use crate::errno::constants::EFAULT;

    let ops = file.get_ops()?;
    let is_master = core::ptr::eq(ops as *const _, &PTMX_OPS as *const _);
    let is_slave = core::ptr::eq(ops as *const _, &PTY_SLAVE_OPS as *const _);
    if !is_master && !is_slave {
        return None; // not a pty — generic path
    }
    let pair = match pair_of(file) {
        Some(p) => p,
        None => return Some(-(crate::errno::constants::EBADF as i64)),
    };

    // SAFETY: user pointers are access_ok-validated before each copy; kernel
    // buffers are stack arrays of the exact request size.
    match request {
        TCGETS => {
            // Kernel-ABI termios = 36 bytes (c_cc[19]); the 52-byte
            // wire copy overflowed glibc tcgetattr's stack buffer.
            if arg == 0 || !access_ok(arg, TERMIOS_KERNEL_SIZE) {
                return Some(-(EFAULT as i64));
            }
            let tio = pair.tty.get_termios();
            let mut kbuf = [0u8; TERMIOS_KERNEL_SIZE];
            termios_to_kernel_bytes(&tio, &mut kbuf);
            if copy_out(arg, &kbuf) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        TCSETS | TCSETSW | TCSETSF => {
            if arg == 0 || !access_ok(arg, TERMIOS_KERNEL_SIZE) {
                return Some(-(EFAULT as i64));
            }
            let mut kbuf = [0u8; TERMIOS_KERNEL_SIZE];
            if copy_in(arg, &mut kbuf) {
                return Some(-(EFAULT as i64));
            }
            let old = pair.tty.get_termios();
            if request == TCSETSF {
                // The flush of the slave's input is told to a master in
                // packet mode (n_tty_flush_buffer).
                if is_slave {
                    pair.report_status(TIOCPKT_FLUSHREAD);
                }
                pair.tty.flush_input();
            }
            let new = termios_from_kernel_bytes(&kbuf);
            pair.tty.set_termios(new);
            pair.termios_changed(&old);
            Some(0)
        }
        TCGETA => {
            if arg == 0 || !access_ok(arg, TERMIO_USER_SIZE) {
                return Some(-(EFAULT as i64));
            }
            let tio = pair.tty.get_termios();
            let mut kbuf = [0u8; TERMIO_USER_SIZE];
            termios_to_termio_bytes(&tio, &mut kbuf);
            if copy_out(arg, &kbuf) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        TCSETA | TCSETAW | TCSETAF => {
            if arg == 0 || !access_ok(arg, TERMIO_USER_SIZE) {
                return Some(-(EFAULT as i64));
            }
            let mut kbuf = [0u8; TERMIO_USER_SIZE];
            if copy_in(arg, &mut kbuf) {
                return Some(-(EFAULT as i64));
            }
            let base = pair.tty.get_termios();
            let tio = termios_from_termio_bytes(&kbuf, &base);
            if request == TCSETAF {
                if is_slave {
                    pair.report_status(TIOCPKT_FLUSHREAD);
                }
                pair.tty.flush_input();
            }
            pair.tty.set_termios(tio);
            pair.termios_changed(&base);
            Some(0)
        }
        TIOCGWINSZ => {
            if arg == 0 || !access_ok(arg, 8) {
                return Some(-(EFAULT as i64));
            }
            let ws = pair.tty.get_winsize().to_le_bytes();
            if copy_out(arg, &ws) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        TIOCSWINSZ => {
            if arg == 0 || !access_ok(arg, 8) {
                return Some(-(EFAULT as i64));
            }
            let mut kbuf = [0u8; 8];
            if copy_in(arg, &mut kbuf) {
                return Some(-(EFAULT as i64));
            }
            let ws = crate::fs::tty::WinSize::from_le_bytes(&kbuf);
            if pair.tty.set_winsize(ws) {
                // Notify the foreground process group, like Linux.
                pair.tty.send_sigwinch();
            }
            Some(0)
        }
        TIOCGPGRP => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let pgid = pair.tty.fg_pgrp.load(Ordering::Acquire);
            // No foreground pgrp ever set: report the CALLER's process
            // group as foreground. Rux has no ctty-acquisition on open
            // (where Linux sets fg_pgrp to the acquiring session
            // leader's pgrp), and this is the same net effect for the
            // first shell on the tty. Both alternatives spin real
            // shells in their "am I in the foreground?" loops, which
            // never see their own pgrp: success-with-0 (old behavior)
            // looped dash's setjobctl forever; ENOTTY loops mrsh
            // (4c81598 shell/job.c checks tcgetpgrp == getpgrp() with
            // no -1 handling, 100% CPU since boot as init).
            let pgid = if pgid == 0 {
                crate::process::current_pgid()
            } else {
                pgid
            };
            if copy_out(arg, &pgid.to_le_bytes()) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        TIOCSCTTY if is_slave => {
            // Controlling-terminal bookkeeping is not modeled (the generic
            // arm just accepts the request); the part callers observe is
            // job control: reference tiocsctty -> __proc_set_tty makes the
            // caller's process group the tty's foreground group, so ^C/^Z
            // typed into the master reach the session the slave now
            // controls (login_tty, sshd, VTE: setsid + TIOCSCTTY). Seed it
            // only when unset — an existing TIOCSPGRP choice wins.
            let _ = pair.tty.fg_pgrp.compare_exchange(
                0,
                crate::process::current_pgid(),
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            Some(0)
        }
        TIOCSPGRP => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let mut kbuf = [0u8; 4];
            if copy_in(arg, &mut kbuf) {
                return Some(-(EFAULT as i64));
            }
            let pgid = u32::from_le_bytes(kbuf);
            pair.tty.fg_pgrp.store(pgid, Ordering::Release);
            Some(0)
        }
        TIOCGPTN if is_master => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            if copy_out(arg, &pair.index.to_le_bytes()) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        // TIOCSPTLCK (pty_set_lock): the argument is always read; a null
        // or unreadable one is EFAULT.
        TIOCSPTLCK => {
            if !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let mut v: [u8; 4] = [0; 4];
            if copy_in(arg, &mut v) {
                return Some(-(EFAULT as i64));
            }
            let lock = i32::from_le_bytes(v) != 0;
            if let Some(pair) = pair_of(file) {
                pair.set_lock(lock);
            }
            Some(0)
        }
        // TIOCGPTPEER: open the slave of this master's pair and return
        // its fd as the ioctl result (Linux devpts pty_open_peer). This
        // is how glibc >= 2.28's openpty() acquires the slave — it never
        // calls open("/dev/pts/N") itself. Before this was implemented,
        // the request fell into the console ioctl fallback, which
        // "simplified" every unknown 'T' ioctl to success(0): openpty
        // then believed fd 0 was the slave. fd 0 was really the console
        // (or whatever lived there), so every shell spawned through
        // openpty — xterm's interactive child included — wired stdio to
        // the wrong file: bash hung silently on the console, dash spun
        // in its tcsetpgrp retry loop, and bare `xterm` could never run
        // a working shell.
        TIOCGPTPEER if is_master => {
            use crate::fs::file::{get_file_fd_install, File, FileFlags};

            const O_RDWR: u32 = 0o2;
            const O_NONBLOCK: u32 = 0o4000;
            const O_CLOEXEC: u32 = 0o2000000;

            if pair.master_closed.load(Ordering::Acquire) {
                // as_neg_i32 is ALREADY negative — a plain -(...) turned the
                // EIO into +5, which the caller read as the new fd number.
                return Some(crate::errno::Errno::IOError.as_neg_i32() as i64);
            }
            // An owning Arc for the File's private_data (pair_of lends
            // a &static; the close op reconstructs the Arc from the raw
            // pointer, so this must be a real counted reference).
            let pair_arc = match PTY_TABLE.lock_irqsave().get(&pair.index).cloned() {
                Some(p) => p,
                None => {
                    return Some(crate::errno::Errno::IOError.as_neg_i32() as i64)
                }
            };
            // Slave descriptions are O_RDWR regardless of `arg`; Linux
            // honors only O_NONBLOCK | O_CLOEXEC from the caller.
            let flags = O_RDWR | (arg as u32 & (O_NONBLOCK | O_CLOEXEC));
            let file = Arc::new(File::new(FileFlags::new(flags)));
            file.set_ops(&PTY_SLAVE_OPS);
            // The file is opened on the slave's own inode, the dentry the
            // reference opens (tty->link->driver_data), so fstat on the
            // peer fd reports the device 136:N.
            if let Some(name) = pair.devpts.lock_irqsave().as_ref() {
                file.set_inode(name.slave.clone());
            }
            // Reopen-after-last-close discipline identical to slave_open.
            if pair.slave_refs.fetch_add(1, Ordering::AcqRel) == 0 {
                pair.slave_closed.store(false, Ordering::Release);
            }
            file.set_private_data(Arc::into_raw(pair_arc) as *mut u8);

            match get_file_fd_install(Arc::clone(&file)) {
                Some(fd) => {
                    if flags & O_CLOEXEC != 0 {
                        if let Some(fdtable) = crate::sched::get_current_fdtable() {
                            fdtable.set_fd_cloexec(fd, true);
                        }
                    }
                    Some(fd as i64)
                }
                None => {
                    // Install failed. Reclaim the Arc ref stashed in
                    // private_data (no fd owns the File, so its close op
                    // would never run to consume it) and undo the
                    // slave_refs bump with the same last-close
                    // discipline as pty_slave_close.
                    // SAFETY: we exclusively own `file`; private_data
                    // holds the Arc::into_raw pointer we just installed.
                    if let Some(ptr) = crate::fs::edges::file_privdata_ptr_take(&file) {
                        drop(crate::fs::edges::arc_take(ptr as *const PtyPair));
                    }
                    if pair.slave_refs.fetch_sub(1, Ordering::AcqRel) == 1 {
                        pair.slave_closed.store(true, Ordering::Release);
                    }
                    // Same double-negation fix: this returned +24, which the
                    // caller read as fd 24 (measured: TIOCGPTPEER with the
                    // fd table exhausted answered rc=24, errno untouched).
                    Some(crate::errno::Errno::TooManyOpenFiles.as_neg_i32() as i64)
                }
            }
        }
        TIOCGPTLCK if is_master => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let lock = i32::from(pair.locked.load(Ordering::Acquire));
            if copy_out(arg, &lock.to_le_bytes()) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        // Packet mode (pty_set_pktmode): the bits of the old mode are
        // dropped when it is switched on. Until 2026-12-09 this answered
        // ENOTTY, and the terminal emulator of GNOME (VTE 0.76) gave the
        // terminal up at once: it sets packet mode right after
        // posix_openpt and reports "Failed to open PTY: Inappropriate
        // ioctl for device" when that fails.
        TIOCPKT if is_master => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let mut kbuf = [0u8; 4];
            if copy_in(arg, &mut kbuf) {
                return Some(-(EFAULT as i64));
            }
            let on = i32::from_le_bytes(kbuf) != 0;
            if on {
                if !pair.packet.swap(true, Ordering::AcqRel) {
                    pair.pktstatus.store(0, Ordering::Release);
                }
            } else {
                pair.packet.store(false, Ordering::Release);
            }
            Some(0)
        }
        TIOCGPKT if is_master => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let on = i32::from(pair.packet.load(Ordering::Acquire));
            if copy_out(arg, &on.to_le_bytes()) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        // pty_signal: three signals, to the foreground process group of
        // the slave.
        TIOCSIG if is_master => {
            const SIGINT: i32 = 2;
            const SIGQUIT: i32 = 3;
            const SIGTSTP: i32 = 20;
            let sig = arg as i32;
            if sig != SIGINT && sig != SIGQUIT && sig != SIGTSTP {
                return Some(-(crate::errno::constants::EINVAL as i64));
            }
            let pgid = pair.tty.fg_pgrp.load(Ordering::Acquire);
            if pgid != 0 {
                crate::signal::send_signal_to_pgid(pgid, sig);
            }
            Some(0)
        }
        // __tty_perform_flush: the input queue of this side (TCIFLUSH),
        // the output it queued for the other side (TCOFLUSH), or both.
        // A flush on the slave is told to a master in packet mode
        // (n_tty_packet_mode_flush, pty_flush_buffer); nothing of the
        // output waits ahead of the other side's queue here.
        TCFLSH => {
            if arg > 2 {
                return Some(-(crate::errno::constants::EINVAL as i64));
            }
            if arg == 0 || arg == 2 {
                if is_master {
                    pair.master_rx_flush();
                } else {
                    pair.report_status(TIOCPKT_FLUSHREAD);
                    pair.tty.flush_input();
                }
            }
            if (arg == 1 || arg == 2) && is_slave {
                pair.report_status(TIOCPKT_FLUSHWRITE);
            }
            Some(0)
        }
        // tty_ioctl_tiocxonc: TCOOFF 1 and TCOON 0 stop and start this
        // side's output; TCIOFF 2 and TCION 3 send the stop and the
        // start character to the other side.
        TCXONC => {
            match arg {
                1 | 0 => {
                    let stop = arg == 1;
                    if is_slave {
                        pair.set_slave_output(stop, true);
                    } else {
                        pair.master_stopped.store(stop, Ordering::Release);
                    }
                }
                2 | 3 => {
                    let tio = pair.tty.get_termios();
                    let ch = if arg == 2 { tio.c_cc[VSTOP] } else { tio.c_cc[VSTART] };
                    if ch != 0 {
                        pair.send_xchar(is_master, ch);
                    }
                }
                _ => return Some(-(crate::errno::constants::EINVAL as i64)),
            }
            Some(0)
        }
        // TCSBRK and TCSBRKP (tty_ioctl): a break is sent through the
        // driver's break_ctl, and a pty has none, so send_break answers 0
        // whatever the argument; a non-zero argument to TCSBRK sends none
        // anyway. Neither request was known here (LTP ptem01: tcsendbreak
        // on the master and on the slave).
        TCSBRK | TCSBRKP => Some(0),
        FIONREAD => {
            if arg == 0 || !access_ok(arg, 4) {
                return Some(-(EFAULT as i64));
            }
            let count: u32 = if is_master {
                pair.master_rx_len() as u32
            } else {
                pair.tty.fionread_count() as u32
            };
            if copy_out(arg, &count.to_le_bytes()) {
                return Some(-(EFAULT as i64));
            }
            Some(0)
        }
        _ => None, // FIONBIO and unknown requests → generic path
    }

}
