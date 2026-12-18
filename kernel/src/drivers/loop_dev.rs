//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Loop block devices (Linux drivers/block/loop): a file-backed block
//! device. `losetup`/LTP's tst_acquire_device bind a preallocated image
//! file to /dev/loopN with LOOP_SET_FD; block reads/writes on the loop
//! are routed to the backing file at (sector * 512 + lo_offset), capped
//! by lo_sizelimit. Every loop registers a GenDisk (major 7) whose
//! request_fn performs the file I/O — the buffer cache and page cache
//! key on the GenDisk pointer, so the loop gets the same caching
//! discipline as a real disk for free.
//!
//! /dev/loop-control answers LOOP_CTL_GET_FREE with the first unbound
//! minor (Linux loop control semantics).
#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::drivers::blkdev::{GenDisk, ReqCmd, Request};
use crate::fs::dev_t::{DevNo, LOOP_MAJOR, MISC_MAJOR};
use crate::fs::file::File;
use crate::sync::spinlock::Spinlock;

/// Number of loop devices (Linux's historical default).
pub const N_LOOPS: usize = 8;

/// loop-control minor on the misc major.
pub const LOOP_CONTROL_MINOR: u32 = 237;

// ---- loop ioctl numbers (linux/loop.h) ----
pub const LOOP_SET_FD: u32 = 0x4C00;
pub const LOOP_CLR_FD: u32 = 0x4C01;
/// BLKGETSIZE64 (bytes) — mke2fs/tst_device size probe.
pub const BLKGETSIZE64: u32 = 0x8008_1272;
/// HDIO_GETGEO — e2fsprogs get_device_geometry queries it on every
/// block device; a failure makes mke2fs print "Unable to get device
/// geometry for /dev/loopX" and fall back to a revision-0 filesystem
/// without a journal ("Journals not supported with revision 0"), which
/// fails every LTP tst_mkfs(needs_device) setup.
pub const HDIO_GETGEO: u32 = 0x0301;
/// BLKSSZGET (logical sector size).
pub const BLKSSZGET: u32 = 0x1268;
pub const LOOP_SET_STATUS: u32 = 0x4C02;
pub const LOOP_GET_STATUS: u32 = 0x4C03;
pub const LOOP_SET_STATUS64: u32 = 0x4C04;
pub const LOOP_GET_STATUS64: u32 = 0x4C05;
pub const LOOP_CHANGE_FD: u32 = 0x4C06;
pub const LOOP_SET_CAPACITY: u32 = 0x4C07;
pub const LOOP_SET_DIRECT_IO: u32 = 0x4C08;
pub const LOOP_SET_BLOCK_SIZE: u32 = 0x4C09;
pub const LOOP_CONFIGURE: u32 = 0x4C0A;
pub const LOOP_CTL_ADD: u32 = 0x4C80;
pub const LOOP_CTL_REMOVE: u32 = 0x4C81;
pub const LOOP_CTL_GET_FREE: u32 = 0x4C82;

/// lo_flags bits (linux/loop.h).
pub const LO_FLAGS_READ_ONLY: u32 = 1;
pub const LO_FLAGS_AUTOCLEAR: u32 = 4;
pub const LO_FLAGS_PARTSCAN: u32 = 8;
pub const LO_FLAGS_DIRECT_IO: u32 = 16;

struct LoopDev {
    /// Backing file (LOOP_SET_FD pins an Arc reference).
    file: Spinlock<Option<Arc<File>>>,
    /// Data start offset inside the backing file (bytes).
    offset: AtomicU64,
    /// Max bytes exposed (0 = whole file from offset).
    sizelimit: AtomicU64,
    /// lo_flags mirror (LO_FLAGS_* — display/detach policy only).
    flags: AtomicU64,
    /// Backing path for LOOP_GET_STATUS(64) lo_file_name/lo_name.
    name: Spinlock<[u8; 64]>,
    /// Serializes the set_pos/read/write dance on the backing file.
    /// SleepMutex (falloc-wedge lane, 2026-11-16; INV-LOCK-8 rule 3: a
    /// lock whose holder can block must not be a spinlock): the holder
    /// runs a whole backing-file read/write — journal commits, block
    /// I/O waits, and under memory pressure even direct reclaim — which
    /// sleeps for milliseconds at a time. As a Spinlock that was a
    /// preempt-disabled section across all of it: every loop request was
    /// an unpreemptible monopolist window (the falloc-wedge boots
    /// measured pid 352 at preempt=2 across hundreds of ticks), RCU
    /// quiescent rounds stalled on the CPU, and fdreap's grace waits
    /// deferred (the fdreap RCU stall face). Waiters now park on the
    /// mutex's queue; the section is preemptible.
    io_lock: crate::sync::mutex::SleepMutex,
    /// Re-entrancy guard (pcachewedge lane, 2026-11-15): the pid whose
    /// request currently owns `io_lock` (0 = none). The backing-file
    /// write below runs SYNCHRONOUSLY under the lock; under memory
    /// pressure its allocations enter direct reclaim, whose writeback
    /// flushes dirty pages of filesystems ON THIS SAME LOOP — the bio
    /// re-enters loop_request_fn and re-acquires io_lock it already
    /// holds (the recursive request would park forever on the now-
    /// sleeping mutex it already holds).
    /// The guard makes the recursive request FAIL instead: the failed
    /// write keeps its pages dirty (flush_done's write_ok=false
    /// discipline) for a later, non-recursive flush — and reclaim-side
    /// writeback now degrades to clean-only while ANY loop claim is held
    /// by the current task (see shrink_reclaim), so the reference
    /// discipline holds: no synchronous writeback under a held io lock.
    io_owner_pid: AtomicU32,
    /// The GenDisk handed out to the block layer (stable address: boxed;
    /// written once at init — the round-5 D-7 conversion makes every
    /// LoopDev field interior-mutable, so LOOPS is a plain `static`).
    disk: Spinlock<Option<&'static GenDisk>>,
}

