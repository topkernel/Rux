#![forbid(unsafe_code)]
//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! devfs - Device Filesystem
//!
//! - Mounted at /dev
//! - Manages device nodes
//! - Supports character devices and block devices

// (INV-DEVFS-SHARED-1: the coherent shared-backing family — the
// shared workspace grows/mutates only under the entry's shared lock;
// the fault/read/write rows pin the page span through the backing
// table before touching it.)
pub mod registry;

use alloc::string::String;
use alloc::vec::Vec;
use alloc::format;
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU32, Ordering};
use crate::sync::spinlock::Spinlock;
use crate::fs::file::FileOps;
use super::dev_t::DevNo;

// Re-export device number definitions
pub use super::dev_t;

// ============================================================================
// devfs directory entries
// ============================================================================

/// devfs directory entry type
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DevEntryType {
    /// Directory
    Directory,
    /// Character device
    CharDevice,
    /// Block device (not implemented)
    BlockDevice,
    /// Regular file (devtmpfs semantics: /dev is a tmpfs, userspace
    /// creates real files in it — OH's parameter service keeps its
    /// shared workspace under /dev/__parameters__).
    RegularFile,
    /// Symbolic link (devtmpfs semantics: udev maintains alias links
    /// like /dev/char/226:0 -> ../dri/card0 and /dev/dri/by-path/... ->
    /// ../card0; event processing ABORTS when the link cannot be
    /// created — gdmr22: "Failed to process device, ignoring: Read-only
    /// file system", so card0 never landed in the udev db and seat0
    /// never got master-of-seat). Target bytes live in `data`.
    Symlink,
}

/// devfs directory entry
pub struct DevfsEntry {
    /// Name
    pub name: String,
    /// Type
    pub entry_type: DevEntryType,
    /// Child entries (valid only for directory type)
    pub children: Spinlock<BTreeMap<String, Arc<DevfsEntry>>>,
    /// Device number (valid only for device types)
    pub devno: DevNo,
    /// Permission bits (default 0666). Atomic: chmod (devfs_setattr) writes
    /// this from a shared &Inode while concurrent lookups build fresh inodes
    /// from the same entry. The entry is the authoritative store — the entry
    /// outlives any cached inode, so a chmod survives dentry/icache eviction.
    pub mode: AtomicU32,
    /// Owner uid/gid (grantpt's chmod/chown on /dev/pts/N — see
    /// devfs_setattr). Atomic for the same reason as `mode`.
    pub uid: AtomicU32,
    pub gid: AtomicU32,
    /// File contents (regular files only — devtmpfs file storage)
    pub data: Spinlock<alloc::vec::Vec<u8>>,
    /// Authoritative file size in bytes (regular files). devfs_iget
    /// builds a FRESH Inode per lookup and Inode.size is a plain field,
    /// so a size change through one fd's inode (ftruncate/write) was
    /// invisible to every OTHER open's inode — a mapper's inode kept its
    /// lookup-time snapshot and the mmap EOF gate SIGBUSed mapped pages
    /// of a file that had long since been ftruncated bigger (b74: pid 1
    /// SIGBUS at file_off 0, eff_size 0, while the TRUNC trace showed
    /// 0 -> 10MB minutes earlier — the OH param workspaces mmap across
    /// separate opens). Mode/uid/gid already live on the entry for the
    /// same reason; size joins them.
    pub size: core::sync::atomic::AtomicU64,
    /// Shared page backing for MAP_SHARED mmaps of this regular file
    /// (see SharedFilePages). None until the first shared mapping
    /// fault; regular files only.
    pub shared_pages: Spinlock<Option<SharedFilePages>>,
}

/// True shared-memory backing for a devfs regular file (devtmpfs
/// semantics — Linux tmpfs MAP_SHARED is coherent across processes).
///
/// OH's parameter workspaces (/dev/__parameters__/{param_sec_dac,
/// param_selinux,u:object_r:default_param:s0,...}) are plain files the
/// init process creates (open O_CREAT + ftruncate + mmap MAP_SHARED)
/// and then fills by PLAIN MEMCPY — no msync (WriteParamToSharedMem in
/// the selinux adapter, the param trie builders). Every other process
/// mmaps the same file read-only and expects to see those writes
/// instantly. The generic FileBacked demand-fault path fills each
/// process's PRIVATE page from read_at, so init's memcpy stayed in
/// init's private pages: clients faulted in the empty file, every
/// param label lookup failed ("Can not get security label"), every
/// labeled param set was forbidden — including the bootevent.* family
/// init's boot graph waits on, which froze the boot before the UI
/// stack (SA 5100 sceneboard) ever started (b70 capture: bootanimation
/// + composer_host spin "Waiting for SA:5100" forever).
///
/// Fix: once any MAP_SHARED mapping of the file exists, move the
/// canonical contents into a stable array of physical pages; shared
/// faults map THOSE pages directly (read-write per prot) into every
/// mapper, making the mapping coherent by construction. The read/
/// write/read_at/write_at paths serve the same pages while active.
pub struct SharedFilePages {
    /// Physical frame numbers, one per page of the file (divceil(size)).
    pub pfns: alloc::vec::Vec<usize>,
    /// Logical size in bytes (matches inode size while active).
    pub size: usize,
}

impl DevfsEntry {
    /// Create directory
    pub fn new_dir(name: &str) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::Directory,
            children: Spinlock::new(BTreeMap::new()),
            devno: DevNo::default(),
            mode: AtomicU32::new(0o755),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(alloc::vec::Vec::new()),
            size: core::sync::atomic::AtomicU64::new(0),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Create regular file (devtmpfs file storage)
    pub fn new_file(name: &str, mode: u32) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::RegularFile,
            children: Spinlock::new(BTreeMap::new()),
            devno: DevNo::default(),
            mode: AtomicU32::new(mode & 0o777),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(alloc::vec::Vec::new()),
            size: core::sync::atomic::AtomicU64::new(0),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Create symbolic link (devtmpfs semantics). The target bytes are
    /// stored in `data` (same store regular files use); size is the
    /// target length, as stat(2) reports for symlinks. Linux creates
    /// symlinks with mode 0777 (permission checks happen on traversal,
    /// not on the link node).
    pub fn new_symlink(name: &str, target: &[u8]) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::Symlink,
            children: Spinlock::new(BTreeMap::new()),
            devno: DevNo::default(),
            mode: AtomicU32::new(0o777),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(target.to_vec()),
            size: core::sync::atomic::AtomicU64::new(target.len() as u64),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Create character device
    pub fn new_char_device(name: &str, devno: DevNo) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::CharDevice,
            children: Spinlock::new(BTreeMap::new()),
            devno,
            mode: AtomicU32::new(0o666),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(alloc::vec::Vec::new()),
            size: core::sync::atomic::AtomicU64::new(0),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Create character device with custom permissions
    pub fn new_char_device_with_mode(name: &str, devno: DevNo, mode: u32) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::CharDevice,
            children: Spinlock::new(BTreeMap::new()),
            devno,
            mode: AtomicU32::new(mode & 0o777),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(alloc::vec::Vec::new()),
            size: core::sync::atomic::AtomicU64::new(0),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Create block device node (P1 mknod): recorded major/minor, but no
    /// block driver registry exists yet — open() on it returns ENXIO via
    /// the VFS device-open gate until a driver claims the number.
    pub fn new_block_device(name: &str, devno: DevNo, mode: u32) -> Self {
        Self {
            name: String::from(name),
            entry_type: DevEntryType::BlockDevice,
            children: Spinlock::new(BTreeMap::new()),
            devno,
            mode: AtomicU32::new(mode & 0o777),
            uid: AtomicU32::new(0),
            gid: AtomicU32::new(0),
            data: Spinlock::new(alloc::vec::Vec::new()),
            size: core::sync::atomic::AtomicU64::new(0),
            shared_pages: Spinlock::new(None),
        }
    }

    /// Is directory
    pub fn is_dir(&self) -> bool {
        self.entry_type == DevEntryType::Directory
    }

    /// Is character device
    pub fn is_char_device(&self) -> bool {
        self.entry_type == DevEntryType::CharDevice
    }

    /// Is block device
    pub fn is_block_device(&self) -> bool {
        self.entry_type == DevEntryType::BlockDevice
    }

    /// Is regular file (devtmpfs file storage)
    pub fn is_regular_file(&self) -> bool {
        self.entry_type == DevEntryType::RegularFile
    }

    /// Is symbolic link
    pub fn is_symlink(&self) -> bool {
        self.entry_type == DevEntryType::Symlink
    }
}

// ============================================================================
// devfs filesystem
// ============================================================================

/// devfs global instance
static DEVFS_ROOT: Spinlock<Option<Arc<DevfsEntry>>> = Spinlock::new(None);

/// Initialize devfs
/// /dev/null: reads return EOF, writes discard everything. musl's
/// __init_libc opens /dev/null when a stdio fd is missing (POLLNVAL) and
/// DELIBERATELY crashes (NULL store) if the open fails — without this
/// node any process with a closed stdio fd dies at startup.
fn nulldev_read(_file: &crate::fs::file::File, _buf: &mut [u8]) -> isize {
    0 // immediate EOF
}

fn nulldev_write(file: &crate::fs::file::File, buf: &[u8]) -> isize {
    let _ = file;
    buf.len() as isize // pretend everything was swallowed
}

/// /dev/null is ALWAYS readable (immediate EOF) and writable (discard).
/// Explicit poll op (review 5.2 low: relied on the generic "no handler =
/// ready" fallback, which a future default change would silently break).
fn nulldev_poll(_file: &crate::fs::file::File, _events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM
}

/// /dev/null seek: the reference null_lseek (drivers/char/mem.c) rewinds
/// to 0 and answers 0 whatever the offset and whence — append semantics
/// ("can fopen() both devices with \"a\" now"). Without an lseek op the
/// generic path answered ESPIPE, breaking `> /dev/null` writers that
/// checkpoint their position.
fn nulldev_lseek(file: &crate::fs::file::File, _offset: isize, _whence: i32) -> isize {
    file.set_pos(0);
    0
}

/// /dev/zero and /dev/full seek: the reference memory_lseek
/// (drivers/char/mem.c) allows SEEK_SET/SEEK_CUR to any position, rejects
/// an offset in the errno range with EOVERFLOW ("to avoid userland
/// mistaking f_pos=-9 as -EBADF=-9") and SEEK_END with EINVAL ("no
/// meaning"). Rux's lseek convention reports a negative return as -errno,
/// so the reference's force_successful_syscall_return trick for a
/// negative f_pos has no equivalent here: below -MAX_ERRNO we answer
/// EINVAL (a divergence for the pathological case only), and SEEK_CUR
/// overflow answers EINVAL like every other seek op.
fn memdev_lseek(file: &crate::fs::file::File, offset: isize, whence: i32) -> isize {
    const MAX_ERRNO: isize = 1000;
    let base: i64 = match whence {
        0 => offset as i64,
        1 => match (file.get_pos() as i64).checked_add(offset as i64) {
            Some(v) => v,
            None => return -(crate::errno::constants::EINVAL as isize),
        },
        _ => return -(crate::errno::constants::EINVAL as isize),
    };
    if base < 0 && base >= -(MAX_ERRNO as i64) {
        return -(crate::errno::constants::EOVERFLOW as isize);
    }
    if base < 0 {
        return -(crate::errno::constants::EINVAL as isize);
    }
    file.set_pos(base as u64);
    base as isize
}

pub static NULLDEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(nulldev_read)
    .write(nulldev_write)
    .poll(nulldev_poll)
    .lseek(nulldev_lseek)
    .splice(false, true)
    .build();

/// Stub devices that exist only so the image's boot path finds the node
/// (/dev/bbox, /dev/tun, /dev/fuse, /dev/xpm, /dev/dec,
/// /dev/sched_rtg_ctrl): a read returns EOF and a write is swallowed, like
/// /dev/null, but the node reports NO readiness. /dev/null may be always
/// readable because nothing ever waits on it for data; the stubs' users
/// do: hiview's event server polls /dev/bbox for kernel fault events
/// (base/hiviewdfx/hiview event_server.cpp, BBoxDevice) and reads only
/// what poll reports. With the /dev/null mask every epoll_wait reported
/// the node readable, the read returned EOF, hiview logged "the data
/// length=0 is invalid" and polled again: 160k rounds a second, a CPU
/// burned for the whole boot and the hilog buffer flushed by the warnings.
/// The reference driver (hievent_poll) reports POLLIN only while its ring
/// holds an event and never POLLOUT; an empty ring reports 0.
fn stubdev_poll(_file: &crate::fs::file::File, _events: u16) -> u16 {
    0
}

pub static STUBDEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(nulldev_read)
    .write(nulldev_write)
    .poll(stubdev_poll)
    .build();

// ============================================================================
// devtmpfs node stock: console/tty, mem(1) devices, random
// (U2 — Ubuntu boot needs /dev/console writable by PID 1 and the
//  zero/random family present before udev takes over /dev)
// ============================================================================

/// /dev/console, /dev/tty, /dev/ttyS0 — the UART-backed terminal.
///
/// read goes through the shared console TtyDevice (canonical-mode line
/// discipline, termios settings shared with the pty layer); write does
/// OPOST/ONLCR translation then hits the UART atomically per chunk.
pub(crate) fn condev_read(file: &crate::fs::file::File, buf: &mut [u8]) -> isize {
    use crate::errno::constants::{EAGAIN, EINTR};
    let nonblock = (file.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0;
    // Hand the UART RX ring to the line discipline, then take what it
    // committed (see console::uart_rx_bridge_to_tty): the RX IRQ only
    // fills the ring that exec-provided stdin drains, and it wakes the
    // console tty's readers (console::wake_console_tty_readers) — the
    // reference's tty_flip_buffer_push → n_tty_receive_buf → wake_up
    // chain, with the receive half deferred into this reader's context.
    // A blocking read therefore loops: bridge → nonblocking read → wait
    // for RX (ring bytes) or for input another reader bridged.
    loop {
        crate::console::uart_rx_bridge_to_tty();
        let r = crate::fs::tty::console().read_input(buf, true);
        if r != -(EAGAIN as isize) || nonblock {
            return r;
        }
        let ret = crate::wait_event_interruptible!(
            &crate::fs::tty::console().read_waitq,
            crate::console::uart_has_data()
                || crate::fs::tty::console().input_poll_ready()
        );
        if ret != 0 {
            return -(EINTR as isize);
        }
    }
}

pub(crate) fn condev_write(_file: &crate::fs::file::File, buf: &[u8]) -> isize {
    let onlcr = crate::fs::tty::console().output_translates_nl();
    // Translate \n -> \r\n (OPOST|ONLCR) in 256-byte chunks so a single
    // console write stays atomic per chunk (R20-4 discipline). TX goes
    // through the LOSSLESS user variant (uart_write_user): on a stalled
    // chardev we return a POSIX partial write — the count of user bytes
    // fully emitted — so the libc retries. The old path routed through
    // the printk drop contract while reporting full success, silently
    // losing bulk user output under printk churn (TASK 87.7#2: hiperf
    // report/script echoes vanished mid-boot).
    let mut chunk = [0u8; 256];
    // Translated length per buffered user byte (1, or 2 for \n).
    let mut user_lens = [0usize; 256];
    let mut chunk_len = 0usize;   // translated bytes pending in chunk
    let mut chunk_user = 0usize;  // user bytes pending in chunk
    let mut total = 0usize;       // user bytes fully emitted
    let mut stalled = false;

    // Emit the pending chunk; on success returns true. On a partial
    // emit (persistent chardev stall) counts the whole user bytes that
    // made it and returns false.
    macro_rules! flush_chunk {
        () => {{
            if chunk_len == 0 {
                true
            } else {
                let n = crate::fs::char_dev::uart_write_user(&chunk[..chunk_len]);
                if n < 0 {
                    return n;
                }
                let mut emitted = n as usize;
                let mut done = 0usize;
                for i in 0..chunk_user {
                    if emitted >= user_lens[i] {
                        emitted -= user_lens[i];
                        done += 1;
                    } else {
                        break;
                    }
                }
                total += done;
                let was_user = chunk_user;
                chunk_len = 0;
                chunk_user = 0;
                done == was_user
            }
        }};
    }

    for &b in buf {
        let add: &[u8] = if onlcr && b == b'\n' {
            b"\r\n"
        } else {
            core::slice::from_ref(&b)
        };
        if chunk_len + add.len() > chunk.len() {
            let full = flush_chunk!();
            if !full {
                stalled = true;
                break;
            }
        }
        chunk[chunk_len..chunk_len + add.len()].copy_from_slice(add);
        user_lens[chunk_user] = add.len();
        chunk_user += 1;
        chunk_len += add.len();
    }
    if !stalled {
        let _ = flush_chunk!();
    }
    total as isize
}

pub(crate) fn condev_poll(_file: &crate::fs::file::File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    let mut ready = 0u16;
    // RX bytes still in the UART ring are input too (see condev_read).
    crate::console::uart_rx_bridge_to_tty();
    if events & POLLIN != 0 && crate::fs::tty::console().input_poll_ready() {
        ready |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0 {
        ready |= POLLOUT | POLLWRNORM;
    }
    ready
}

pub(crate) static CONDEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(condev_read)
    .write(condev_write)
    .poll(condev_poll)
    .splice(true, true)
    .build();

/// /dev/zero — reads return zeros, writes discard.
fn zerodev_read(_file: &crate::fs::file::File, buf: &mut [u8]) -> isize {
    buf.fill(0);
    buf.len() as isize
}

fn zerodev_write(file: &crate::fs::file::File, buf: &[u8]) -> isize {
    let _ = file;
    buf.len() as isize
}

fn zerodev_poll(_file: &crate::fs::file::File, _events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM
}

pub static ZERODEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(zerodev_read)
    .write(zerodev_write)
    .poll(zerodev_poll)
    .lseek(memdev_lseek)
    .build();

/// /dev/full — reads return zeros, writes fail with ENOSPC.
fn fulldev_write(_file: &crate::fs::file::File, _buf: &[u8]) -> isize {
    -(crate::errno::constants::ENOSPC as isize)
}

pub(crate) static FULLDEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(zerodev_read)
    .write(fulldev_write)
    .poll(zerodev_poll)
    .lseek(memdev_lseek)
    .build();

/// xorshift* PRNG state for /dev/random + /dev/urandom nodes (the real
/// CRNG lives behind the getrandom(2) syscall; this node-side source
/// only needs to exist and never block).
static RNG_STATE: Spinlock<u64> = Spinlock::new(0x9e3779b97f4a7c15);

fn rng_fill(buf: &mut [u8]) {
    let mut state = RNG_STATE.lock_irqsave();
    if *state == 0 {
        // Seed from the cycle counter (differs per call site/CPU/time).
        let cycles = crate::arch::cpu::read_time();
        *state = cycles ^ 0xa0761d6478bd642f;
    }
    for b in buf.iter_mut() {
        let mut x = *state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        *state = x;
        *b = (x.wrapping_mul(0x2545F4914F6CDD1D)) as u8;
    }
}

fn randdev_read(_file: &crate::fs::file::File, buf: &mut [u8]) -> isize {
    rng_fill(buf);
    buf.len() as isize
}

fn randdev_poll(_file: &crate::fs::file::File, _events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    POLLIN | POLLRDNORM | POLLOUT | POLLWRNORM
}

pub(crate) static RANDDEV_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(randdev_read)
    .write(zerodev_write)
    .poll(randdev_poll)
    .splice(true, true)
    .build();

/// The entropy the random nodes credit their input pool with, in bits:
/// the figure of the reference once its pool is credited, which is the
/// state of a running system. RNDGETENTCNT and
/// /proc/sys/kernel/random/entropy_avail report the same number, and a
/// caller may compare them (LTP ioctl07).
pub const RANDOM_ENTROPY_BITS: u32 = 256;

const RNDGETENTCNT: u32 = 0x8004_5200; // _IOR('R', 0x00, int)
const RNDADDTOENTCNT: u32 = 0x4004_5201; // _IOW('R', 0x01, int)
const RNDADDENTROPY: u32 = 0x4008_5203; // _IOW('R', 0x03, int[2])
const RNDCLEARPOOL: u32 = 0x5204; // _IO('R', 0x04)
const RNDZAPENTCNT: u32 = 0x5205; // _IO('R', 0x05)
const RNDRESEEDCRNG: u32 = 0x5207; // _IO('R', 0x07)

/// The ioctls of the random nodes, by the File's ops identity. The
/// reference's `random_ioctl`: RNDGETENTCNT hands out the count; the
/// others ask for CAP_SYS_ADMIN; a request the nodes do not know is
/// EINVAL, not ENOTTY.
pub(crate) fn rand_file_ioctl(
    file: &crate::fs::File,
    request: u32,
    arg: usize,
) -> Option<i64> {
    let ops = file.get_ops()?;
    if !core::ptr::eq(ops as *const _, &RANDDEV_OPS as *const _) {
        return None;
    }
    Some(rand_ioctl(request, arg))
}

fn rand_ioctl(request: u32, arg: usize) -> i64 {
    use crate::errno::constants::{EFAULT, EINVAL, EPERM};
    let is_admin = || crate::security::capable(crate::security::CAP_SYS_ADMIN);
    match request {
        RNDGETENTCNT => {
            if crate::arch::uaccess_safe::UserPtr::new(arg).write(RANDOM_ENTROPY_BITS) {
                0
            } else {
                -(EFAULT as i64)
            }
        }
        RNDADDTOENTCNT => {
            if !is_admin() {
                return -(EPERM as i64);
            }
            match crate::arch::uaccess_safe::UserPtr::<i32>::new(arg).read() {
                None => -(EFAULT as i64),
                // The pool is credited in full: crediting more has no effect.
                Some(count) if count < 0 => -(EINVAL as i64),
                Some(_) => 0,
            }
        }
        RNDADDENTROPY => {
            if !is_admin() {
                return -(EPERM as i64);
            }
            let count = crate::arch::uaccess_safe::UserPtr::<i32>::new(arg).read();
            let length = crate::arch::uaccess_safe::UserPtr::<i32>::new(arg.wrapping_add(4)).read();
            let (Some(count), Some(len)) = (count, length) else {
                return -(EFAULT as i64);
            };
            if count < 0 {
                return -(EINVAL as i64);
            }
            // A length is taken as the reference takes a length of a read:
            // capped at MAX_RW_COUNT, a negative one included.
            let len = (len as isize as usize).min(crate::arch::uaccess::MAX_RW_COUNT);
            // The bytes are folded into the state the nodes read from, in
            // pieces, and every byte must be there.
            let mut done = 0usize;
            let mut piece = [0u8; 64];
            while done < len {
                let take = core::cmp::min(len - done, piece.len());
                let uncopied = crate::arch::uaccess_safe::UserSlice::new(
                    arg.wrapping_add(8 + done),
                    take,
                )
                .copy_in(&mut piece[..take]);
                if uncopied != 0 {
                    return -(EFAULT as i64);
                }
                rng_mix(&piece[..take]);
                done += take;
            }
            0
        }
        // No effect in the reference either.
        RNDCLEARPOOL | RNDZAPENTCNT => {
            if !is_admin() {
                return -(EPERM as i64);
            }
            0
        }
        // The generator of getrandom(2) has no pool to draw a new seed
        // from and is never unseeded: the request is accepted and changes
        // nothing.
        RNDRESEEDCRNG => {
            if !is_admin() {
                return -(EPERM as i64);
            }
            0
        }
        _ => -(EINVAL as i64),
    }
}

/// Fold bytes a caller credits the nodes with into their state.
fn rng_mix(bytes: &[u8]) {
    let mut state = RNG_STATE.lock_irqsave();
    for word in bytes.chunks(8) {
        let mut w = [0u8; 8];
        w[..word.len()].copy_from_slice(word);
        *state ^= u64::from_le_bytes(w).rotate_left((word.len() * 8) as u32);
    }
}

/// D-6 shape-test accessors: expose the private char-device tables to
/// the unit-test group `fileops-caps` without widening the runtime API.
/// /dev/kmsg is owned by printk.rs's record-ring implementation
/// (KMSG_OPS): blocking reads in the `prio,seq,timestamp_us,-;text`
/// record format, lseek positioning, poll that reports POLLIN only when
/// a record newer than the fd position exists, and a passthrough write.
/// The old EOF-read + POLLERR stub registered here FIRST, so
/// printk::init_kmsg_device's later registration always lost the
/// duplicate check and every kmsg consumer (hilogd's kmsg parser thread)
/// read-EOF-looped at 100% CPU on one of two vCPUs for the whole OH
/// boot. Registering the real ops here (and letting the later duplicate
/// registration in init_kmsg_device fail harmlessly) fixes both the spin
/// and gives userspace actual kernel-log ingestion.

/// virtio-blk major on this platform (matches sysfs /sys/class/block/vda).
pub const VIRTIO_BLK_MAJOR: u32 = 254;

/// Is a virtio-blk GenDisk present (MMIO or PCI)?
fn root_disk_present() -> bool {
    crate::drivers::virtio::get_pci_gen_disk().is_some()
        || crate::drivers::virtio::get_device().is_some()
}

/// Populate the devtmpfs node set that Ubuntu's early boot expects
/// (called from init() AFTER the block-device probes — main.rs probes
/// virtio-blk before devfs comes up).
///
/// Nodes:
/// - /dev/console, /dev/tty, /dev/ttyS0  (char 5:1 / 5:0 / 4:64)
/// - /dev/zero, /dev/full, /dev/random, /dev/urandom (mem major 1)
/// - /dev/vda (block 254:0) when a virtio-blk disk was probed — THE
///   node the root= boot argument and systemd's root-device wait
///   resolve. Whole-disk only: no partition table is scanned, so
///   /dev/vdaN sub-devices do not appear.
///
/// Network interfaces correctly have NO /dev node (socket-only).
fn devtmpfs_populate() {
    use crate::fs::dev_t::{DevNo, MEM_MAJOR, TTYAUX_MAJOR, TTY_MAJOR};

    // --- terminal devices ---
    // Linux dev_t layout: /dev/tty0../dev/ttyN are (4, 0..N) — tty0 is
    // the VT master view of the ACTIVE console, tty1.. are the VTs the
    // gdm/Xorg/logind switch protocol drives (fs/vt.rs). /dev/tty (5,0)
    // and /dev/console (5,1) ride TTYAUX_MAJOR like devtmpfs; ttyS0 is
    // the UART serial console (4, 64).
    let _ = registry::register_char_device(DevNo::new(TTYAUX_MAJOR, 1), &CONDEV_OPS); // console
    let _ = registry::register_char_device(DevNo::new(TTYAUX_MAJOR, 0), &CONDEV_OPS); // tty
    let _ = registry::register_char_device(DevNo::new(TTY_MAJOR, 64), &CONDEV_OPS); // ttyS0
    for minor in 0..=crate::fs::vt::NR_VT {
        let _ = registry::register_char_device(
            DevNo::new(TTY_MAJOR, minor),
            &crate::fs::vt::VTDEV_OPS,
        );
    }

    // --- mem devices ---
    let _ = registry::register_char_device(crate::fs::dev_t::DEV_ZERO, &ZERODEV_OPS);
    let _ = registry::register_char_device(DevNo::new(MEM_MAJOR, 7), &FULLDEV_OPS);
    let _ = registry::register_char_device(crate::fs::dev_t::DEV_RANDOM, &RANDDEV_OPS);
    let _ = registry::register_char_device(crate::fs::dev_t::DEV_URANDOM, &RANDDEV_OPS);
    let _ = registry::register_char_device(crate::fs::dev_t::DEV_KMSG, &crate::printk::KMSG_OPS);

    // --- OpenHarmony Phase 2 device nodes (port plan §6 items 2/3):
    // /dev/ashmem and /dev/access_token_id. Registered here (NOT via
    // mknod — the children guard below is held across this function, and
    // mknod would self-deadlock on it); the nodes join the same
    // char_nodes batch insert below.
    let _ = registry::register_char_device(
        crate::drivers::ashmem::DEV_ASHMEM,
        &crate::drivers::ashmem::ASHMEM_OPS,
    );
    let _ = registry::register_char_device(
        crate::drivers::access_tokenid::DEV_ACCESS_TOKENID,
        &crate::drivers::access_tokenid::TOKENID_OPS,
    );
    // /dev/watchdog (misc 10:130): OH watchdog_service (init_watchdog.c)
    // stats/opens it at boot; without the node the service waits 10s and
    // dies (b151 pid 306). Non-firing softdog — see drivers/watchdog.rs.
    let _ = registry::register_char_device(
        crate::drivers::watchdog::DEV_WATCHDOG,
        &crate::drivers::watchdog::WATCHDOG_OPS,
    );

    let mut root = DEVFS_ROOT.lock_irqsave();
    let root_entry = match root.as_ref() {
        Some(r) => r.clone(),
        None => return,
    };
    drop(root);

    let mut children = root_entry.children.lock_irqsave();
    // S_IFCHR = 0o020000.
    let char_nodes: &[(&str, DevNo, u32)] = &[
        ("console", DevNo::new(TTYAUX_MAJOR, 1), 0o600),
        ("tty", DevNo::new(TTYAUX_MAJOR, 0), 0o666),
        ("ttyS0", DevNo::new(TTY_MAJOR, 64), 0o600),
        ("zero", crate::fs::dev_t::DEV_ZERO, 0o666),
        ("full", DevNo::new(MEM_MAJOR, 7), 0o666),
        ("random", crate::fs::dev_t::DEV_RANDOM, 0o666),
        ("urandom", crate::fs::dev_t::DEV_URANDOM, 0o666),
        ("kmsg", crate::fs::dev_t::DEV_KMSG, 0o600),
        ("ashmem", crate::drivers::ashmem::DEV_ASHMEM, 0o666),
        ("watchdog", crate::drivers::watchdog::DEV_WATCHDOG, 0o666),
        // NOTE: no "access_token_id" here — the node is registered below
        // with the ipc access-token registry (single store). This batch
        // inserts AFTER that registration, so a duplicate entry here
        // shadowed the registry with the old drivers/access_tokenid
        // per-task skeleton: init's SET_TOKENID writes landed in a store
        // BINDER_GET_SENDER_INFO never reads (senders decoded as
        // TOKEN_SHELL, samgr denied every AddSystemAbility — b98-b120;
        // see docs/development/oh-linux-vs-rux-boot.md on
        // feature/oh-linux-ref).
    ];
    // VT console nodes /dev/tty0../dev/ttyN (4, 0..N): tty1 is
    // GDM_INITIAL_VT — gdm-session-worker opens it for VT_OPENQRY and
    // the returned VT for the session/Xorg display.
    //
    // /dev/tty0 (the master view) is REQUIRED by gdm-session-worker's
    // jump_to_vt (gdm 42 daemon/gdm-session-worker.c): it opens
    // "/dev/tty0" and, without checking the fd, passes it to
    // VT_GETMODE in fix_terminal_vt_mode — a missing node leaves fd -1,
    // the ioctl fails EBADF, and fix_terminal_vt_mode g_error()s out
    // ("couldn't set up terminal, aborting..."), whose fatal path runs
    // G_BREAKPOINT() — raise(SIGTRAP) on riscv64 GLib — killing the
    // worker before the greeter execs (gdmr27/gdmr29: TKSIG5 ->
    // EXITGRP code=-5). logind's VT-controller startup that this node
    // also gates is disabled via the missing
    // /sys/class/tty/tty0/active attribute instead (see sysfs).
    for minor in 0..=crate::fs::vt::NR_VT {
        let name = alloc::format!("tty{}", minor);
        children.insert(
            name.clone(),
            Arc::new(DevfsEntry::new_char_device_with_mode(
                &name,
            DevNo::new(TTY_MAJOR, minor),
            // 0o666, NOT Linux's 0620 root:tty: gdm's greeter runs Xorg
            // as uid 120 (gdm-x-session), and without systemd-logind's
            // uaccess/TakeControl path (disabled in our console-skip
            // shape — see the sysfs tty0 comment) uid 120 cannot open
            // the console O_RDWR and Xorg's xf86OpenConsole FatalErrors
            // ("Cannot open /dev/tty0: Permission denied" -> AbortServer
            // -> abort(), the gdmr32 TKSIG6). Single-user VM console;
            // revisit if/when logind device ACLs come up.
            0o666,
            )),
        );
    }
    // Loop family: /dev/loop-control (misc) + /dev/loop0..7 (BLOCK
    // majors) — LTP tst_acquire_device and losetup need both (the loop
    // driver's ioctls are dispatched on the devfs entry identity).
    children.insert(
        String::from("loop-control"),
        Arc::new(DevfsEntry::new_char_device_with_mode(
            "loop-control",
            crate::fs::dev_t::DevNo::new(crate::fs::dev_t::MISC_MAJOR, crate::drivers::loop_dev::LOOP_CONTROL_MINOR),
            0o666,
        )),
    );
    for i in 0..crate::drivers::loop_dev::N_LOOPS {
        let name = alloc::format!("loop{}", i);
        children.insert(
            name.clone(),
            Arc::new(DevfsEntry::new_block_device(
                &name,
                crate::fs::dev_t::DevNo::new(crate::fs::dev_t::LOOP_MAJOR, i as u32),
                0o660,
            )),
        );
    }
    crate::drivers::loop_dev::init_loops();

    // binder IPC devices (OpenHarmony port): /dev/binder, /dev/hwbinder
    // and /dev/vndbinder each carry their own context (own context-manager
    // node); misc char nodes with per-open process contexts; ioctls/mmap
    // dispatch on the BINDER_OPS file identity (evdev/loop pattern).
    let _ = registry::register_char_device(crate::ipc::binder::DEV_BINDER, &crate::ipc::binder::BINDER_OPS);
    let _ = registry::register_char_device(crate::ipc::binder::DEV_HWBINDER, &crate::ipc::binder::BINDER_OPS);
    let _ = registry::register_char_device(crate::ipc::binder::DEV_VNDBINDER, &crate::ipc::binder::BINDER_OPS);
    for (name, devno) in [
        ("binder", crate::ipc::binder::DEV_BINDER),
        ("hwbinder", crate::ipc::binder::DEV_HWBINDER),
        ("vndbinder", crate::ipc::binder::DEV_VNDBINDER),
    ] {
        children.insert(
            String::from(name),
            Arc::new(DevfsEntry::new_char_device_with_mode(
                name,
                devno,
                0o020000 | 0o666,
            )),
        );
    }

    // /dev/access_token_id (OH access-token registry): init's service
    // children store their native token id here (SET_TOKENID between fork
    // and exec) and libbinder reads it back on every binder open; the
    // binder driver consults it for BINDER_GET_SENDER_INFO. Mode 0666:
    // the SET path permission-checks uid internally (root/3020).
    let _ = registry::register_char_device(
        crate::ipc::access_token::DEV_ACCESS_TOKEN,
        &crate::ipc::access_token::ACCESS_TOKEN_OPS,
    );
    children.insert(
        String::from("access_token_id"),
        Arc::new(DevfsEntry::new_char_device_with_mode(
            "access_token_id",
            crate::ipc::access_token::DEV_ACCESS_TOKEN,
            0o020000 | 0o666,
        )),
    );

    // HDF io-service devices: /dev/hdf/hdf_kevent and
    // /dev/hdf/hdf_usb_pnp_notify_service, the two services the product's
    // device list declares for the kernel. The reference's devices of the
    // "hdf" class get their nodes under /dev/hdf (the class's devnode
    // callback); the device manager and every device host bind the first,
    // usb_host binds the second (drivers/hdf_service.rs).
    {
        use crate::drivers::hdf_service::{DEV_HDF_KEVENT, DEV_HDF_USB_PNP_NOTIFY, HDF_OPS};
        let hdf_dir = Arc::new(DevfsEntry::new_dir("hdf"));
        for (name, devno) in [
            ("hdf_kevent", DEV_HDF_KEVENT),
            ("hdf_usb_pnp_notify_service", DEV_HDF_USB_PNP_NOTIFY),
        ] {
            let _ = registry::register_char_device(devno, &HDF_OPS);
            hdf_dir.children.lock_irqsave().insert(
                String::from(name),
                Arc::new(DevfsEntry::new_char_device_with_mode(name, devno, 0o020000 | 0o660)),
            );
        }
        children.insert(String::from("hdf"), hdf_dir);
    }

    for (name, devno, mode) in char_nodes.iter() {
        children.insert(
            String::from(*name),
            Arc::new(DevfsEntry::new_char_device_with_mode(
                name,
                *devno,
                0o020000 | mode,
            )),
        );
    }

    // --- block devices (whole disks) ---
    // Every PCI virtio-blk disk found by the boot probe gets its node:
    // vda, vdb, ... (OH boots six disks; the node is what root= and
    // userspace `mount /dev/vdX` resolve). MMIO boot disk = vda.
    if root_disk_present() {
        let pci_disks = crate::drivers::virtio::pci_blk_disk_count();
        for slot in 0..pci_disks {
            let letter = b'a' + slot as u8;
            let name = alloc::format!("vd{}", letter as char);
            children.insert(
                name.clone(),
                Arc::new(DevfsEntry::new_block_device(
                    &name,
                    DevNo::new(VIRTIO_BLK_MAJOR, (slot as u32) * 16),
                    0o060000 | 0o660, // S_IFBLK | brw-rw----
                )),
            );
        }
    }
    drop(children);
}

// ============================================================================
// devtmpfs dynamic device node API (U2)
// ============================================================================

/// Userspace-driven mknod (sys_mknodat): create the node AND evict any
/// stale dentry so the next lookup sees it (same discipline as
/// devtmpfs_register_device, for the mdev path).
pub fn mknod_user(path: &str, devno: DevNo, mode: u32) -> Result<(), ()> {
    mknod(path, devno, mode)?;
    evict_dev_dentry(path);
    Ok(())
}

/// Evict a cached dentry (negative OR positive) under /dev so freshly
/// created/removed nodes are visible — mirrors the pty layer's
/// evict_pts_dentry discipline. Accepts a devfs-relative path ("sda" or
/// "pts/3").
///
/// Walks the dentry tree shallowly instead of a nested path_lookup(): this
/// can run deep inside other syscall paths, and nested full lookups
/// multiply debug-build stack frames past the kernel-stack bottom into the
/// adjacent heap page (TICK-CANARY r18-3 diagnosis in sched.rs).
fn evict_dev_dentry(rel_path: &str) {
    // Split into parent components and the leaf name (devfs-relative).
    let mut components: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
    let name = match components.pop() {
        Some(n) => n,
        None => return, // empty path — nothing to evict
    };
    // Shallow walk: root → dev (mount point → devfs root) → parents...
    let mut walk: Vec<&str> = alloc::vec!["dev"];
    walk.extend_from_slice(&components);
    if let Some(parent_dentry) = crate::fs::vfs::shallow_dentry_walk(&walk) {
        parent_dentry.remove_child(name);
    }
}

/// Register a device node dynamically (devtmpfs discipline): create the
/// /dev/<path> node and broadcast an "add" uevent for udev.
///
/// - `path`: devfs-relative path ("sda", "pts/3", "net/tun")
/// - `is_block`: block vs character device
///
/// Network devices do NOT get /dev nodes — callers must not use this
/// for netdevs (class/net lives in sysfs only).
pub fn devtmpfs_register_device(path: &str, devno: DevNo, is_block: bool) -> Result<(), ()> {
    let mode = if is_block {
        0o060000 | 0o660
    } else {
        0o020000 | 0o666
    };
    mknod(path, devno, mode)?;
    evict_dev_dentry(path);

    // uevent: DEVPATH relative to /sys (block devices live in
    // /sys/class/block/<name>). DEVNAME is the node path relative to /dev
    // (Linux dev_uevent parity — udev/mdev create the node from it).
    let name = path.rsplit('/').next().unwrap_or(path);
    let subsystem = if is_block { "block" } else { "tty" };
    let maj = format!("{}", devno.major);
    let min = format!("{}", devno.minor);
    let extra: [(&str, &str); 3] = [
        ("MAJOR", maj.as_str()),
        ("MINOR", min.as_str()),
        ("DEVNAME", path),
    ];
    let devpath = if is_block {
        format!("/class/block/{}", name)
    } else {
        format!("/class/tty/{}", name)
    };
    crate::fs::sysfs::uevent_send_full(&devpath, "add", subsystem, &extra);
    Ok(())
}

/// Unregister a dynamic device node: remove /dev/<path> and broadcast a
/// "remove" uevent.
pub fn devtmpfs_unregister_device(path: &str, devno: DevNo, is_block: bool) -> Result<(), ()> {
    remove_node(path)?;
    evict_dev_dentry(path);

    let name = path.rsplit('/').next().unwrap_or(path);
    let subsystem = if is_block { "block" } else { "tty" };
    let maj = format!("{}", devno.major);
    let min = format!("{}", devno.minor);
    let extra: [(&str, &str); 3] = [
        ("MAJOR", maj.as_str()),
        ("MINOR", min.as_str()),
        ("DEVNAME", path),
    ];
    let devpath = if is_block {
        format!("/class/block/{}", name)
    } else {
        format!("/class/tty/{}", name)
    };
    crate::fs::sysfs::uevent_send_full(&devpath, "remove", subsystem, &extra);
    Ok(())
}

pub fn init() {
    // Register /dev/null before creating the tree
    let _ = registry::register_char_device(crate::fs::dev_t::DEV_NULL, &NULLDEV_OPS);

    let mut root = DEVFS_ROOT.lock_irqsave();

    // Create root directory
    let root_entry = Arc::new(DevfsEntry::new_dir("dev"));

    // /dev/null node
    let null_entry = Arc::new(DevfsEntry::new_char_device_with_mode(
        "null",
        crate::fs::dev_t::DEV_NULL,
        0o666 | 0o020000, // S_IFCHR | rw-rw-rw-
    ));
    root_entry
        .children
        .lock_irqsave()
        .insert(String::from("null"), null_entry);

    // sc136 (Session Q): OH's code-protection devices, absent stubs.
    // Every forked app child opens /dev/dec then /dev/xpm (O_RDWR|
    // O_CLOEXEC) during engine init right before the dlopen cascade —
    // on real OH these are the XPM ("executable protection manager",
    // code-signature verification) misc devices. Their ENOENT is the
    // first engine-init failure in the parked children's tails, while
    // the WORKING appspawn children are native services that never
    // load the ark engine — so the missing driver is a live suspect
    // for why app children abort before their first pthread_create.
    // Null-semantics stub nodes (write swallowed, read EOF) decide
    // causality the same way the sc134 empty-DSO test did for the
    // enhance-lib: if children park identically with the nodes
    // present, XPM is exonerated; if they proceed, the driver needs a
    // real implementation. Read EOF / write swallowed, never ready (see
    // STUBDEV_OPS).
    for (name, minor) in [("xpm", 240u32), ("dec", 241u32)] {
        let dev = crate::fs::dev_t::DevNo::new(crate::fs::dev_t::MISC_MAJOR, minor);
        let _ = registry::register_char_device(dev, &STUBDEV_OPS);
        let entry = Arc::new(DevfsEntry::new_char_device_with_mode(
            name,
            dev,
            0o666 | 0o020000, // S_IFCHR | rw-rw-rw-
        ));
        root_entry
            .children
            .lock_irqsave()
            .insert(String::from(name), entry);
    }

    // (launcher-errno lane) The standard misc devices OH init chmods at
    // boot: /dev/fuse (misc 10:229, chmod target 0660), /dev/tun
    // (misc 10:200), /dev/bbox (OH blackbox event driver) and
    // /dev/sched_rtg_ctrl (OH scheduler RTG control, MISC_DYNAMIC on
    // the reference). On the reference all four exist (ueventd creates
    // them from the drivers' uevents; init's chmod/chown succeeds),
    // ours was ENOENT — an ours-only error-row family. Null-semantics
    // stubs (write swallowed, read EOF, never poll-ready; see
    // STUBDEV_OPS): the full semantics need the drivers. hiview's event
    // server does poll /dev/bbox for data (it reads only what poll
    // reports), so "never ready" is what keeps it parked.
    for (name, minor) in [
        ("fuse", 229u32),
        ("tun", 200u32),
        ("bbox", 242u32),
        ("sched_rtg_ctrl", 243u32),
    ] {
        let dev = crate::fs::dev_t::DevNo::new(crate::fs::dev_t::MISC_MAJOR, minor);
        let _ = registry::register_char_device(dev, &STUBDEV_OPS);
        let entry = Arc::new(DevfsEntry::new_char_device_with_mode(
            name,
            dev,
            0o666 | 0o020000, // S_IFCHR | rw-rw-rw-
        ));
        root_entry
            .children
            .lock_irqsave()
            .insert(String::from(name), entry);
    }

    // /dev/ptmx: every open allocates a new pty pair (fs/pty.rs ptmx_open).
    let ptmx_entry = Arc::new(DevfsEntry::new_char_device_with_mode(
        "ptmx",
        crate::fs::pty::DEV_PTMX,
        0o666 | 0o020000, // S_IFCHR | rw-rw-rw-
    ));
    root_entry
        .children
        .lock_irqsave()
        .insert(String::from("ptmx"), ptmx_entry);

    // /dev/pts: pty slave nodes appear at /dev/pts/N on posix_openpt and
    // are removed when the pair's last fd closes.
    let pts_dir = Arc::new(DevfsEntry::new_dir("pts"));
    root_entry
        .children
        .lock_irqsave()
        .insert(String::from("pts"), pts_dir);

    // Register the ptmx device ops (slave ops are registered per-pair).
    crate::fs::pty::devfs_register();

    // /dev/shm: kernel-created directory inside devtmpfs — the
    // reference's devtmpfs carries it, and the boot-time tmpfs mount
    // (main.rs, P0-6) lands here. systemd 255's credentials child
    // (sd-mkdcreds) also overmounts /dev/shm as its private workspace
    // inside per-service mount namespaces: without the directory every
    // credential-store mount fails ENOENT, services die
    // 243/CREDENTIALS, and serial-getty loops (ub2404 login chain).
    let shm_dir = Arc::new(DevfsEntry::new_dir("shm"));
    root_entry
        .children
        .lock_irqsave()
        .insert(String::from("shm"), shm_dir);

    // /dev/hugepages: kernel-created directory inside devtmpfs. On the
    // reference, systemd's dev-hugepages.mount (hugetlbfs) owns this
    // mountpoint and every namespace setup bind-mounts it into private
    // mounts; without the node those bindmounts fail ENOENT
    // ("bindmount '/dev/hugepages' -> ... -2", ub2404 namespace
    // bring-up). A plain directory is the devtmpfs parity shape.
    let hugepages_dir = Arc::new(DevfsEntry::new_dir("hugepages"));
    root_entry
        .children
        .lock_irqsave()
        .insert(String::from("hugepages"), hugepages_dir);

    // Create /dev/input directory
    let input_dir = Arc::new(DevfsEntry::new_dir("input"));

    // Add input to root directory
    root_entry.children.lock_irqsave().insert(String::from("input"), input_dir);

    *root = Some(root_entry);
    drop(root);

    // U2 devtmpfs dynamic population: terminal/mem/random nodes and the
    // /dev/vda root-disk node (block devices are probed before devfs
    // comes up in the main.rs boot sequence).
    devtmpfs_populate();
}

/// Create device node
///
/// # Arguments
/// - path: Device path (e.g., "/input/event0")
/// - devno: Device number
/// - mode: File mode (S_IFCHR, etc.)
///
/// # Returns
/// Ok(()) on success, Err(()) on failure
pub fn mknod(path: &str, devno: DevNo, mode: u32) -> Result<(), ()> {
    // Remove leading /
    let path = path.strip_prefix('/').unwrap_or(path);

    if path.is_empty() {
        return Err(());
    }

    // Collect path components into stack array (avoid Vec allocation)
    const MAX_COMPONENTS: usize = 16;
    let mut components: [&str; MAX_COMPONENTS] = [""; MAX_COMPONENTS];
    let mut ncomponents: usize = 0;
    for part in path.split('/').filter(|s| !s.is_empty()) {
        if ncomponents >= MAX_COMPONENTS {
            return Err(());
        }
        components[ncomponents] = part;
        ncomponents += 1;
    }
    if ncomponents == 0 {
        return Err(());
    }

    let root = DEVFS_ROOT.lock_irqsave();
    let root = match root.as_ref() {
        Some(r) => r,
        None => return Err(()),
    };

    // Traverse to parent of last component
    let mut current = root.clone();
    let parent_count = ncomponents - 1;  // ncomponents >= 1 guaranteed above
    for i in 0..parent_count {
        let component = components[i];
        let children = current.children.lock_irqsave();
        match children.get(component) {
            Some(child) => {
                let child = child.clone();
                drop(children);
                current = child;
            }
            None => return Err(()),
        }
    }

    // Create device node. P1 mknod: the full S_IFMT field selects the entry
    // kind (char devices open through the CharDev registry; block nodes are
    // stat-able but have no driver registry yet).
    //
    // NOTE: compare the WHOLE S_IFMT (0o170000), never a bare bit test —
    // S_IFCHR (0o20000) shares its top bit with S_IFBLK (0o60000), so the
    // old `mode & 0o060000 != 0` classified every char node (e.g. dynamic
    // /dev/pts/N) as a BLOCK device. devfs_iget then built the inode with
    // S_IFBLK, devfs_get_file_ops returned None for it, and open() failed
    // with ENXIO ("No such device or address") despite the CharDev registry
    // having the ops.
    let device_name = components[ncomponents - 1];
    let is_block = mode & 0o170000 == 0o060000; // S_IFMT == S_IFBLK
    let entry = if is_block {
        Arc::new(DevfsEntry::new_block_device(device_name, devno, mode))
    } else {
        Arc::new(DevfsEntry::new_char_device_with_mode(device_name, devno, mode))
    };
    current.children.lock_irqsave().insert(String::from(device_name), entry);

    Ok(())
}

/// Remove a device node (dynamic entries, e.g. /dev/pts/N when a pty pair
/// is destroyed). Traversal rules match mknod(); removing a directory or a
/// missing node fails.
pub fn remove_node(path: &str) -> Result<(), ()> {
    // Remove leading /
    let path = path.strip_prefix('/').unwrap_or(path);

    if path.is_empty() {
        return Err(());
    }

    let root = DEVFS_ROOT.lock_irqsave();
    let root = match root.as_ref() {
        Some(r) => r,
        None => return Err(()),
    };

    // Collect path components into stack array (avoid Vec allocation)
    const MAX_COMPONENTS: usize = 16;
    let mut components: [&str; MAX_COMPONENTS] = [""; MAX_COMPONENTS];
    let mut ncomponents: usize = 0;
    for part in path.split('/').filter(|s| !s.is_empty()) {
        if ncomponents >= MAX_COMPONENTS {
            return Err(());
        }
        components[ncomponents] = part;
        ncomponents += 1;
    }
    if ncomponents == 0 {
        return Err(());
    }

    // Traverse to parent of last component
    let mut current = root.clone();
    let parent_count = ncomponents - 1;
    for i in 0..parent_count {
        let component = components[i];
        let children = current.children.lock_irqsave();
        match children.get(component) {
            Some(child) => {
                let child = child.clone();
                drop(children);
                current = child;
            }
            None => return Err(()),
        }
    }

    let node_name = components[ncomponents - 1];
    let removed = current.children.lock_irqsave().remove(node_name);
    match removed {
        Some(entry) => {
            if entry.is_dir() {
                // Re-insert directories: only leaf device nodes may be removed.
                current
                    .children
                    .lock_irqsave()
                    .insert(String::from(node_name), entry);
                return Err(());
            }
            Ok(())
        }
        None => Err(()),
    }
}

/// Create directory
pub fn mkdir(path: &str) -> Result<(), ()> {
    // Remove leading /
    let path = path.strip_prefix('/').unwrap_or(path);

    if path.is_empty() {
        return Err(());
    }

    let root = DEVFS_ROOT.lock_irqsave();
    let root = match root.as_ref() {
        Some(r) => r,
        None => return Err(()),
    };

    // Parse path
    let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let ncomponents = components.len();
    if ncomponents == 0 {
        return Err(());
    }

    // Traverse to parent of last component
    let mut current = root.clone();
    let parent_count = ncomponents - 1;  // ncomponents >= 1 guaranteed above
    for i in 0..parent_count {
        let component = components[i];
        let children = current.children.lock_irqsave();
        match children.get(component) {
            Some(child) => {
                let child = child.clone();
                drop(children);
                current = child;
            }
            None => return Err(()),
        }
    }

    // Create directory
    let dir_name = components.last().unwrap();
    let entry = Arc::new(DevfsEntry::new_dir(dir_name));

    current.children.lock_irqsave().insert(String::from(*dir_name), entry);

    Ok(())
}

/// Lookup path
///
/// # Returns
/// Returns (entry, is_char_device, devno) if found
pub fn lookup(path: &str) -> Option<(Arc<DevfsEntry>, bool, DevNo)> {
    // Remove leading /
    let path = path.strip_prefix('/').unwrap_or(path);

    // Empty path or "." means root directory
    if path.is_empty() || path == "." {
        // Return root directory
        let root = DEVFS_ROOT.lock_irqsave();
        let root = root.as_ref()?;
        return Some((root.clone(), false, DevNo::default()));
    }

    let root = DEVFS_ROOT.lock_irqsave();
    let root = root.as_ref()?;

    // Parse path, filter out "." and ".."
    let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && *s != "." && *s != "..").collect();

    // If filtered result is empty, return root directory
    if components.is_empty() {
        return Some((root.clone(), false, DevNo::default()));
    }

    // Traverse path
    let mut current = root.clone();
    for component in &components {
        let children = current.children.lock_irqsave();
        match children.get(*component) {
            Some(child) => {
                let child = child.clone();
                drop(children);
                current = child;
            }
            None => return None,
        }
    }

    Some((
        current.clone(),
        current.is_char_device(),
        current.devno,
    ))
}

/// Check if devfs is initialized
pub fn is_mounted() -> bool {
    DEVFS_ROOT.lock_irqsave().is_some()
}

/// Get the devfs root entry (for dentry tree mount).
pub fn get_root_entry() -> Option<Arc<DevfsEntry>> {
    DEVFS_ROOT.lock_irqsave().clone()
}

/// Directory entry info (name, is_dir, ino)
pub type DevfsDirEntry = (String, bool, u64);

/// List directory contents
///
/// # Arguments
/// - path: devfs internal path (e.g., "" for root directory, "input" for /dev/input)
///
/// # Returns
/// Returns directory entry list on success, None on failure
pub fn list_dir(path: &str) -> Option<Vec<DevfsDirEntry>> {
    let root = DEVFS_ROOT.lock_irqsave();
    let root = root.as_ref()?;

    // Empty path or "." means root directory
    if path.is_empty() || path == "/" || path == "." {
        let children = root.children.lock_irqsave();
        let mut entries = Vec::new();
        for (name, entry) in children.iter() {
            entries.push((name.clone(), entry.is_dir(), devfs_ino_hash(name)));
        }
        return Some(entries);
    }

    // Parse path, filter out "." and ".."
    let components: Vec<&str> = path.split('/').filter(|s| !s.is_empty() && *s != "." && *s != "..").collect();

    // Traverse to target directory
    let mut current = root.clone();
    for component in &components {
        let children = current.children.lock_irqsave();
        match children.get(*component) {
            Some(child) => {
                let child = child.clone();
                drop(children);
                current = child;
            }
            None => return None,
        }
    }

    // Check if directory
    if !current.is_dir() {
        return None;
    }

    // List children
    let children = current.children.lock_irqsave();
    let mut entries = Vec::new();
    for (name, entry) in children.iter() {
        entries.push((name.clone(), entry.is_dir(), devfs_ino_hash(name)));
    }
    Some(entries)
}

/// Get device path (check if under /dev)
///
/// If path starts with /dev, returns devfs path (with /dev prefix removed)
pub fn parse_dev_path(path: &str) -> Option<&str> {
    if path == "/dev" {
        return Some("");
    }
    if path.starts_with("/dev/") {
        return Some(&path[5..]);
    }
    None
}

// ============================================================================
// DevFS Inode Operations (for VFS dentry tree integration)
// ============================================================================

use crate::fs::inode::{Inode, InodeMode, Ino, INodeOps};
use crate::errno;

/// Devfs lookup: given a parent directory inode and a child name, return child's ino.
/// We use a simple hash of the name as the inode number since devfs has no real inodes.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_lookup(dir: &Inode, name: &[u8]) -> Result<Ino, errno::Errno> {
    let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(dir).ok_or(errno::Errno::NotADirectory)?;

    if !entry.is_dir() {
        return Err(errno::Errno::NotADirectory);
    }

    let name_str = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

    let children = entry.children.lock_irqsave();
    if let Some(child) = children.get(name_str) {
        // Use a simple hash as inode number
        Ok(devfs_ino_hash(name_str))
    } else {
        Err(errno::Errno::NoSuchFileOrDirectory)
    }
}