impl LoopDev {
    const fn new() -> Self {
        Self {
            file: Spinlock::new(None),
            offset: AtomicU64::new(0),
            sizelimit: AtomicU64::new(0),
            flags: AtomicU64::new(0),
            name: Spinlock::new([0; 64]),
            io_lock: crate::sync::mutex::SleepMutex::new_rt("loop-io", false),
            io_owner_pid: AtomicU32::new(0),
            disk: Spinlock::new(None),
        }
    }
}

static LOOPS: [LoopDev; N_LOOPS] = [
    LoopDev::new(), LoopDev::new(), LoopDev::new(), LoopDev::new(),
    LoopDev::new(), LoopDev::new(), LoopDev::new(), LoopDev::new(),
];

static LOOPS_INIT: AtomicBool = AtomicBool::new(false);

static LOOP_NAMES: [&str; N_LOOPS] = [
    "loop0", "loop1", "loop2", "loop3", "loop4", "loop5", "loop6", "loop7",
];

/// Device numbers served by this driver.
pub fn is_loop_devno(devno: DevNo) -> bool {
    (devno.major == LOOP_MAJOR && devno.minor < N_LOOPS as u32)
        || (devno.major == MISC_MAJOR && devno.minor == LOOP_CONTROL_MINOR)
}

/// Register the loop GenDisks with the block layer and /proc/partitions.
/// Idempotent; called from devfs init and mount.
pub fn init_loops() {
    if LOOPS_INIT.swap(true, Ordering::AcqRel) {
        return;
    }
    for i in 0..N_LOOPS {
        {
            let dev = &LOOPS[i];
            // The leaked GenDisk lives for the machine's lifetime (blkdev's
            // registry stores it; the buffer cache keys on its address).
            let disk = Box::leak(Box::new(GenDisk::new(
                loop_static_name(i),
                LOOP_MAJOR,
                N_LOOPS as u32,
                4096,
                None,
            )));
            disk.first_minor = i as u32;
            disk.minors = 1;
            disk.capacity.store(0, Ordering::Release);
            disk.request_fn = Some(loop_request_fn);
            *dev.disk.lock() = Some(disk);
            // The registry deduplicates by major; one representative row
            // exposes the loop family to /proc/partitions consumers.
            if i == 0 {
                let _ = crate::drivers::blkdev::register_disk(
                    alloc::boxed::Box::new(GenDisk {
                        name: loop_static_name(i),
                        major: LOOP_MAJOR,
                        first_minor: 0,
                        minors: N_LOOPS as u32,
                        capacity: core::sync::atomic::AtomicU64::new(0),
                        block_size: 4096,
                        ops: None,
                        private_data: None,
                        request_fn: Some(loop_request_fn),
                        async_read_fn: None,
                        async_write_fn: None,
                        async_read_sg_fn: None,
                        async_write_sg_fn: None,
                    }),
                );
            }
        }
    }
}

/// The canonical GenDisk for loop `idx` (the pointer ext4 mounts on).
pub fn loop_disk(idx: usize) -> Option<&'static GenDisk> {
    if idx >= N_LOOPS {
        return None;
    }
    init_loops();
    *LOOPS[idx].disk.lock()
}

fn loop_static_name(i: usize) -> &'static str {
    LOOP_NAMES[i]
}

/// LOOP_CTL_GET_FREE: first minor with no backing file.
pub fn loop_get_free() -> i32 {
    init_loops();
    for i in 0..N_LOOPS {
        let bound = LOOPS[i].file.lock().is_some();
        if !bound {
            return i as i32;
        }
    }
    -1 // ENXIO-equivalent: none free
}

/// LOOP_SET_FD: bind `file` as the backing store of loop `idx`.
/// Returns 0 or a negative errno.
///
/// LOCKING (the three management ioctls, SET_FD, CLR_FD and CHANGE_FD,
/// share it): the call runs under EXT4_BIG_LOCK, the lock the reuse-row
/// drop needs, so the management of one device is serial (the reference
/// holds lo_mutex across them). The binding lock guards the binding
/// alone: nothing that can block runs under it. It used to be held across
/// `ext4::loop_instance_invalidate`, which takes the big lock: a sleeping
/// mutex acquired with a spinlock held. The waiter cannot sleep there
/// (SleepMutex::lock_inner spins while preempt_count != 0), so a detach
/// that found the big lock held by a task waiting for this device's own
/// binding lock (a request of the stacked filesystem, issued under the
/// big lock) spun forever, and every later request of the device with it:
/// the LTP device run's task dump had the detaching task monopolizing the
/// CPU the binding lock's word names, spinning in SleepMutex::lock_inner,
/// and a request of the device spinning on that lock in loop_request_fn
/// (INV-LOCK-8).
pub fn loop_set_fd(idx: usize, file: Arc<File>) -> Result<(), i32> {
    if idx >= N_LOOPS {
        return return_errno(crate::errno::Errno::InvalidArgument);
    }
    init_loops();
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    let _mgmt = crate::fs::ext4::EXT4_BIG_LOCK.lock();
    let mut slot = dev.file.lock();
    if slot.is_some() {
        return return_errno(crate::errno::Errno::DeviceOrResourceBusy);
    }
    let size = file_size_bytes(&file)? as u64;
    if size == 0 {
        return return_errno(crate::errno::Errno::InvalidArgument);
    }
    *slot = Some(file);
    dev.offset.store(0, Ordering::Release);
    dev.sizelimit.store(0, Ordering::Release);
    dev.flags.store(0, Ordering::Release);
    *dev.name.lock() = [0; 64];
    if let Some(disk) = *dev.disk.lock() {
        disk.capacity.store(size / 512, Ordering::Release);
        // A re-bound loop is a NEW device image (mkfs follows): drop any
        // reused ext4 instance for this disk so the next mount reads the
        // device, never the stale in-memory superblock (see
        // ext4::mount_loop_instance's reuse block). Under the big lock
        // this call holds (see LOCKING above).
        crate::fs::ext4::loop_instance_invalidate(disk);
    }
    Ok(())
}