/// Devfs iget: instantiate a VFS Inode from (parent_inode, name, child_ino).
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_iget(parent: &Inode, name: &[u8], _ino: Ino) -> Result<alloc::sync::Arc<Inode>, errno::Errno> {
    let parent_entry = crate::fs::edges::privdata_ref::<DevfsEntry>(parent).ok_or(errno::Errno::NotADirectory.as_neg_i32())?;

    let name_str = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

    let children = parent_entry.children.lock_irqsave();
    let child = children.get(name_str)
        .ok_or(errno::Errno::NoSuchFileOrDirectory.as_neg_i32())?;
    let child = child.clone();
    drop(children);

    let mode = if child.is_dir() {
        InodeMode::new(InodeMode::S_IFDIR | child.mode.load(Ordering::Acquire))
    } else if child.is_symlink() {
        // Linux symlink nodes report 0777; size is the target length
        // (stat/readlink contract).
        InodeMode::new(InodeMode::S_IFLNK | child.mode.load(Ordering::Acquire))
    } else if child.is_regular_file() {
        InodeMode::new(InodeMode::S_IFREG | child.mode.load(Ordering::Acquire))
    } else if child.is_char_device() {
        InodeMode::new(InodeMode::S_IFCHR | child.mode.load(Ordering::Acquire))
    } else if child.is_block_device() {
        InodeMode::new(InodeMode::S_IFBLK | child.mode.load(Ordering::Acquire))
    } else {
        InodeMode::new(InodeMode::S_IFBLK | child.mode.load(Ordering::Acquire))
    };

    let ino = devfs_ino_hash(name_str);
    let mut inode = Inode::new(ino, mode);
    inode.uid.store(child.uid.load(Ordering::Acquire), Ordering::Relaxed);
    inode.gid.store(child.gid.load(Ordering::Acquire), Ordering::Relaxed);
    // Record the device number (userspace dev_t encoding, same as
    // getattr's st_rdev): mmap(2) identifies /dev/zero through it to
    // apply the anonymous map_zero semantics.
    inode.rdev = child.devno.to_user_dev();
    inode.fs_id = crate::fs::inode::FS_ID_DEVFS;  // icache isolation (VFS-H8)
    inode.ops = Some(&DEVFS_INODE_OPS);
    // Clone the Arc and convert to raw pointer to keep the DevfsEntry alive
    // independently of the BTreeMap entry. The refcount is incremented by
    // clone() and preserved by into_raw() (which doesn't decrement).
    if child.is_regular_file() {
        // Seed from the ENTRY-AUTHORITATIVE size (not data.len() at this
        // instant — the same value, but the discipline is one store):
        // every lookup builds a fresh Inode whose size field is a
        // snapshot; later size changes through another fd's inode update
        // entry.size, which devfs_reg_current_size serves to cross-open
        // readers (the mmap EOF gate).
        inode.set_size(child.size.load(Ordering::Acquire));
    }
    let child_arc = Arc::clone(&child);
    inode.private_data = Some(Arc::into_raw(child_arc) as *mut u8);
    Ok(alloc::sync::Arc::new(inode))
}