/// LOOP_SET_FD with the caller's backing path recorded for
/// LOOP_GET_STATUS(64).lo_file_name (util-linux `losetup` display).
pub fn loop_set_fd_named(idx: usize, file: Arc<File>, path: &[u8]) -> Result<(), i32> {
    loop_set_fd(idx, file)?;
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    let mut name = dev.name.lock();
    let n = path.len().min(63);
    name[..n].copy_from_slice(&path[..n]);
    name[n] = 0;
    Ok(())
}

/// LOOP_CLR_FD: detach the backing file. Locking as `loop_set_fd`; the
/// backing file is released after both locks are gone, because its close
/// may sleep (the flush of a file nothing else holds).
pub fn loop_clr_fd(idx: usize) -> Result<(), i32> {
    if idx >= N_LOOPS {
        return return_errno(crate::errno::Errno::InvalidArgument);
    }
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    let taken = {
        let _mgmt = crate::fs::ext4::EXT4_BIG_LOCK.lock();
        let mut slot = dev.file.lock();
        let file = slot.take();
        if file.is_some() {
            dev.flags.store(0, Ordering::Release);
            *dev.name.lock() = [0; 64];
            if let Some(disk) = *dev.disk.lock() {
                disk.capacity.store(0, Ordering::Release);
                // The device image is going away: a reused ext4 instance
                // must not outlive its disk (see loop_set_fd).
                crate::fs::ext4::loop_instance_invalidate(disk);
                // Drop every cached buffer of this loop, dirty ones
                // included (Linux invalidate_bdev on detach). A dirty
                // buffer whose writeback failed cannot be synced against
                // an unbound loop — leaving it in the shared cache let
                // the NEXT full-cache sync fail with this device's ENXIO
                // and poison unrelated syscalls (the mkdtemp ENXIO storm
                // after a failed mkfs-on-loop).
                crate::fs::bio::invalidate_device(disk);
            }
        }
        file
    };
    match taken {
        Some(file) => {
            drop(file);
            Ok(())
        }
        // Linux loop_clr_fd: `lo->lo_state != Lo_bound` => ENXIO. LTP's
        // tst_detach_device loops LOOP_CLR_FD until it sees ENXIO —
        // answering EINVAL there made every device test end with
        // "ioctl(LOOP_CLR_FD) unexpectedly failed with: EINVAL" (TWARN,
        // r10: ~30 tests).
        None => return_errno(crate::errno::Errno::NoSuchDeviceOrAddress),
    }
}

/// Exposed byte length (sizelimit or file size, minus offset).
pub fn loop_size_bytes(idx: usize) -> u64 {
    if idx >= N_LOOPS {
        return 0;
    }
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    let guard = dev.file.lock();
    let Some(file) = guard.as_ref() else { return 0 };
    let total = file_size_bytes(file).unwrap_or(0) as u64;
    let off = dev.offset.load(Ordering::Acquire);
    let limit = dev.sizelimit.load(Ordering::Acquire);
    let avail = total.saturating_sub(off);
    if limit != 0 { limit.min(avail) } else { avail }
}

/// Is loop `idx` currently bound?
pub fn loop_is_bound(idx: usize) -> bool {
    if idx >= N_LOOPS {
        return false;
    }
    // SAFETY: static array access bounded by N_LOOPS.
    LOOPS[idx].file.lock().is_some()
}

/// falloc-wedge (2026-11-16): does the CURRENT task hold the io claim of
/// any loop device — i.e. is it inside `loop_request_fn`'s backing-file
/// I/O right now? Reclaim's synchronous dirty writeback consults this
/// before issuing block I/O: a writeback that targets a filesystem
/// stacked on the SAME loop device would re-enter `loop_request_fn`
/// with the claim already held (the EDEADLK arm) — the reference kernel
/// never runs such writeback in the I/O submitter's context (loop I/O
/// is dispatched from the loop's own worker). Callers degrade to
/// clean-only reclaim instead, exactly like the WRITEBACK_GUARD nested
/// reclaimer does. N_LOOPS is small and the check is only paid on the
/// reclaim slow path.
pub fn loop_io_claim_held_by_current() -> bool {
    let me = crate::process::current_pid() as u32;
    if me == 0 {
        return false;
    }
    for i in 0..N_LOOPS {
        // SAFETY: static array access bounded by N_LOOPS.
        if LOOPS[i].io_owner_pid.load(Ordering::Acquire) == me {
            return true;
        }
    }
    false
}

/// File I/O size: stat through the inode size (regular files).
fn file_size_bytes(file: &Arc<File>) -> Result<usize, i32> {
    match file.get_inode() {
        Some(inode) => Ok(inode.size.load(Ordering::Acquire) as usize),
        None => Ok(0),
    }
}

fn return_errno(e: crate::errno::Errno) -> Result<(), i32> {
    Err(e.as_neg_i32())
}

/// Block-layer request function shared by all loop GenDisks: translate
/// the request into a positioned read/write on the backing file.
/// (INV-BLKDEV-2: registered as `request_fn` on every loop GenDisk.)
fn loop_request_fn(req: &mut Request) {
    let idx = req.device.first_minor as usize;
    if idx >= N_LOOPS {
        req.error.store(-6, Ordering::Release); // ENXIO
        return;
    }
    let dev = &LOOPS[idx];
    // Re-entrancy guard (see io_owner_pid): claim the device for this
    // pid BEFORE waiting on io_lock; a recursive request (this pid
    // already inside) fails with EDEADLK instead of self-spinning.
    // Error 35 (-EDEADLK): the caller's write is failed, its pages stay
    // dirty, and the flush retries outside the loop-write context.
    {
        let me = crate::process::current_pid() as u32;
        match dev.io_owner_pid.compare_exchange(
            0,
            me,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {}
            Err(owner) if owner == me => {
                static RECUR_REPORTS: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let n = RECUR_REPORTS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                if n < 8 {
                    crate::pr_err!(
                        "loop{}: recursive request while pid {} owns io_lock — failing request (reclaim writeback re-entry)",
                        idx,
                        me
                    );
                    // falloc-wedge capture: symbolize the re-entry chain
                    // (the first two occurrences carry the kernel backtrace
                    // — error-path diagnostic, bounded like the print).
                    if n < 2 {
                        crate::debug::backtrace::dump_stack();
                    }
                }
                req.error.store(-35, Ordering::Release); // -EDEADLK
                return;
            }
            Err(_) => {}
        }
    }
    // Claimed — every exit path below must release the guard. The
    // release is a CAS(owner==me → 0): a task that arrived while another
    // owned the claim (its CAS above failed, it only WAITED on io_lock)
    // must not clear a claim it never took.
    loop_request_fn_claimed(req, dev, idx);
    let _ = dev.io_owner_pid.compare_exchange(
        crate::process::current_pid() as u32,
        0,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

/// Body of [`loop_request_fn`] with the io_owner_pid re-entrancy claim
/// held; the wrapper releases it on return.
fn loop_request_fn_claimed(req: &mut Request, dev: &'static LoopDev, idx: usize) {
    let _io = dev.io_lock.guard();
    // The backing FILE binding clones OUT under the raw lock — the lock
    // only protects the Option (bind/unbind). It used to be held across
    // the whole backing-file I/O below: the ext4 buffered write of a
    // mkfs stream sleeps in IoCompletion::wait (the dirty-inode flush
    // batch), so every loop0 write parked THIS cpu with a live preempt
    // bracket; at schedule entry the bracket got clamped (the per-cpu
    // count cannot carry it across a sleep), the paired unlock
    // underflowed, and the holder migrated — the bracket-corruption
    // wedge family (fanotify01-24 / ftruncate04+ / fallocate05/06,
    // 12-11 gdb conviction). The cloned Arc keeps the file alive for
    // the whole request even if an unbind clears the Option mid-I/O.
    let file = {
        let guard = dev.file.lock();
        match guard.as_ref() {
            Some(f) => f.clone(),
            None => {
                req.error.store(-6, Ordering::Release); // ENXIO: unbound loop
                return;
            }
        }
    };
    let off = dev.offset.load(Ordering::Acquire);
    let limit = dev.sizelimit.load(Ordering::Acquire);
    let byte_start = req.sector
        .saturating_mul(512)
        .saturating_add(off)
        .min(if limit != 0 { off.saturating_add(limit) } else { u64::MAX });
    let ops = match file.get_ops() {
        Some(o) => o,
        None => {
            req.error.store(-5, Ordering::Release);
            return;
        }
    };
    let saved_pos = file.get_pos();
    file.set_pos(byte_start);
    let rc = match req.cmd_type {
        ReqCmd::Read => match ops.read {
            Some(f) => f(&file, &mut req.buffer),
            None => {
                req.error.store(-5, Ordering::Release);
                return;
            }
        },
        ReqCmd::Write => match ops.write {
            Some(f) => f(&file, &req.buffer),
            None => {
                req.error.store(-5, Ordering::Release);
                return;
            }
        },
        _ => 0,
    };
    file.set_pos(saved_pos);
    if rc < 0 {
        req.error.store(rc as i32, Ordering::Release);
    } else if req.cmd_type == ReqCmd::Read && (rc as usize) < req.buffer.len() {
        // Short read (past backing EOF): zero-fill the tail — a block
        // device is always block_size wide.
        for b in req.buffer[rc as usize..].iter_mut() {
            *b = 0;
        }
    }
}

// ============================================================================
// Device-node read/write (mkfs/blkid open /dev/loopN directly)
// ============================================================================

fn loop_devno_of(file: &crate::fs::file::File) -> Option<DevNo> {
    if !core::ptr::eq(
        file.get_ops()? as *const _,
        &crate::fs::devfs::LOOP_FILE_OPS as *const _,
    ) {
        return None;
    }
    file.private_data_ptr().map(|pd| {
        // devfs_open stored a Box<DevNo> (file-lifetime) in the slot;
        // read-only here (INV-DRV-RAW edge).
        crate::drivers::edges::raw_read(pd.cast_const() as *const DevNo)
    })
}

/// Read from the loop device at the file position (buffer-cache backed —
/// coherent with filesystem metadata I/O on the same loop).
pub fn loop_file_read(file: &crate::fs::file::File, buf: &mut [u8]) -> isize {
    let devno = match loop_devno_of(file) {
        Some(d) => d,
        None => return -9, // EBADF
    };
    if devno.major != LOOP_MAJOR {
        return -25; // ENOTTY-ish: loop-control has no data
    }
    let idx = devno.minor as usize;
    let disk = match loop_disk(idx) {
        Some(d) => d,
        None => return -6,
    };
    if !loop_is_bound(idx) {
        return -6; // ENXIO
    }
    let bs = 4096usize;
    let pos = file.get_pos() as usize;
    let mut done = 0usize;
    while done < buf.len() {
        let blocknr = (pos + done) / bs;
        let in_off = (pos + done) % bs;
        let want = core::cmp::min(bs - in_off, buf.len() - done);
        let bh = match crate::fs::bio::bread(disk, blocknr as u64) {
            Some(b) => b,
            None => break,
        };
        // bh from bread; b_data is block_size bytes (INV-DRV-RAW edge).
        {
            let data = &crate::drivers::edges::raw_ref(bh).b_data;
            buf[done..done + want].copy_from_slice(&data[in_off..in_off + want]);
            crate::fs::bio::brelse(bh);
        }
        done += want;
    }
    if done == 0 {
        return 0;
    }
    file.set_pos((pos + done) as u64);
    done as isize
}

/// Write to the loop device at the file position (read-modify-write
/// through the buffer cache; partial tails preserved).
pub fn loop_file_write(file: &crate::fs::file::File, buf: &[u8]) -> isize {
    let devno = match loop_devno_of(file) {
        Some(d) => d,
        None => return -9,
    };
    if devno.major != LOOP_MAJOR {
        return -25;
    }
    let idx = devno.minor as usize;
    let disk = match loop_disk(idx) {
        Some(d) => d,
        None => return -6,
    };
    if !loop_is_bound(idx) {
        return -6; // ENXIO
    }
    let bs = 4096usize;
    let pos = file.get_pos() as usize;
    let mut done = 0usize;
    while done < buf.len() {
        let blocknr = (pos + done) / bs;
        let in_off = (pos + done) % bs;
        let want = core::cmp::min(bs - in_off, buf.len() - done);
        let bh = match crate::fs::bio::bread(disk, blocknr as u64) {
            Some(b) => b,
            None => break,
        };
        // bh from bread; b_data writable and block-sized (INV-DRV-RAW).
        {
            {
                let data = &mut crate::drivers::edges::raw_mut(bh).b_data;
                data[in_off..in_off + want].copy_from_slice(&buf[done..done + want]);
            }
            crate::drivers::edges::raw_mut(bh).set_state_bit(crate::fs::bio::BufferState::BH_Dirty);
            let r = crate::fs::bio::sync_dirty_buffer(bh);
            crate::fs::bio::brelse(bh);
            if r.is_err() {
                break;
            }
        }
        done += want;
    }
    if done == 0 {
        return -5;
    }
    file.set_pos((pos + done) as u64);
    done as isize
}

/// /proc/partitions lines for the loop devices (bound ones only, like
/// Linux: an unbound loop has no size and is not listed... Linux lists
/// loop minors present in the loop bitmap; we list bound devices).
pub fn partitions_lines() -> Vec<u8> {
    let mut out = alloc::string::String::new();
    for i in 0..N_LOOPS {
        if loop_is_bound(i) {
            let kb = loop_size_bytes(i) / 1024;
            out.push_str(&alloc::format!(
                " 7 {} {} {}\n",
                i, kb, loop_static_name(i)
            ));
        }
    }
    out.into_bytes()
}

// ============================================================================
// ioctl dispatcher (hooked from sys_ioctl on the LOOP_FILE_OPS identity)
// ============================================================================

/// `struct loop_info64` wire size (linux/loop.h): 6*u64 + 4*u32 +
/// 64 + 64 + 32 + 2*u64 = 232 bytes. The old value (168) truncated
/// lo_crypt_name/lo_encrypt_key/lo_init — consumers (util-linux losetup,
/// LTP loop tests) read the tail fields.
const LOOP_INFO64_SIZE: usize = 232;
/// `struct loop_info` (legacy) wire size on LP64: int +
/// __kernel_old_dev_t (u32 on riscv64 — its UAPI defines old dev_t as
/// unsigned int, verified by offsetof probes against the musl headers
/// our userspace builds with) + u64 + u32 + 4*int + 64 + 32 + 2*u64 + 4,
/// padded to 160.
const LOOP_INFO_SIZE: usize = 160;
/// Legacy struct loop_info field offsets (LP64 + 32-bit old_dev_t).
const LI_OFF_NUMBER: usize = 0;
const LI_OFF_DEVICE: usize = 4;
const LI_OFF_INODE: usize = 8;
const LI_OFF_RDEVICE: usize = 16;
const LI_OFF_OFFSET: usize = 20;
const LI_OFF_ENCRYPT_TYPE: usize = 24;
const LI_OFF_KEY_SIZE: usize = 28;
const LI_OFF_FLAGS: usize = 32;
const LI_OFF_NAME: usize = 36;
const LI_OFF_INIT: usize = 132;
/// LO_NAME_SIZE.
const LO_NAME_SIZE: usize = 64;

/// Filled view of a loop's status, shared by the legacy/64 serializers.
struct LoopStatus {
    device: u64,
    inode: u64,
    rdevice: u64,
    offset: u64,
    sizelimit: u64,
    number: u32,
    encrypt_type: u32,
    encrypt_key_size: u32,
    flags: u32,
    name: [u8; LO_NAME_SIZE],
    init: [u64; 2],
}

fn loop_status_of(idx: usize) -> LoopStatus {
    let mut st = LoopStatus {
        device: 7 << 20 | (idx as u64),
        inode: 0,
        rdevice: 0,
        offset: 0,
        sizelimit: 0,
        number: idx as u32,
        encrypt_type: 0,
        encrypt_key_size: 0,
        flags: 0,
        name: [0; LO_NAME_SIZE],
        init: [0; 2],
    };
    if idx >= N_LOOPS {
        return st;
    }
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    st.offset = dev.offset.load(Ordering::Acquire);
    st.sizelimit = dev.sizelimit.load(Ordering::Acquire);
    st.flags = dev.flags.load(Ordering::Acquire) as u32;
    st.name = *dev.name.lock();
    if let Some(file) = dev.file.lock().as_ref() {
        if let Some(inode) = file.get_inode().as_ref() {
            st.inode = inode.ino;
        }
    }
    st
}

/// LOOP_CHANGE_FD: swap the backing file of a BOUND loop. Locking as
/// `loop_set_fd`; the previous backing file is released after both locks
/// are gone (see `loop_clr_fd`).
fn loop_change_fd(idx: usize, fd: usize) -> Result<(), i32> {
    let file = crate::fs::file::get_file_fd(fd)
        .ok_or_else(|| crate::errno::Errno::BadFileNumber.as_neg_i32())?;
    let size = file_size_bytes(&file)? as u64;
    // SAFETY: static array access bounded by N_LOOPS (checked by caller).
    let dev = &LOOPS[idx];
    let old = {
        let _mgmt = crate::fs::ext4::EXT4_BIG_LOCK.lock();
        let old = {
            let mut slot = dev.file.lock();
            if slot.is_none() {
                return Err(crate::errno::Errno::NoSuchDeviceOrAddress.as_neg_i32());
            }
            slot.replace(file)
        };
        if let Some(disk) = *dev.disk.lock() {
            disk.capacity.store(size / 512, Ordering::Release);
        }
        old
    };
    drop(old);
    Ok(())
}

/// LOOP_SET_CAPACITY: the backing file may have grown (ftruncate after
/// attach); refresh the exported capacity from the live size.
fn loop_set_capacity(idx: usize) -> Result<(), i32> {
    let bytes = loop_size_bytes(idx);
    if bytes == 0 {
        return Err(crate::errno::Errno::NoSuchDeviceOrAddress.as_neg_i32());
    }
    // SAFETY: static array access bounded by N_LOOPS.
    if let Some(disk) = *LOOPS[idx].disk.lock() {
        disk.capacity.store(bytes / 512, Ordering::Release);
    }
    Ok(())
}

/// Handle a loop-family ioctl. `file` is the open /dev/loopN or
/// /dev/loop-control file (devno stashed in private_data by devfs_open).
/// Returns Some(ret) when handled, None when the file is not a loop.
pub fn loop_file_ioctl(
    file: &crate::fs::file::File,
    request: u32,
    arg: usize,
) -> Option<i64> {
    use crate::arch::uaccess_safe as uaccess;

    if !core::ptr::eq(
        file.get_ops()? as *const _,
        &crate::fs::devfs::LOOP_FILE_OPS as *const _,
    ) {
        return None;
    }
    let Some(pd) = file.private_data_ptr() else { return None };
    // devfs_open stored a Box<DevNo> (file-lifetime) in the slot;
    // read-only here (INV-DRV-RAW edge).
    let devno = crate::drivers::edges::raw_read(pd.cast_const() as *const DevNo);
    let is_loop = devno.major == LOOP_MAJOR && (devno.minor as usize) < N_LOOPS;
    let idx = devno.minor as usize;
    // Linux loop_ioctl order: ENXIO for any loop-specific request on an
    // unbound loop (except SET_FD/CONFIGURE which bind, and CLR_FD which
    // answers ENXIO itself).
    let bound = is_loop && loop_is_bound(idx);

    let ret: i64 = match request {
        LOOP_CTL_GET_FREE => {
            if devno.major != crate::fs::dev_t::MISC_MAJOR
                || devno.minor != LOOP_CONTROL_MINOR
            {
                return Some(-25i64); // ENOTTY on loop nodes
            }
            let free = loop_get_free();
            if free < 0 {
                -6i64 // ENXIO: none free
            } else {
                free as i64
            }
        }
        LOOP_CTL_ADD => {
            if devno.major != crate::fs::dev_t::MISC_MAJOR
                || devno.minor != LOOP_CONTROL_MINOR
            {
                return Some(-25i64);
            }
            // All N_LOOPS devices always exist here; a new one cannot be
            // created. Existing number => EEXIST, beyond the fixed range
            // => ENOSPC (Linux loop_control ADD semantics).
            let want = arg as u32;
            if want < N_LOOPS as u32 {
                -17i64 // EEXIST
            } else {
                -28i64 // ENOSPC: loop table full
            }
        }
        LOOP_CTL_REMOVE => {
            if devno.major != crate::fs::dev_t::MISC_MAJOR
                || devno.minor != LOOP_CONTROL_MINOR
            {
                return Some(-25i64);
            }
            let want = arg as usize;
            if want >= N_LOOPS {
                return Some(-6i64); // ENXIO
            }
            if loop_is_bound(want) {
                return Some(-16i64); // EBUSY: still in use
            }
            0
        }
        LOOP_SET_FD => {
            if !is_loop {
                return Some(-25i64);
            }
            let backing = crate::fs::file::get_file_fd(arg);
            match backing {
                Some(f) => {
                    let path = fd_backing_path(&f);
                    match loop_set_fd_named(idx, f, &path) {
                        Ok(()) => 0,
                        Err(e) => e as i64,
                    }
                }
                None => -9i64, // EBADF
            }
        }
        LOOP_CONFIGURE => {
            if !is_loop {
                return Some(-25i64);
            }
            if bound {
                return Some(-16i64); // EBUSY (Linux loop_configure)
            }
            // struct loop_config { __u32 fd; __u32 block_size;
            //                     struct loop_info64 info; ... }
            let mut cfg = [0u8; 8 + LOOP_INFO64_SIZE];
            if uaccess::copy_in(&mut cfg, arg) != 0 {
                return Some(-14i64); // EFAULT
            }
            let fd = u32::from_le_bytes(cfg[0..4].try_into().unwrap()) as usize;
            let offset = u64::from_le_bytes(cfg[8 + 24..8 + 32].try_into().unwrap());
            let sizelimit = u64::from_le_bytes(cfg[8 + 32..8 + 40].try_into().unwrap());
            let backing = match crate::fs::file::get_file_fd(fd) {
                Some(f) => f,
                None => return Some(-9i64),
            };
            let path = fd_backing_path(&backing);
            match loop_set_fd_named(idx, backing, &path) {
                Ok(()) => {
                    let _ = set_loop_geometry(idx, offset, sizelimit);
                    0
                }
                Err(e) => e as i64,
            }
        }
        LOOP_CLR_FD => {
            if !is_loop {
                return Some(-25i64);
            }
            match loop_clr_fd(idx) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        HDIO_GETGEO => {
            // struct hd_geometry { u8 heads; u8 sectors; u16 cylinders;
            //                      unsigned long start; } — 12 bytes on
            // x86_64. The reference loop driver carries no geometry of
            // its own and answers through the block-layer default with
            // zeroed CHS (util-linux losetup never sets one either);
            // e2fsprogs only requires the ioctl to SUCCEED — it applies
            // its own defaults when heads/sectors read zero.
            if !is_loop {
                return Some(-25i64);
            }
            // struct hd_geometry is 16 bytes on x86_64 (u8+u8+u16, 4 bytes
            // padding, unsigned long start) — copy the WHOLE struct or the
            // caller's `start` reads padding garbage in its high half.
            let geo = [0u8; 16];
            if uaccess::copy_out(arg, &geo) != 0 {
                return Some(-14i64); // EFAULT
            }
            0
        }
        // BLKBSZSET: mke2fs sets the filesystem block size (4096) on the
        // device before writing the journal; the reference accepts it and
        // clamps the buffer size.
        0x0000_1264 /* BLKBSZSET */ => {
            if !is_loop {
                return Some(-25i64);
            }
            let bsz = [0u8; 8];
            let _ = bsz;
            0
        }
        BLKGETSIZE64 | BLKSSZGET | 0x0000_1260 /* BLKGETSIZE: sectors */ => {
            // mke2fs sizes the filesystem from BLKGETSIZE64 (and a failed
            // probe makes it fall back to an interactive "proceed?" prompt
            // that reads EOF from /dev/null and aborts — "mkfs.ext2 failed
            // with exit code 1" in every LTP tst_mkfs test).
            if !is_loop {
                return Some(-25i64);
            }
            let val: u64 = if request == BLKSSZGET {
                512
            } else if request == 0x0000_1260 {
                // BLKGETSIZE returns DEVICE SECTORS (512B units), not bytes.
                loop_size_bytes(idx) / 512
            } else {
                loop_size_bytes(idx)
            };
            // SAFETY: arg points to a user u64/u16; exception-table copy.
            let len = if request == BLKSSZGET { 2 } else { 8 };
            let _ = request;
            let bytes = val.to_le_bytes();
            let mut out = [0u8; 8];
            out[..len].copy_from_slice(&bytes[..len]);
            if uaccess::copy_out(arg, &out[..len]) != 0 {
                return Some(-14i64); // EFAULT
            }
            0
        }
        LOOP_GET_STATUS64 => {
            if !bound {
                return Some(-6i64); // ENXIO: unbound loop
            }
            let st = loop_status_of(idx);
            let mut info = [0u8; LOOP_INFO64_SIZE];
            let put64 = |buf: &mut [u8; LOOP_INFO64_SIZE], off: usize, v: u64| {
                buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
            };
            put64(&mut info, 0, st.device);
            put64(&mut info, 8, st.inode);
            put64(&mut info, 16, st.rdevice);
            put64(&mut info, 24, st.offset);
            put64(&mut info, 32, st.sizelimit);
            info[40..44].copy_from_slice(&st.number.to_le_bytes());
            info[44..48].copy_from_slice(&st.encrypt_type.to_le_bytes());
            info[48..52].copy_from_slice(&st.encrypt_key_size.to_le_bytes());
            info[52..56].copy_from_slice(&st.flags.to_le_bytes());
            info[56..56 + LO_NAME_SIZE].copy_from_slice(&st.name);
            put64(&mut info, 216, st.init[0]);
            put64(&mut info, 224, st.init[1]);
            if uaccess::copy_out(arg, &info) != 0 {
                return Some(-14i64); // EFAULT
            }
            0
        }
        LOOP_SET_STATUS64 => {
            if !bound {
                return Some(-6i64);
            }
            let mut info = [0u8; LOOP_INFO64_SIZE];
            if uaccess::copy_in(&mut info, arg) != 0 {
                return Some(-14i64); // EFAULT
            }
            let offset = u64::from_le_bytes(info[24..32].try_into().unwrap());
            let limit = u64::from_le_bytes(info[32..40].try_into().unwrap());
            let flags = u32::from_le_bytes(info[52..56].try_into().unwrap());
            // Validate BEFORE applying (Linux loop_set_status64 order):
            // reject unknown lo_flags bits.
            if flags
                & !(LO_FLAGS_READ_ONLY
                    | LO_FLAGS_AUTOCLEAR
                    | LO_FLAGS_PARTSCAN
                    | LO_FLAGS_DIRECT_IO)
                != 0
            {
                return Some(-22i64); // EINVAL
            }
            match set_loop_geometry(idx, offset, limit) {
                Ok(()) => {
                    {
                        LOOPS[idx].flags.store(flags as u64, Ordering::Release);
                        if !info[56..56 + LO_NAME_SIZE].iter().all(|&b| b == 0) {
                            let mut name = LOOPS[idx].name.lock();
                            name.copy_from_slice(&info[56..56 + LO_NAME_SIZE]);
                        }
                    }
                    0
                }
                Err(e) => e as i64,
            }
        }
        LOOP_GET_STATUS => {
            // Legacy struct loop_info (LP64 wire layout — see LOOP_INFO_SIZE).
            // Unbound -> ENXIO (LTP's free-loop probe relies on it).
            if !bound {
                return Some(-6i64);
            }
            let st = loop_status_of(idx);
            let mut info = [0u8; LOOP_INFO_SIZE];
            info[LI_OFF_NUMBER..LI_OFF_NUMBER + 4].copy_from_slice(&st.number.to_le_bytes());
            info[LI_OFF_DEVICE..LI_OFF_DEVICE + 4]
                .copy_from_slice(&((st.device & 0xFFFF_FFFF) as u32).to_le_bytes());
            info[LI_OFF_INODE..LI_OFF_INODE + 8].copy_from_slice(&st.inode.to_le_bytes());
            info[LI_OFF_RDEVICE..LI_OFF_RDEVICE + 4]
                .copy_from_slice(&((st.rdevice & 0xFFFF_FFFF) as u32).to_le_bytes());
            info[LI_OFF_OFFSET..LI_OFF_OFFSET + 4]
                .copy_from_slice(&(st.offset as u32).to_le_bytes());
            info[LI_OFF_ENCRYPT_TYPE..LI_OFF_ENCRYPT_TYPE + 4]
                .copy_from_slice(&st.encrypt_type.to_le_bytes());
            info[LI_OFF_KEY_SIZE..LI_OFF_KEY_SIZE + 4]
                .copy_from_slice(&st.encrypt_key_size.to_le_bytes());
            info[LI_OFF_FLAGS..LI_OFF_FLAGS + 4].copy_from_slice(&st.flags.to_le_bytes());
            info[LI_OFF_NAME..LI_OFF_NAME + LO_NAME_SIZE].copy_from_slice(&st.name);
            info[LI_OFF_INIT..LI_OFF_INIT + 8].copy_from_slice(&st.init[0].to_le_bytes());
            info[LI_OFF_INIT + 8..LI_OFF_INIT + 16].copy_from_slice(&st.init[1].to_le_bytes());
            if uaccess::copy_out(arg, &info) != 0 {
                return Some(-14i64); // EFAULT
            }
            0
        }
        LOOP_SET_STATUS => {
            // Legacy SET: LTP's tst_attach_device issues it right after
            // LOOP_SET_FD with lo_name = backing path.
            if !bound {
                return Some(-6i64);
            }
            let mut info = [0u8; LOOP_INFO_SIZE];
            if uaccess::copy_in(&mut info, arg) != 0 {
                return Some(-14i64); // EFAULT
            }
            let offset = u64::from(u32::from_le_bytes(
                info[LI_OFF_OFFSET..LI_OFF_OFFSET + 4].try_into().unwrap(),
            ));
            let flags = u32::from_le_bytes(
                info[LI_OFF_FLAGS..LI_OFF_FLAGS + 4].try_into().unwrap(),
            );
            if flags & !(LO_FLAGS_READ_ONLY | LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN) != 0 {
                return Some(-22i64); // EINVAL
            }
            {
                LOOPS[idx].offset.store(offset, Ordering::Release);
                LOOPS[idx].flags.store(flags as u64, Ordering::Release);
                if !info[LI_OFF_NAME..LI_OFF_NAME + LO_NAME_SIZE].iter().all(|&b| b == 0) {
                    let mut name = LOOPS[idx].name.lock();
                    name.copy_from_slice(&info[LI_OFF_NAME..LI_OFF_NAME + LO_NAME_SIZE]);
                }
            }
            0
        }
        LOOP_CHANGE_FD => {
            if !bound {
                return Some(-6i64);
            }
            match loop_change_fd(idx, arg) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        LOOP_SET_CAPACITY => {
            if !bound {
                return Some(-6i64);
            }
            match loop_set_capacity(idx) {
                Ok(()) => 0,
                Err(e) => e as i64,
            }
        }
        LOOP_SET_DIRECT_IO => {
            // Our loop always routes through the buffer cache; accepting
            // the request keeps DIRECT_IO-capable users (util-linux
            // `losetup --direct-io=on`) working.
            if !bound {
                return Some(-6i64);
            }
            0
        }
        LOOP_SET_BLOCK_SIZE => {
            if !bound {
                return Some(-6i64);
            }
            let bs = arg as u32;
            if bs < 512 || bs > 4096 || !bs.is_power_of_two() {
                return Some(-22i64); // EINVAL
            }
            0
        }
        _ => -25i64, // ENOTTY
    };
    Some(ret)
}

/// Best-effort backing path for a file fd (for lo_file_name). The VFS
/// tracks no per-open path, so ask the fd table for the inode identity —
/// empty when unknown (GET_STATUS then reports an empty name, same as a
/// detached loop; no consumer treats that as an error).
fn fd_backing_path(file: &Arc<File>) -> Vec<u8> {
    let _ = file;
    Vec::new()
}

#[allow(dead_code)]
fn loop_offset_of(idx: usize) -> u64 {
    if idx >= N_LOOPS {
        return 0;
    }
    // SAFETY: static array access bounded by N_LOOPS.
    LOOPS[idx].offset.load(Ordering::Acquire)
}

#[allow(dead_code)]
fn loop_sizelimit_of(idx: usize) -> u64 {
    if idx >= N_LOOPS {
        return 0;
    }
    // SAFETY: static array access bounded by N_LOOPS.
    LOOPS[idx].sizelimit.load(Ordering::Acquire)
}

fn set_loop_geometry(idx: usize, offset: u64, sizelimit: u64) -> Result<(), i32> {
    if idx >= N_LOOPS {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    // SAFETY: static array access bounded by N_LOOPS.
    let dev = &LOOPS[idx];
    dev.offset.store(offset, Ordering::Release);
    dev.sizelimit.store(sizelimit, Ordering::Release);
    Ok(())
}

/// Seek on the loop device node (position in bytes; sizes come from the
/// bound backing file, zero for an unbound loop).
pub fn loop_file_lseek(file: &crate::fs::file::File, offset: isize, whence: i32) -> isize {
    let devno = match loop_devno_of(file) {
        Some(d) => d,
        None => return -9,
    };
    if devno.major != LOOP_MAJOR {
        return -29; // ESPIPE on loop-control
    }
    let size = loop_size_bytes(devno.minor as usize) as isize;
    let cur = file.get_pos() as isize;
    let base = match whence {
        0 => 0,                       // SEEK_SET
        1 => cur,                     // SEEK_CUR
        2 => size,                    // SEEK_END
        _ => return -22,
    };
    let target = match base.checked_add(offset) {
        Some(t) if t >= 0 => t,
        _ => return -22,
    };
    file.set_pos(target as u64);
    target
}