/// Devfs getattr: fill stat for a devfs entry.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_getattr(inode: &Inode, stat: &mut crate::fs::Stat) -> i32 {
    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
        };

    stat.st_dev = 0;
    stat.st_ino = inode.ino;
    stat.st_nlink = 1;
    stat.st_uid = entry.uid.load(Ordering::Acquire);
    stat.st_gid = entry.gid.load(Ordering::Acquire);
    // Userspace dev_t encoding (glibc major()/minor() decode this — see
    // DevNo::to_user_dev; the old kernel-internal encoding made every
    // userspace stat report major 0).
    stat.st_rdev = entry.devno.to_user_dev();
    let fsize = if entry.is_regular_file() {
        // review-s2b: the ENTRY-AUTHORITATIVE size, not data.len() — while
        // a MAP_SHARED backing is active, entry.data is deliberately stale
        // (the shared pages are the canonical store; see shared_entry_of)
        // and a shrink-ftruncate under an active mapping leaves data at the
        // old length too. stat(2) must report the same size the mmap EOF
        // gate and devfs_reg_current_size serve.
        entry.size.load(Ordering::Acquire) as i64
    } else if entry.is_symlink() {
        // stat on a symlink reports the TARGET length (stat(2)); the
        // target bytes live in `data` (see new_symlink).
        entry.data.lock().len() as i64
    } else {
        0
    };
    stat.st_size = fsize;
    stat.st_blocks = ((fsize as i64) + 511) / 512;
    stat.st_blksize = 4096;
    // File type from the (immutable) entry kind, permission bits from the
    // entry — the authoritative store, so a chmod is visible in stat even
    // while a stale cached inode still carries the old mode word.
    stat.st_mode = (inode.mode.bits() & InodeMode::S_IFMT) | entry.mode.load(Ordering::Acquire);
    stat.st_atime = 0;
    stat.st_atime_nsec = 0;
    stat.st_mtime = 0;
    stat.st_mtime_nsec = 0;
    stat.st_ctime = 0;
    stat.st_ctime_nsec = 0;
    0
}

/// Simple hash for devfs inode numbers (devfs has no real on-disk inodes).
fn devfs_ino_hash(name: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in name.bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    // Fold in length to reduce collisions for strings with shared suffixes.
    hash ^= name.len() as u64;
    // Ensure non-zero
    if hash == 0 { 1 } else { hash }
}

/// DevFS open hook: allocate per-open device state.
/// - /dev/ptmx → allocate a NEW pty pair for this open file description
/// - /dev/pts/N → attach to the live pair N
/// - everything else → no-op (0)
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
/// Loop-family file ops: everything routes through the devno stashed on
/// the open file (open) and the loop ioctl dispatcher (sys_ioctl).
pub static LOOP_FILE_OPS: crate::fs::file::FileOps = crate::fs::file::FileOps::builder()
    .read(crate::drivers::loop_dev::loop_file_read)
    .write(crate::drivers::loop_dev::loop_file_write)
    .lseek(crate::drivers::loop_dev::loop_file_lseek)
    .splice(true, true)
    .build();

// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_open(inode: &Inode, file: &crate::fs::File) -> i32 {
    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return 0,
        };

    if crate::drivers::loop_dev::is_loop_devno(entry.devno) {
        // Stash the loop devno for the ioctl dispatcher (evdev pattern).
        let b = alloc::boxed::Box::new(entry.devno);
        file.set_private_data(alloc::boxed::Box::into_raw(b) as *mut u8);
        return 0;
    }
    if let Some(ctx) = crate::ipc::binder::devno_ctx(&entry.devno) {
        // Allocate the per-open binder process context (device-scoped).
        return crate::ipc::binder::binder_open(file, ctx);
    }
    if entry.devno == crate::drivers::ashmem::DEV_ASHMEM {
        // Fresh anonymous shared-memory area per open file description
        // (Linux struct ashmem_area in file->private_data).
        return crate::drivers::ashmem::ashmem_open(file);
    }
    if entry.devno == crate::fs::pty::DEV_PTMX {
        return crate::fs::pty::ptmx_open(file);
    }
    if entry.devno.major == crate::fs::pty::PTY_SLAVE_MAJOR {
        return crate::fs::pty::slave_open(file, entry.devno.minor);
    }
    // evdev nodes: make the open file's client — the node it reads and
    // its own event queue (the reference's struct evdev_client), kept in
    // file.private_data — and register it with the device.
    if entry.devno == crate::fs::dev_t::DEV_EVDEV_KEYBOARD
        || entry.devno == crate::fs::dev_t::DEV_EVDEV_POINTER
        || entry.devno == crate::fs::dev_t::DEV_EVDEV_TOUCHSCREEN
    {
        crate::drivers::input::evdev::open_client(file, entry.devno);
    }
    // VT nodes (4, 0..=NR_VT): stash the DevNo (the ioctl layer reads
    // the VT number from it) and mark the VT in use — VT_OPENQRY skips
    // it (gdm opens tty1 precisely to keep the initial VT reserved).
    if crate::fs::vt::is_vt_devno(&entry.devno) {
        let b = alloc::boxed::Box::new(entry.devno);
        file.set_private_data(alloc::boxed::Box::into_raw(b) as *mut u8);
        crate::fs::vt::vt_opened(&entry.devno);
    }
    0
}

/// DevFS get_file_ops: return device-specific ops for char devices, DIR_FILE_OPS for directories
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_get_file_ops(inode: &Inode) -> Option<&'static crate::fs::file::FileOps> {
    if inode.mode.is_char_device() || inode.mode.is_block_device() {
        let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(inode)?;
        if crate::drivers::loop_dev::is_loop_devno(entry.devno) {
            // Loop family (loop-control + /dev/loopN): the loop driver
            // owns them — open stashes the devno on the file, sys_ioctl
            // routes the LOOP_* ioctls.
            return Some(&crate::fs::devfs::LOOP_FILE_OPS);
        }
        if inode.mode.is_block_device() {
            return None;
        }
        let ops = registry::get_char_device_ops(entry.devno);
        if ops.is_none() {
            crate::pr_err!(
                "DEVFS: char dev major={} minor={} has NO registered ops",
                entry.devno.major, entry.devno.minor
            );
        }
        ops
    } else if inode.mode.is_directory() {
        Some(&crate::fs::file::DIR_FILE_OPS)
    } else if inode.mode.is_regular_file() {
        // devtmpfs regular files (OH /dev/__parameters__ workspace).
        Some(&DEVFS_REG_FILE_OPS)
    } else {
        // Block device (or unknown): no block-driver registry exists —
        // returning None makes the VFS open gate fail with ENXIO ("no
        // such device or address"), the Linux behavior for a device node
        // with no bound driver.
        None
    }
}

/// DevFS readdir: list directory entries
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_readdir(inode: &Inode) -> Option<alloc::vec::Vec<crate::fs::inode::VfsDirEntry>> {
    use crate::fs::inode::file_type;

    let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(inode)?;
    if !entry.is_dir() {
        return None;
    }
    let children = entry.children.lock_irqsave();
    let mut entries = alloc::vec::Vec::new();
    for (name, child) in children.iter() {
        let dt = if child.is_dir() {
            file_type::DT_DIR
        } else if child.is_char_device() {
            file_type::DT_CHR
        } else if child.is_block_device() {
            file_type::DT_BLK
        } else if child.is_regular_file() {
            file_type::DT_REG
        } else if child.is_symlink() {
            file_type::DT_LNK
        } else {
            file_type::DT_UNKNOWN
        };
        entries.push(crate::fs::inode::VfsDirEntry {
            // Same ino generator as devfs_lookup/devfs_iget (hash of the
            // name) so getdents64+stat agree on the inode number — review
            // 5.4 (devfs lookup/readdir ino 不一致).
            ino: devfs_ino_hash(name),
            name: name.as_bytes().to_vec(),
            file_type: dt,
        });
    }
    Some(entries)
}

/// DevFS destroy_inode: reclaim the Arc<DevfsEntry> stored in private_data.
// SAFETY: VFS callback contract; called when the inode's refcount drops to zero.
fn devfs_destroy_inode(inode: &mut Inode) {
    if let Some(ptr) = inode.private_data.take() {
        // Reconstruct the Arc from the raw pointer and let it drop,
        // decrementing the DevfsEntry's reference count.
        // SAFETY: private_data holds the Arc leaked by into_raw at inode
        // creation (INV-FS-PRIVDATA-1); this Drop is the single reclaim.
        let _ = crate::fs::edges::arc_take(ptr as *const DevfsEntry);
    }
}

// ============================================================================
// Userspace directory mutations (U5: the mdev route)
// ============================================================================

/// Root-relative path of a directory entry, found by pointer-identity DFS
/// (devfs trees are tiny; this runs only for mkdir/unlink/rmdir).
fn devfs_rel_path(target: &DevfsEntry) -> Option<String> {
    fn walk(cur: &DevfsEntry, prefix: &str, target: &DevfsEntry) -> Option<String> {
        let children = cur.children.lock_irqsave();
        for (name, child) in children.iter() {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                alloc::format!("{}/{}", prefix, name)
            };
            if core::ptr::eq(child.as_ref() as *const DevfsEntry, target as *const DevfsEntry) {
                return Some(path);
            }
            if child.is_dir() {
                if let Some(found) = walk(child, &path, target) {
                    return Some(found);
                }
            }
        }
        None
    }
    let root = DEVFS_ROOT.lock_irqsave();
    let root = root.as_ref()?;
    walk(root, "", target)
}

/// mkdir on devfs (userspace): create a subdirectory entry. mdev's
/// bb_make_directory() needs at least EEXIST semantics for existing
/// directories ("/dev/input" already exists when event nodes are created).
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_mkdir(dir: &Inode, name: &[u8], mode: InodeMode) -> Result<Arc<Inode>, errno::Errno> {
    let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(dir).ok_or(errno::Errno::NotADirectory)?;
    if !entry.is_dir() {
        return Err(errno::Errno::NotADirectory);
    }
    let name = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

    let mut children = entry.children.lock_irqsave();
    if children.contains_key(name) {
        return Err(errno::Errno::FileExists);
    }
    let mut dir_entry = DevfsEntry::new_dir(name);
    if mode.bits() & 0o777 != 0 {
        dir_entry.mode = AtomicU32::new(mode.bits() & 0o777);
    }
    let new_dir = Arc::new(dir_entry);
    children.insert(String::from(name), new_dir.clone());
    drop(children);

    // Build the VFS inode for the new directory (devfs_iget discipline).
    let ino = devfs_ino_hash(name);
    let mut inode = Inode::new(
        ino,
        InodeMode::new(InodeMode::S_IFDIR | new_dir.mode.load(Ordering::Acquire)),
    );
    inode.fs_id = crate::fs::inode::FS_ID_DEVFS;
    inode.ops = Some(&DEVFS_INODE_OPS);
    inode.private_data = Some(Arc::into_raw(new_dir) as *mut u8);
    Ok(Arc::new(inode))
}

/// create on devfs (devtmpfs semantics): userspace may create REGULAR
/// FILES under /dev — OH's parameter service builds its shared workspace
/// at /dev/__parameters__ (param_watcher/workspaces are plain files the
/// service ftruncates and mmaps). Device nodes still need mknod.
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_create(dir: &Inode, name: &[u8], mode: InodeMode) -> Result<Arc<Inode>, errno::Errno> {
    let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(dir).ok_or(errno::Errno::NotADirectory)?;
    if !entry.is_dir() {
        return Err(errno::Errno::NotADirectory);
    }
    let name = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;

    let mut children = entry.children.lock_irqsave();
    if children.contains_key(name) {
        return Err(errno::Errno::FileExists);
    }
    let file_entry = Arc::new(DevfsEntry::new_file(name, mode.bits()));
    children.insert(String::from(name), file_entry.clone());
    drop(children);

    let ino = devfs_ino_hash(name);
    let mut inode = Inode::new(
        ino,
        InodeMode::new(InodeMode::S_IFREG | file_entry.mode.load(Ordering::Acquire)),
    );
    inode.fs_id = crate::fs::inode::FS_ID_DEVFS;
    inode.ops = Some(&DEVFS_INODE_OPS);
    inode.private_data = Some(Arc::into_raw(file_entry) as *mut u8);
    Ok(Arc::new(inode))
}

/// symlink on devfs (devtmpfs semantics): udev maintains device alias
/// links (/dev/char/226:0 -> ../dri/card0, /dev/dri/by-path/... ->
/// ../card0). gdmr22: the None op surfaced as EROFS, udevd logged
/// "Failed to create symlink ... Read-only file system" and ABORTED the
/// whole card0 event ("Failed to process device, ignoring") — no udev
/// db entry, no master-of-seat tag, CanGraphical never flipped.
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_symlink(dir: &Inode, name: &[u8], target: &[u8]) -> Result<Arc<Inode>, errno::Errno> {
    let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(dir).ok_or(errno::Errno::NotADirectory)?;
    if !entry.is_dir() {
        return Err(errno::Errno::NotADirectory);
    }
    let name = core::str::from_utf8(name)
        .map_err(|_| errno::Errno::InvalidArgument.as_neg_i32())?;
    // Target length is bounded by the syscall layer (read_user_path into
    // a PATH_MAX buffer); empty targets are rejected here (Linux
    // do_symlinkat accepts "" only for AT_EMPTY_PATH-style ops, not
    // symlink(2) — udev never sends one).

    let mut children = entry.children.lock_irqsave();
    if children.contains_key(name) {
        return Err(errno::Errno::FileExists);
    }
    let link_entry = Arc::new(DevfsEntry::new_symlink(name, target));
    children.insert(String::from(name), link_entry.clone());
    drop(children);

    let ino = devfs_ino_hash(name);
    let mut inode = Inode::new(
        ino,
        // Linux symlink nodes: S_IFLNK|0777 (see new_symlink).
        InodeMode::new(InodeMode::S_IFLNK | link_entry.mode.load(Ordering::Acquire)),
    );
    inode.fs_id = crate::fs::inode::FS_ID_DEVFS;
    inode.ops = Some(&DEVFS_INODE_OPS);
    inode.set_size(link_entry.size.load(Ordering::Acquire));
    inode.private_data = Some(Arc::into_raw(link_entry) as *mut u8);
    Ok(Arc::new(inode))
}

/// readlink on devfs: copy the stored target bytes (new_symlink keeps
/// them in `data`). Returns the byte count, no NUL (readlink(2)).
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_readlink(inode: &Inode, buf: &mut [u8]) -> isize {
    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32() as isize,
        };
    if !entry.is_symlink() {
        // readlink on a non-symlink: EINVAL (readlink(2)).
        return errno::Errno::InvalidArgument.as_neg_i32() as isize;
    }
    let target = entry.data.lock();
    let len = target.len().min(buf.len());
    buf[..len].copy_from_slice(&target[..len]);
    len as isize
}

/// link on devfs (devtmpfs semantics): insert the SAME entry Arc under
/// the new name — the Arc refcount makes this a true hardlink (the
/// entry outlives either name; unlink through one name leaves the other
/// working). udev-node uses link() to add equal-priority symlink aliases
/// and falls back to symlink() on failure.
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_link(dir: &Inode, name: &[u8], target: &Inode) -> i32 {
    let parent_entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(dir) {
            Some(v) => v,
            None => return errno::Errno::NotADirectory.as_neg_i32(),
        };
    if !parent_entry.is_dir() {
        return errno::Errno::NotADirectory.as_neg_i32();
    }
    let name = match core::str::from_utf8(name) {
        Ok(n) => n,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };

    // The target entry Arc is recovered from the target inode's
    // private_data WITHOUT dropping it: clone the Arc (refcount +1 for
    // the new children-map slot), then re-leak the original raw pointer.
    let target_ptr = match target.private_data {
        Some(p) => p,
        None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
    };
    // SAFETY: private_data holds a leaked Arc<DevfsEntry> (iget/create
    // discipline); from_raw + clone + into_raw preserves the inode's
    // own reference.
    let target_arc = crate::fs::edges::arc_clone_leak(target_ptr as *const DevfsEntry);
    if target_arc.is_dir() {
        // link(2): directories cannot be hardlinked (EPERM).
        return errno::Errno::OperationNotPermitted.as_neg_i32();
    }

    let mut children = parent_entry.children.lock_irqsave();
    if children.contains_key(name) {
        return errno::Errno::FileExists.as_neg_i32();
    }
    children.insert(String::from(name), target_arc);
    drop(children);

    // Keep the dentry cache from serving a stale negative entry.
    if let Some(rel) = devfs_rel_path(parent_entry) {
        evict_dev_dentry(&alloc::format!("{}/{}", rel, name));
    }
    0
}

/// rename on devfs (devtmpfs semantics): udev publishes alias links by
/// creating `<name>.tmp-<devno>` and renaming it over the final name —
/// without this op the publish dies at the rename step (gdmr22 saw the
/// symlink half fail first). Map-key rename inside the children
/// BTreeMaps; the entry Arc moves with its subtree (directories
/// included). POSIX replace semantics for an existing destination; the
/// VFS wrapper has already validated types/stickiness/cycles.
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_rename(old_dir: &Inode, old_name: &[u8], new_dir: &Inode, new_name: &[u8]) -> i32 {
    let old_parent = match crate::fs::edges::privdata_ref::<DevfsEntry>(old_dir) {
        Some(v) => v,
        None => return errno::Errno::NotADirectory.as_neg_i32(),
    };
    let new_parent = match crate::fs::edges::privdata_ref::<DevfsEntry>(new_dir) {
        Some(v) => v,
        None => return errno::Errno::NotADirectory.as_neg_i32(),
    };
    if !old_parent.is_dir() || !new_parent.is_dir() {
        return errno::Errno::NotADirectory.as_neg_i32();
    }
    let old_name = match core::str::from_utf8(old_name) {
        Ok(n) => n,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let new_name = match core::str::from_utf8(new_name) {
        Ok(n) => n,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };

    // Same-directory rename: ONE lock acquisition (the children Spinlock
    // is not reentrant). This is udev's case (.tmp-<devno> -> final).
    if core::ptr::eq(old_parent as *const DevfsEntry, new_parent as *const DevfsEntry) {
        let mut children = old_parent.children.lock_irqsave();
        if !children.contains_key(old_name) {
            return errno::Errno::NoSuchFileOrDirectory.as_neg_i32();
        }
        if old_name != new_name {
            // POSIX: replace an existing destination (the VFS wrapper
            // has already rejected type clashes).
            children.remove(new_name);
            let child = children.remove(old_name).unwrap();
            children.insert(String::from(new_name), child);
        }
        drop(children);
    } else {
        // Cross-directory move. Mutation order: take from the old parent,
        // then insert into the new one. VFS_MUTATION_LOCK serializes all
        // mutations (vfs_rename holds it across this call), and readers
        // only ever hold ONE children lock, so lock order cannot cycle.
        let child = {
            let mut old_children = old_parent.children.lock_irqsave();
            let child = match old_children.remove(old_name) {
                Some(c) => c,
                None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
            };
            child
        };
        let mut new_children = new_parent.children.lock_irqsave();
        new_children.remove(new_name); // POSIX replace (types pre-checked)
        new_children.insert(String::from(new_name), child);
        drop(new_children);
    }

    // Dentry-cache hygiene: evict both names' cached dentries (the VFS
    // wrapper moves the cached old-name dentry to the new name for the
    // caller's mount tree; evicting here covers OTHER mounts' caches —
    // devfs is single-mounted today, this mirrors devfs_unlink's belt).
    if let Some(rel) = devfs_rel_path(old_parent) {
        evict_dev_dentry(&alloc::format!("{}/{}", rel, old_name));
    }
    if !core::ptr::eq(old_parent as *const DevfsEntry, new_parent as *const DevfsEntry) {
        if let Some(rel) = devfs_rel_path(new_parent) {
            evict_dev_dentry(&alloc::format!("{}/{}", rel, new_name));
        }
    }
    0
}

/// Regular-file ops on devfs (devtmpfs file storage).
// ==================== MAP_SHARED coherent backing ====================
//
// While `shared_pages` is Some it is the CANONICAL content store for the
// file (entry.data is stale and ignored); read/write/read_at/write_at all
// serve the shared pages so mapping stores and syscall IO stay coherent.

/// Copy `n` bytes at `off` OUT of the shared backing (bounded by the
/// backed size and the logical size). Returns bytes copied.
///
/// Grow (or create) the shared backing to at least `min_len` bytes,
/// copying the canonical contents in. Returns the byte length now
/// backed. Allocation failure returns what is already backed (possibly
/// 0); the fault hook treats a short backing as "not shared" and the
/// generic path serves the fault.
fn shared_grow_locked(entry: &DevfsEntry, min_len: usize) -> usize {
    let page = crate::mm::page::PAGE_SIZE as usize;
    let mut guard = entry.shared_pages.lock_irqsave();
    let cur = guard.as_ref().map(|sp| sp.size).unwrap_or(0);
    if cur >= min_len {
        return cur;
    }
    let npages = min_len.div_ceil(page);
    let first_activation = guard.is_none();
    let mut pfns: alloc::vec::Vec<usize> = match guard.as_ref() {
        Some(sp) => sp.pfns.clone(),
        None => alloc::vec::Vec::with_capacity(npages),
    };
    while pfns.len() < npages {
        match crate::arch::mm::mm_ops::alloc_user_phys_page() {
            Some(pa) => {
                let kva = crate::arch::mm::phys_to_virt(
                    crate::arch::mm::memory_layout::PhysAddr(pa),
                )
                .as_usize() as *mut u8;
                // SAFETY: freshly allocated page, exclusively owned here.
                crate::fs::edges::fill_bytes(kva, 0, page);
                pfns.push((pa >> 12) as usize);
            }
            None => break,
        }
    }
    if pfns.is_empty() {
        return 0;
    }
    if first_activation {
        // Seed the pages from the Vec store (front to back).
        let snap: alloc::vec::Vec<u8> = entry.data.lock_irqsave().clone();
        let mut off = 0usize;
        while off < snap.len() {
            let pi = off / page;
            if pi >= pfns.len() {
                break;
            }
            let kva = crate::arch::mm::phys_to_virt(
                crate::arch::mm::memory_layout::PhysAddr((pfns[pi] as u64) << 12),
            )
            .as_usize() as *mut u8;
            let in_page = off % page;
            let chunk = core::cmp::min(page - in_page, snap.len() - off);
            // SAFETY: kva is a live shared page; chunk is in-page.
            crate::fs::edges::page_copy_from_slice_at(kva, in_page, &snap[off..off + chunk]);
            off += chunk;
        }
    }
    let backed = pfns.len() * page;
    *guard = Some(SharedFilePages { pfns, size: backed });
    backed
}

/// Entry-authoritative CURRENT size of a devfs regular file, for
/// cross-open readers (the mmap EOF gate in the page-fault path): the
/// pinned vm_file's Inode.size is a snapshot from ITS open, and
/// ftruncate/write through other fds update entry.size, not that
/// snapshot — reading the entry gives Linux-tmpfs behavior (b74: pid 1
/// SIGBUSed at file_off 0 because its mapper inode still said 0 after
/// the workspace had been ftruncated to 10MB through the creating fd).
/// None for non-devfs files.
///
/// DEVFS INODES ONLY. The page-fault path calls this for EVERY
/// file-backed VMA fault, whatever the filesystem — and other
/// filesystems store non-pointer values in inode.private_data
/// (selinuxfs: a NODES table index, procfs: a pid). Treating those as
/// `*const DevfsEntry` and touching `entry.entry_type` was the
/// deterministic NULL-deref panic ~7 min into OH boots (badaddr 0xa7 =
/// selinuxfs `status` idx 11 + offsetof(DevfsEntry, entry_type) 0x9c,
/// in DevEntryType::eq ← is_regular_file ← this function, when
/// composer_host/render_service's libselinux selinux_status_open()
/// mmapped /sys/fs/selinux/status MAP_SHARED and faulted it). The
/// fs_id + S_IFREG gate rejects every foreign inode BEFORE
/// private_data is dereferenced; a NULL private_data is rejected too.
pub fn devfs_reg_current_size(file: &crate::fs::File) -> Option<u64> {
    // Caller passes a valid File; only stable fields are read.
    {
        let inode = crate::fs::edges::file_inode(file)?;
        if inode.fs_id != crate::fs::inode::FS_ID_DEVFS
            || !inode.mode.is_regular_file()
        {
            return None;
        }
        let entry = crate::fs::edges::privdata_ref::<DevfsEntry>(inode)?;
        Some(entry.size.load(Ordering::Acquire))
    }
}

/// Shared-fault hook: the physical address of the page holding
/// `file_off` for a MAP_SHARED mapping of this devfs regular file,
/// activating/growing the shared backing on demand. None → the caller
/// falls back to the generic private-page path.
pub fn shared_fault_file_page(file: &crate::fs::File, file_off: usize) -> Option<u64> {
    // SAFETY: fault-path caller passes the pinned vm_file; only the
    // inode pointer field and its stable private_data are read.
    let entry = {
        let inode = crate::fs::edges::file_inode(file)?;
        // Same identity gate as devfs_reg_current_size: private_data is
        // only a DevfsEntry pointer on devfs inodes (foreign filesystems
        // store table indices/pids there — see that function's comment).
        if inode.fs_id != crate::fs::inode::FS_ID_DEVFS
            || !inode.mode.is_regular_file()
        {
            return None;
        }
        crate::fs::edges::privdata_ref::<DevfsEntry>(inode)?
    };
    let inode_size = crate::fs::edges::file_inode(file)
        .map(|i| i.get_size() as usize)
        .unwrap_or(0);
    // Entry-authoritative size: the mapper's inode snapshot may predate
    // the ftruncate that sized the workspace (see devfs_reg_current_size).
    let inode_size = inode_size.max(
        devfs_reg_current_size(file).map(|s| s as usize).unwrap_or(0),
    );
    // The mmap-time EOF gate ran on the CURRENT inode size; the shared
    // backing must cover at least that, plus this fault's page.
    let need = core::cmp::max(inode_size, file_off + 1);
    let backed = shared_grow_locked(entry, need);
    if file_off >= backed {
        return None;
    }
    let guard = entry.shared_pages.lock_irqsave();
    let sp = guard.as_ref()?;
    let idx = file_off / (crate::mm::page::PAGE_SIZE as usize);
    let pfn = *sp.pfns.get(idx)?;
    // b83 hunt: the selinux-trie walker reads the WRONG file's bytes at
    // its mapping base — name which file each shared fault serves.
    static SF_N: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    let n = SF_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    if n < 40 {
        crate::pr_info!(
            "sharedfault[{}] path {} off {:#x} -> pfn {:#x} (pid {})",
            n,
            file.path(),
            file_off,
            pfn,
            crate::process::current_pid()
        );
    }
    Some((pfn << 12) as u64)
}

/// Whether the file's regular devfs entry currently has an ACTIVE shared
/// backing (read/write paths consult this — while active the backing is
/// the canonical store, entry.data is stale).
fn shared_entry_of(file: &crate::fs::File) -> Option<(&'static DevfsEntry, usize)> {
    // Caller passes a valid File; only stable inode fields are read.
    // The entry is leaked-Arc-backed and outlives the file (the
    // privdata edge's INV-FS-PRIVDATA-1 + the leak-at-install
    // discipline of devfs_make_inode).
    let inode = crate::fs::edges::file_inode(file)?;
    let entry: &'static DevfsEntry =
        crate::fs::edges::privdata_ref_leaked::<DevfsEntry>(inode)?;
    if !entry.is_regular_file() {
        return None;
    }
    if entry.shared_pages.lock_irqsave().is_none() {
        return None;
    }
    let size = inode.get_size() as usize;
    Some((entry, size))
}

/// Copy `n` bytes at `off` OUT of the shared backing (bounded by the
/// backed size and the logical size). Returns bytes copied.
fn shared_read_off(entry: &DevfsEntry, logical: usize, off: usize, buf: &mut [u8]) -> usize {
    let page = crate::mm::page::PAGE_SIZE as usize;
    let guard = entry.shared_pages.lock_irqsave();
    let Some(sp) = guard.as_ref() else { return 0 };
    let limit = core::cmp::min(sp.size, logical);
    let avail = limit.saturating_sub(off);
    let n = buf.len().min(avail);
    let mut done = 0usize;
    while done < n {
        let pi = (off + done) / page;
        let Some(pfn) = sp.pfns.get(pi) else { break };
        let kva = crate::arch::mm::phys_to_virt(
            crate::arch::mm::memory_layout::PhysAddr(((*pfn as u64) << 12)),
        )
        .as_usize() as *mut u8;
        let in_page = (off + done) % page;
        let chunk = core::cmp::min(page - in_page, n - done);
        // SAFETY: kva is a live shared page; the chunk is in-page and the
        // destination slice is caller-valid.
        crate::fs::edges::page_copy_to_slice_at(kva, in_page, &mut buf[done..done + chunk]);
        
        done += chunk;
    }
    done
}

/// Write `buf` at `off` INTO the shared backing, growing it (and the
/// inode size) when the write extends the file. With `append` the
/// position is the current end of file, resolved under the backing lock
/// so that two appenders never pick the same offset (the reference
/// resolves it under the inode lock: generic_write_checks inside
/// shmem_file_write_iter). Returns (bytes written, offset written at).
fn shared_write_off(
    entry: &DevfsEntry,
    inode: &crate::fs::inode::Inode,
    off: usize,
    buf: &[u8],
    append: bool,
) -> (usize, usize) {
    let page = crate::mm::page::PAGE_SIZE as usize;
    loop {
        let off = if append {
            entry.size.load(Ordering::Acquire) as usize
        } else {
            off
        };
        let need = off.saturating_add(buf.len());
        let backed = shared_grow_locked(entry, need);
        let guard = entry.shared_pages.lock_irqsave();
        if append && entry.size.load(Ordering::Acquire) as usize != off {
            // Another appender finished while this one grew the backing
            // (the grow runs without the lock): resolve the end again.
            continue;
        }
        let Some(sp) = guard.as_ref() else { return (0, off) };
        if backed < need {
            return (0, off);
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pi = (off + done) / page;
            let Some(pfn) = sp.pfns.get(pi) else { break };
            let kva = crate::arch::mm::phys_to_virt(
                crate::arch::mm::memory_layout::PhysAddr(((*pfn as u64) << 12)),
            )
            .as_usize() as *mut u8;
            let in_page = (off + done) % page;
            let chunk = core::cmp::min(page - in_page, buf.len() - done);
            // SAFETY: kva is a live shared page; the chunk is in-page; the
            // source slice is caller-valid.
            crate::fs::edges::page_copy_from_slice_at(kva, in_page, &buf[done..done + chunk]);

            done += chunk;
        }
        if done > 0 && (off + done) as u64 > inode.get_size() {
            inode.set_size((off + done) as u64);
            entry.size.store((off + done) as u64, Ordering::Release);
        }
        return (done, off);
    }
}

fn devfs_file_read(file: &crate::fs::File, buf: &mut [u8]) -> isize {
    // SAFETY: VFS callback contract — inode/private_data are valid.
    {
        let inode = match file.get_inode() {
            Some(i) => i,
            None => return -9,
        };
        let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return -9,
        };
        let off = file.get_pos() as usize;
        // Coherent shared backing active: it is the canonical store.
        if let Some((sentry, logical)) = shared_entry_of(file) {
            let n = shared_read_off(sentry, logical, off, buf);
            if n > 0 {
                file.set_pos((off + n) as u64);
            }
            return n as isize;
        }
        let data = entry.data.lock();
        let avail = data.len().saturating_sub(off);
        let n = buf.len().min(avail);
        buf[..n].copy_from_slice(&data[off..off + n]);
        if n > 0 {
            file.set_pos((off + n) as u64);
        }
        n as isize
    }
}

fn devfs_file_write(file: &crate::fs::File, buf: &[u8]) -> isize {
    // SAFETY: VFS callback contract — inode/private_data are valid.
    {
        let inode = match file.get_inode() {
            Some(i) => i,
            None => return -9,
        };
        let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return -9,
        };
        let off = file.get_pos() as usize;
        // O_APPEND (generic_write_checks): the position is the CURRENT
        // end of file, resolved afresh on every write. reg_file_write,
        // tmpfs and ext4 do this in their own write ops; this one never
        // did, so an append-mode descriptor wrote over the START of the
        // file on every write (OH debug shell, 2026-12-06: `echo x >>
        // /dev/f` left the last line only, over the earlier content).
        let append = file.flags_bits() & crate::fs::FileFlags::O_APPEND != 0;
        // Coherent shared backing active: write into it (it grows and
        // keeps inode.size current).
        if let Some((sentry, _)) = shared_entry_of(file) {
            let (n, at) = shared_write_off(sentry, inode, off, buf, append);
            if n > 0 {
                file.set_pos((at + n) as u64);
            }
            return n as isize;
        }
        let mut data = entry.data.lock();
        // While no shared backing is active entry.data is the content
        // store (the read op serves it by its own length), so its length
        // IS the end of file; the lock makes the resolve and the store
        // one step for concurrent appenders.
        let off = if append { data.len() } else { off };
        let need = off.saturating_add(buf.len());
        if data.len() < need {
            data.resize(need, 0);
        }
        data[off..off + buf.len()].copy_from_slice(buf);
        file.set_pos(need as u64);
        // Keep the generic Inode.size coherent (mmap EOF checks read it)
        // and the entry-authoritative size in sync (cross-open readers).
        // A write that lands inside the file leaves the size alone; the
        // old unconditional store shrank the file to off+len.
        if need as u64 > entry.size.load(Ordering::Acquire) {
            entry.size.store(need as u64, Ordering::Release);
            inode.set_size(need as u64);
        }
        buf.len() as isize
    }
}

fn devfs_file_lseek(file: &crate::fs::File, offset: isize, whence: i32) -> isize {
    // SAFETY: VFS callback contract — inode/private_data are valid.
    // review-s2b: SEEK_END sizes off the ENTRY-AUTHORITATIVE size — while a
    // MAP_SHARED backing is active entry.data is stale (see devfs_getattr),
    // and a shrink-ftruncate under it leaves data long.
    let size = {
        match file.get_inode().and_then(|i| crate::fs::edges::privdata_ref::<DevfsEntry>(i)) {
            Some(e) => {
                if e.is_regular_file() {
                    e.size.load(Ordering::Acquire) as isize
                } else {
                    e.data.lock().len() as isize
                }
            }
            None => return -9,
        }
    };
    let cur = file.get_pos() as isize;
    let new = match whence {
        0 => offset,
        // checked_add: overflow answers EINVAL, not a panic.
        1 => match cur.checked_add(offset) {
            Some(v) => v,
            None => return -22,
        },
        2 => match size.checked_add(offset) {
            Some(v) => v,
            None => return -22,
        },
        _ => return -22,
    };
    if new < 0 {
        return -22;
    }
    file.set_pos(new as u64);
    new
}

/// read_at for devfs regular files: positional, no shared-position swing
/// (R71 — the mmap demand-fault path reads through this).
fn devfs_file_read_at(file: &crate::fs::File, offset: u64, buf: &mut [u8]) -> isize {
    {
        let inode = match file.get_inode() {
            Some(i) => i,
            None => return -9,
        };
        let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return -9,
        };
        let off = offset as usize;
        // Coherent shared backing active: it is the canonical store.
        if let Some((sentry, logical)) = shared_entry_of(file) {
            return shared_read_off(sentry, logical, off, buf) as isize;
        }
        let data = entry.data.lock();
        let avail = data.len().saturating_sub(off);
        let n = buf.len().min(avail);
        buf[..n].copy_from_slice(&data[off..off + n]);
        n as isize
    }
}

/// write_at for devfs regular files is served by the GENERIC
/// File::write_at fallback (save pos → write → restore pos): devfs
/// carries native write+lseek ops, and write routes into the shared
/// backing when it is active, so msync's MAP_SHARED writeback and
/// pwrite(2) both land in the canonical store. (No native write_at
/// entry exists in FileOps; adding one would touch all 45 literals for
/// no behavioral gain on this path.)

/// File ops for devfs regular files (devtmpfs).
pub static DEVFS_REG_FILE_OPS: FileOps = FileOps::builder()
    .read(devfs_file_read)
    .write(devfs_file_write)
    .lseek(devfs_file_lseek)
    .read_at(devfs_file_read_at)
    .splice(true, true)
    .build();

/// unlink on devfs (userspace): remove a device node (rm /dev/vda before
/// mdev/udev recreates it, mdev remove events, ...).
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_unlink(dir: &Inode, name: &[u8]) -> i32 {
    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(dir) {
            Some(v) => v,
            None => return errno::Errno::BadFileNumber.as_neg_i32(),
        };
    if !entry.is_dir() {
        return errno::Errno::NotADirectory.as_neg_i32();
    }
    let name = match core::str::from_utf8(name) {
        Ok(n) => n,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let removed = {
        let mut children = entry.children.lock_irqsave();
        match children.get(name) {
            None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
            Some(child) if child.is_dir() => {
                return errno::Errno::IsADirectory.as_neg_i32()
            }
            Some(_) => children.remove(name),
        }
    };
    if removed.is_some() {
        if let Some(rel) = devfs_rel_path(entry) {
            evict_dev_dentry(&alloc::format!("{}/{}", rel, name));
        }
    }
    0
}

/// rmdir on devfs (userspace): remove an empty subdirectory.
/// SAFETY: VFS callback contract; private_data is a leaked Arc<DevfsEntry>.
fn devfs_rmdir(dir: &Inode, name: &[u8]) -> i32 {
    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(dir) {
            Some(v) => v,
            None => return errno::Errno::BadFileNumber.as_neg_i32(),
        };
    if !entry.is_dir() {
        return errno::Errno::NotADirectory.as_neg_i32();
    }
    let name = match core::str::from_utf8(name) {
        Ok(n) => n,
        Err(_) => return errno::Errno::InvalidArgument.as_neg_i32(),
    };
    let removed = {
        let mut children = entry.children.lock_irqsave();
        match children.get(name) {
            None => return errno::Errno::NoSuchFileOrDirectory.as_neg_i32(),
            Some(child) if !child.is_dir() => {
                return errno::Errno::NotADirectory.as_neg_i32()
            }
            Some(child) => {
                if !child.children.lock_irqsave().is_empty() {
                    return errno::Errno::DirectoryNotEmpty.as_neg_i32();
                }
                children.remove(name)
            }
        }
    };
    if removed.is_some() {
        if let Some(rel) = devfs_rel_path(entry) {
            evict_dev_dentry(&alloc::format!("{}/{}", rel, name));
        }
    }
    0
}

/// DevFS setattr: chmod/chown on /dev nodes.
///
/// Before this hook existed, DEVFS_INODE_OPS.setattr was None and every
/// chmod/chown on ANY /dev node failed with EROFS via op_setattr's fallback
/// — fatal to glibc's grantpt(): after posix_openpt, grantpt chmods the
/// slave node /dev/pts/N (mode 0o620 computed from the master's stat; the
/// chown is skipped for a root owner). The chmod hit EROFS, grantpt has no
/// pt_chown helper on Ubuntu, openpty() failed, and xterm's interactive
/// dash child died within seconds — bare `xterm` (no -e) could never keep
/// a shell alive. Linux devtmpfs nodes are chmod/chown-able; so are these.
///
/// The DevfsEntry is the authoritative store (it outlives cached inodes);
/// the live inode's uid/gid are mirrored too so permission checks see the
/// new owner without a dentry re-lookup.
// SAFETY: VFS callback contract; pointers are valid for the scope of this block
fn devfs_setattr(inode: &Inode, attr: u32, arg1: u64, arg2: u64) -> i32 {
    use crate::fs::inode::setattr_attr;

    let entry = match crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
            Some(v) => v,
            None => return errno::Errno::InvalidArgument.as_neg_i32(),
        };

    match attr {
        setattr_attr::ATTR_MODE => {
            // Permission bits only: devfs node types are fixed at creation
            // (the entry kind), so unlike tmpfs there is no retype path and
            // type bits in `arg1` (vfs_chown's setuid-clearing mode word
            // carries them) are masked off.
            entry.mode.store((arg1 as u32) & 0o7777, Ordering::Release);
            0
        }
        setattr_attr::ATTR_UID => {
            entry.uid.store(arg1 as u32, Ordering::Release);
            inode.uid.store(arg1 as u32, Ordering::Release);
            0
        }
        setattr_attr::ATTR_GID => {
            entry.gid.store(arg1 as u32, Ordering::Release);
            inode.gid.store(arg1 as u32, Ordering::Release);
            0
        }
        setattr_attr::ATTR_UID_GID => {
            entry.uid.store(arg1 as u32, Ordering::Release);
            entry.gid.store(arg2 as u32, Ordering::Release);
            inode.uid.store(arg1 as u32, Ordering::Release);
            inode.gid.store(arg2 as u32, Ordering::Release);
            0
        }
        setattr_attr::ATTR_SIZE => {
            // Regular files (devtmpfs): ftruncate resizes the stored
            // contents (OH's param service sizes its workspace files with
            // ftruncate before mmap). Device nodes keep size 0 — accept.
            if let Some(entry) = crate::fs::edges::privdata_ref::<DevfsEntry>(inode) {
                if entry.is_regular_file() {
                    // b72/b73 SIGBUS hunt: name every size change on the
                    // param workspace files (a size-0 window between
                    // open(O_TRUNC) and ftruncate SIGBUSes every mapper).
                    crate::pr_info!(
                        "devfs TRUNC '{}' {} -> {} (pid {})",
                        entry.name,
                        inode.get_size(),
                        arg1,
                        crate::process::current_pid()
                    );
                    // Shared backing active: keep it canonical. Grow
                    // extends the page array (zero-filled); shrink just
                    // drops the logical size (read_at/fault bounds use the
                    // inode size, so the tail becomes inaccessible — Linux
                    // unmaps it, we leave the pages allocated).
                    {
                        let active = entry.shared_pages.lock_irqsave().is_some();
                        if active && arg1 as usize > inode.get_size() as usize {
                            drop(entry.shared_pages.lock_irqsave());
                            shared_grow_locked(entry, arg1 as usize);
                        }
                    }
                    if entry.shared_pages.lock_irqsave().is_none() {
                        // F4 twin (2026-12-02): fallible growth — the
                        // rootfs twin parked the caller forever when the
                        // fuzzer ftruncated a regular devfs file to
                        // 0x7fffffff on a 1 GB box (allocator retry loop
                        // under entry.data.lock()). ENOSPC instead of a
                        // hang; the reference devtmpfs answers ENOSPC the
                        // same way for eager-backed nodes.
                        let mut data = entry.data.lock();
                        if arg1 as usize > data.len() {
                            let need = arg1 as usize - data.len();
                            if data.try_reserve_exact(need).is_err() {
                                drop(data);
                                return errno::Errno::NoSpaceLeftOnDevice.as_neg_i32();
                            }
                        }
                        data.resize(arg1 as usize, 0);
                    }
                    // Entry-authoritative size (cross-open readers — the
                    // mmap EOF gate reads this through
                    // devfs_reg_current_size).
                    entry.size.store(arg1, Ordering::Release);
                    inode.set_size(arg1);
                }
            }
            0
        }
        // Device nodes have no size; timestamp updates are accepted no-ops
        // (Linux devtmpfs honors utimensat on device nodes the same way).
        setattr_attr::ATTR_ATIME | setattr_attr::ATTR_MTIME => 0,
        _ => -95, // EOPNOTSUPP (same fallback as tmpfs_setattr)
    }
}

/// DevFS inode operations table
pub static DEVFS_INODE_OPS: INodeOps = INodeOps {
    lookup: Some(devfs_lookup),
    create: Some(devfs_create),
    link: Some(devfs_link),
    unlink: Some(devfs_unlink),
    symlink: Some(devfs_symlink),
    mkdir: Some(devfs_mkdir),
    rmdir: Some(devfs_rmdir),
    mknod: None,
    rename: Some(devfs_rename),
    readlink: Some(devfs_readlink),
    get_file_ops: Some(devfs_get_file_ops),
    readdir: Some(devfs_readdir),
    readdir_fill: None,
    readdir_cacheable: false,
    open: Some(devfs_open),
    permission: None,
    getattr: Some(devfs_getattr),
    setattr: Some(devfs_setattr),
    iget: Some(devfs_iget),
    destroy_inode: Some(devfs_destroy_inode),
};

/// Create a VFS inode for the devfs root entry.
/// Called during mount to set up the root dentry's inode.
pub fn create_root_inode(root_entry: &Arc<DevfsEntry>) -> alloc::sync::Arc<Inode> {
    let mut inode = Inode::new(1, InodeMode::new(InodeMode::S_IFDIR | 0o755));
    inode.fs_id = crate::fs::inode::FS_ID_DEVFS;
    inode.ops = Some(&DEVFS_INODE_OPS);
    inode.private_data = Some(Arc::into_raw(Arc::clone(root_entry)) as *mut u8);
    alloc::sync::Arc::new(inode)
}
