//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! IO-related system calls
//!
//! Includes: read, write,writev, dup, dup2, fcntl, ioctl, flock, pipe2

// Kernel layer policy (docs/architecture/kernel-layers.md):
// the syscall layer is the capsule boundary — validate/translate user
// args at entry (arch::uaccess_safe + access_ok), run on kernel-owned
// types after. This module must stay Safe Rust: the user-memory
// mechanics live in arch/uaccess_safe.rs (Framework), the slice-typed
// dispatch and fd/inode getters live in fs/file.rs.

use super::*;
use core::sync::atomic::Ordering;

/// iovec structure (for writev/readv)
#[repr(C)]
#[derive(Clone, Copy)]
struct Iovec{
    iov_base: *const u8,
    iov_len: usize,
}

/// Maximum byte count for a single read/write style syscall.
/// Matches Linux MAX_RW_COUNT (INT_MAX & PAGE_MASK); larger user requests are
/// truncated instead of driving the kernel heap allocator past its size
/// (alloc failure would panic the kernel). Single definition lives in the
/// arch uaccess layer (review CONS: keep one MAX_RW_COUNT, not two).
pub use crate::arch::uaccess::MAX_RW_COUNT;

/// Kernel staging chunk for read/write syscalls. Bounded so a huge user
/// count can never ask the allocator for more than the kernel heap holds —
/// MAX_RW_COUNT (2GB) still exceeded the 32MB heap and panicked the kernel
/// on `read(fd, buf, 0x4000_0000)` (review SYSA-C1 fix in Wave 2R).
pub const RW_CHUNK: usize = 64 * 1024;

/// Clamp a user-supplied transfer length to MAX_RW_COUNT.
#[inline]
pub fn clamp_rw_count(count: usize) -> usize {
    if count > MAX_RW_COUNT { MAX_RW_COUNT } else { count }
}

// ============================================================================
// Terminal (TTY) state
// ============================================================================
//
// The console terminal's termios/winsize/fg-pgrp state lives in
// fs::tty::console() (a TtyDevice shared with the pty layer). The helpers
// below are thin delegates kept for the console.rs RX-IRQ path (ISIG/echo
// decisions) and legacy callers; pty fds carry their own per-pair TtyDevice.




/// sys_read - Read data from file descriptor
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: buf - destination buffer pointer
/// - args[2]: count - number of bytes to read
///
/// # Returns
/// Returns number of bytes read on success, negative error code on failure
pub fn sys_read(args: SyscallArgs) -> i64 {
    // perf-audit (pa5): EAGAIN-spin census — pa4 proved hilogd.rd_kmsg's
    // 92K reads/s never hit /dev/kmsg and never EOF; the remaining shape
    // is a nonblocking fd returning EAGAIN in a hot loop. Census the
    // (comm, path) of EAGAIN reads once per comm.
    let ret = sys_read_inner(args);
    if (ret == -11 || ret == 0) && crate::debug::syscost::on() {
        if let Some(file) = crate::fs::file::get_file_fd_safe(args[0] as usize) {
            if ret == -11 {
                crate::debug::syscost::note_read_eagain(&file);
            } else {
                // Covers the pipe/ext4 fast paths the generic-loop EOF
                // census never sees (pa5: hilogd.rd_kmsg missing there).
                crate::debug::syscost::note_read_eof(&file);
            }
        }
    }
    // perf-audit (pa10): failing-read census — pa9 showed hilogd.rd_kmsg
    // issuing 15.4M reads/boot that return no data, no EOF, no EAGAIN;
    // the remaining shape is a negative errno, and which one decides
    // kernel-fix vs OH-behavior routing.
    if ret < 0 && ret != -11 {
        crate::debug::syscost::note_read_fail(args[0] as usize, ret);
    }
    ret
}

fn sys_read_inner(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf = args[1] as usize;
    let count = clamp_rw_count(args[2] as usize);

    // Check if buffer address is in valid user space using access_ok
    if !crate::arch::uaccess::access_ok(buf, count) {
        return -errno::EFAULT as i64;
    }

    // Check if count is reasonable
    if count == 0 {
        return 0;
    }

    // fdget fast path (the reference's files_lookup_fd_raw + FDPUT):
    // an unshared fdtable borrows the File with no irq bracket, no rcu
    // section and no refcount RMW — one Acquire slot load. Shared
    // tables (CLONE_FILES threads) take the full get_file (fget).
    match crate::fs::file::get_file_fd_fast(fd) {
        Some(f) => read_file_core(fd, f.file(), buf, count),
        None => -errno::EBADF as i64,
    }
}

/// Leg-52 lever A: post-lookup read core shared by sys_read and sys_readv's
/// loop. readv/writev previously re-resolved the fd PER IOVEC through
/// sys_read/sys_write — one fresh fdtable get_file per iov on the hottest
/// vector paths (perf-report 8.10.22: the 132-144M get_file/boot REST
/// volume decomposes into 2-5x amplification of exactly this shape).
/// `fd` rides along for the dfx census attribution.
///
/// The user window `buf..buf+count` must be access_ok-validated by the
/// caller (same contract the sys_read path had at its lookup point).
/// The logical block size of the disks this port boots from (virtio-blk
/// sectors): what the reference's bdev_logical_block_size answers for
/// them, the unit a direct request is laid out in.
const DIO_BLOCK: usize = 512;

/// Whether a direct read or write of an ext4 file is laid out on the
/// blocks of the device, as the reference's iomap_dio_bio_iter asks: the
/// file position, the count and the buffer at multiples of the logical
/// block size. A request that is not is EINVAL. The staged path used to
/// serve it as plain I/O (LTP diotest4: a read of one byte, a buffer off
/// the boundary). `pos` is where the request starts. A read that starts
/// at or past the end of the file answers 0 before the layout is looked
/// at (__iomap_dio_rw), so it is not refused.
fn direct_io_error(
    file: &crate::fs::file::File,
    reading: bool,
    pos: u64,
    buf: usize,
    count: usize,
) -> Option<i64> {
    let flags = file.flags.load(core::sync::atomic::Ordering::Relaxed);
    if flags & crate::fs::file::FileFlags::O_DIRECT == 0 || count == 0 {
        return None;
    }
    if !file
        .get_ops()
        .is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _))
    {
        return None;
    }
    let size = file.get_inode().map_or(0, |inode| inode.get_size());
    if reading && pos >= size {
        return None;
    }
    // An appending descriptor writes at the end of the file.
    let at = if flags & crate::fs::file::FileFlags::O_APPEND != 0 {
        size as usize
    } else {
        pos as usize
    };
    if !direct_io_layout(at, buf, count) {
        return Some(-(errno::EINVAL as i64));
    }
    None
}

/// Whether where a direct request starts, its buffer and its count are
/// all on block boundaries.
fn direct_io_layout(pos: usize, buf: usize, count: usize) -> bool {
    (pos | buf | count) & (DIO_BLOCK - 1) == 0
}

/// The rule for the entries of a vector (iov_iter_is_aligned): every
/// buffer on a block boundary, the whole as long as a whole number of
/// blocks, and so every entry but the last. An empty vector passes.
pub(crate) fn direct_io_vector_layout(entries: &[(usize, usize)]) -> bool {
    let Some(&(first, _)) = entries.first() else {
        return true;
    };
    let total = entries
        .iter()
        .fold(0usize, |sum, &(_, len)| sum.saturating_add(len));
    direct_io_layout(0, first, total)
        && entries.iter().all(|&(base, _)| direct_io_layout(0, base, 0))
        && entries[..entries.len() - 1]
            .iter()
            .all(|&(_, len)| direct_io_layout(0, 0, len))
}

/// The same for a vector (the reference's iov_iter_is_aligned): every
/// buffer on a block boundary, and every entry but the last as long as a
/// whole number of blocks, so that the whole request is. The entries
/// were validated by the caller; the ones that transfer nothing are
/// skipped.
fn direct_io_vector_error(
    file: &crate::fs::file::File,
    reading: bool,
    pos: u64,
    iov_addr: usize,
    iovcnt: usize,
) -> Option<i64> {
    if file.flags.load(core::sync::atomic::Ordering::Relaxed)
        & crate::fs::file::FileFlags::O_DIRECT
        == 0
    {
        return None;
    }
    let mut entries: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
    for i in 0..iovcnt {
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return Some(-(errno::EFAULT as i64));
        };
        let (base, len) = (iov.iov_base as usize, iov.iov_len);
        if base != 0 && len != 0 {
            entries.push((base, len));
        }
    }
    let &(first_base, _) = entries.first()?;
    let total = entries.iter().fold(0usize, |sum, &(_, len)| sum.saturating_add(len));
    // One direct request over the whole vector: the position and the
    // total length, then the rule for the entries.
    direct_io_error(file, reading, pos, first_base, total)?;
    if direct_io_vector_layout(&entries) {
        None
    } else {
        Some(-(errno::EINVAL as i64))
    }
}

fn read_file_core(fd: usize, file: &crate::fs::file::File, buf: usize, count: usize) -> i64 {
    // One flags load + one ops load classify this fd for every gate
    // and fast path below: the mode/O_PATH checks and the O_DIRECT
    // check each re-loaded file.flags (Relaxed loads are not
    // CSE-able), and each is_X_file() re-read the ops cell — three
    // loads to conclude "none of the above" for a plain file.
    let flags = file.flags.load(core::sync::atomic::Ordering::Relaxed);
    // Linux: reading from an O_WRONLY-only descriptor fails with
    // EBADF (the fd is "not open for reading") — LTP read03.
    if flags & crate::fs::file::FileFlags::O_ACCMODE
        == crate::fs::file::FileFlags::O_WRONLY
    {
        return -errno::EBADF as i64;
    }
    // O_PATH descriptors permit no I/O — the fast paths below
    // bypass File::read's gates (LTP open13).
    if flags & crate::fs::file::FileFlags::O_PATH != 0 {
        return -errno::EBADF as i64;
    }
    let ops = file.get_ops();
    // Pipe fast path: transfer directly user↔ring. The generic
    // staging below costs an alloc + 2 copies per op; on pipes
    // that was ~half the per-syscall time under TCG.
    if ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::pipe::PIPE_OPS as *const _)) {
        let n = crate::fs::pipe::pipe_read_user(&file, buf as *mut u8, count) as i64;
        // perf-audit (pa9): positive-read census — which fd
        // returns the 92K reads/s hilogd.rd_kmsg issues (pa4-8:
        // not /dev/kmsg, not EOF, not EAGAIN).
        if n > 0 {
            crate::debug::syscost::note_read_data(&file, n as usize, fd);
        }
        return n;
    }
    // AF_UNIX fast path (leg 46, ledger 8.10.15): read(2) on a
    // unix socket drains the receive queue directly into the
    // user buffer with an on-stack bounce — no per-call heap
    // staging. Inside a serialized sender/receiver cycle (the
    // same-CPU regime), the generic path's staged alloc +
    // double copy were the kernel-owned share of the 40-44 us
    // cross-process class; the dispatch itself was proven free
    // (p5d control row), so only the staging goes.
    if ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::net::unix::UNIX_SOCKET_OPS as *const _)) {
        // buf was access_ok-validated against count at sys_read entry
        // (same contract as the pipe path).
        let n = crate::net::unix::unix_read_user(&file, buf as *mut u8, count) as i64;
        if n > 0 {
            crate::debug::syscost::note_read_data(&file, n as usize, fd);
        }
        return n;
    }
    // ext4 fast path: page cache → user memory without the
    // staging buffer (O_DIRECT keeps the generic staged path —
    // it serves straight from the block layer).
    if flags & crate::fs::file::FileFlags::O_DIRECT == 0
        && ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _))
    {
        let n = crate::fs::ext4::file::ext4_file_read_user_vfs(&file, buf as *mut u8, count) as i64;
        if n > 0 {
            crate::debug::syscost::note_read_data(&file, n as usize, fd);
        }
        return n;
    }
    // A direct request is laid out on the blocks of the device or it is
    // EINVAL (direct_io_error); the buffered ext4 reads above never come
    // here. The flag is the one loaded above, and the position is read
    // only for a direct descriptor: every other read pays the one test.
    if flags & crate::fs::file::FileFlags::O_DIRECT != 0 {
        if let Some(e) = direct_io_error(file, true, file.get_pos(), buf, count) {
            return e;
        }
    }
    // GUP O_DIRECT fast path (GUP-DIO): large direct reads on ext4 pin
    // the user pages and DMA straight into them — the staging alloc +
    // copyout pair (the +34.5 µs/op term on the 1 MiB direct-read row)
    // is gone. None = not applicable (small, unaligned, no SG) — the
    // staged loop below is untouched.
    if flags & crate::fs::file::FileFlags::O_DIRECT != 0
        && count >= crate::fs::ext4::file::GUP_DIO_READ_MIN
        && buf % 512 == 0
        && ops.is_some_and(|o| {
            core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _)
        })
    {
        if let Some(n) = crate::fs::ext4::file::ext4_file_read_dio_user_vfs(
            file,
            buf as *mut u8,
            count,
        ) {
            if n > 0 {
                crate::debug::syscost::note_read_data(&file, n as usize, fd);
            }
            return n as i64;
        }
    }
    // Small-count stack staging (perf-r3): a 1-byte read (lat_syscall
    // read; every poller's probe read) paid a slab alloc + free pair
    // per call in the chunk loop below — the largest removable cost
    // above the null syscall floor (the fd lookup, the dispatch checks
    // and the device fill together are ~20-30 ns; the staging pair
    // ~30-50 ns). Same semantics as the one-chunk case of the loop:
    // a short/zero result returns immediately; a user-page fault
    // returns EFAULT with no bytes reported (nothing was consumed).
    // The 256-byte zero-init is 4 cache lines of stores — an order of
    // magnitude cheaper than the allocator pair it replaces, and the
    // &mut [u8] contract to the ops layer requires initialized memory.
    const SMALL_STAGE: usize = 256;
    if count <= SMALL_STAGE {
        let mut sbuf = [0u8; SMALL_STAGE];
        let result = file.read_slice(&mut sbuf[..count]);
        if result < 0 {
            return result as i32 as i64;
        }
        if result == 0 {
            crate::debug::syscost::note_read_eof(&file);
            return 0;
        }
        let n = result as usize;
        // buf was access_ok-validated against count at the sys_read
        // entry; exception-table copy.
        let uncopied = crate::arch::uaccess_safe::copy_out(buf, &sbuf[..n]);
        if uncopied > 0 {
            return -errno::EFAULT as i64;
        }
        crate::debug::syscost::note_read_data(&file, n, fd);
        return n as i64;
    }
    // Chunked read (SYSA-C1): stage at most RW_CHUNK at a time so
    // a huge count can never OOM the kernel heap. A short chunk
    // (EOF / pipe drained) ends the loop and returns what we
    // have — pipe reads still return as soon as data exists
    // (pipe capacity 16KB < RW_CHUNK).
    //
    // O_DIRECT ext4 exception (paired-test item 1, 2026-11-17): the
    // batched direct reader inside ext4 coalesces a whole request into
    // multi-block device reads; a 64 KiB chunk cap serialized a 1 MiB
    // direct read into 16 windows. Stage whole MiBs for ext4 O_DIRECT.
    const DIO_STAGE_MAX: usize = 1024 * 1024;
    let stage_cap = if flags & crate::fs::file::FileFlags::O_DIRECT != 0
        && ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _))
    {
        DIO_STAGE_MAX
    } else {
        RW_CHUNK
    };
    //
    // UNINIT staging: the file layer fills exactly the `n`
    // bytes it returns before copy_to_user reads them, so
    // zero-filling the buffer was a 4KB memset per read(2) —
    // measurable on every hot path (file, pipe, tty).
    let mut kernel_buf = crate::fs::file::alloc_staging_buf(count.min(stage_cap));
    let mut total: usize = 0;
    let mut user_ptr = buf;
    let mut remaining = count;
    loop {
        let chunk = remaining.min(stage_cap);
        if chunk == 0 {
            break;
        }
        let result = file.read_slice(&mut kernel_buf[..chunk]);
        if result < 0 {
            if total > 0 {
                crate::debug::syscost::note_read_data(&file, total, fd);
            }
            return if total > 0 { total as i64 } else { result as i32 as i64 };
        }
        if result == 0 {
            // perf-audit (pa4): EOF-spin census — a reader
            // whose fd hit EOF is a spin candidate (pa3:
            // hilogd.rd_kmsg at 92K reads/s never touches
            // /dev/kmsg's counters, so it is looping on some
            // EOF fd). Record (comm, path) once per comm;
            // syscost dumps print the table.
            crate::debug::syscost::note_read_eof(&file);
            break;
        }
        let n = result as usize;
        // user_ptr stays within the access_ok-validated
        // [buf, buf+count) window; exception-table copy.
        let uncopied = crate::arch::uaccess_safe::copy_out(
            user_ptr,
            &kernel_buf[..n],
        );
        if uncopied > 0 {
            return if total > 0 { total as i64 } else { -errno::EFAULT as i64 };
        }
        total += n;
        remaining -= n;
        user_ptr = user_ptr.wrapping_add(n);
        if n < chunk {
            break; // short read: EOF or nothing more available now
        }
    }
    if total > 0 {
        crate::debug::syscost::note_read_data(&file, total, fd);
    }
    total as i64
}

/// sys_pread64 - Read from file descriptor at a given offset
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: buf - destination buffer pointer
/// - args[2]: count - number of bytes to read
/// - args[3]: offset - file offset (signed)
///
/// Staging-window cap for positional rw on ext4 O_DIRECT descriptors
/// (paired-test item 1): the batched direct path inside ext4 amortizes
/// per-call costs (journal bracket, extent resolve, plugged drain) over
/// the whole request, so pread64/pwrite64 stage whole MiBs instead of
/// RW_CHUNK slices. Everything else keeps the 64 KiB bound.
fn pw_stage_cap(file: &crate::fs::file::File, count: usize) -> usize {
    const DIO_STAGE_MAX: usize = 1024 * 1024;
    let _ = count;
    if file.flags.load(core::sync::atomic::Ordering::Relaxed)
        & crate::fs::file::FileFlags::O_DIRECT
        != 0
        && file
            .get_ops()
            .is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _))
    {
        DIO_STAGE_MAX
    } else {
        RW_CHUNK
    }
}

/// # Returns
/// Number of bytes read on success, negative errno on failure
///
/// - RISC-V: 67
pub fn sys_pread64(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf = args[1] as usize;
    let count = clamp_rw_count(args[2] as usize);
    let offset = args[3] as i64;

    // Validate offset
    if offset < 0 {
        return -errno::EINVAL as i64;
    }
    // Check buffer accessibility
    if !crate::arch::uaccess::access_ok(buf, count) {
        return -errno::EFAULT as i64;
    }
    if count == 0 {
        return 0;
    }

    match crate::fs::file::get_file_fd_safe(fd) {
        Some(file) => {
                if let Some(e) = direct_io_error(&file, true, offset as u64, buf, count) {
                    return e;
                }
                // GUP O_DIRECT fast path (GUP-DIO): the pread twin —
                // fio's psync engine exercises exactly this entry.
                // None = staged path below, untouched.
                {
                    let pflags =
                        file.flags.load(core::sync::atomic::Ordering::Relaxed);
                    if pflags & crate::fs::file::FileFlags::O_DIRECT != 0
                        && pflags & crate::fs::file::FileFlags::O_ACCMODE
                            != crate::fs::file::FileFlags::O_WRONLY
                        && pflags & crate::fs::file::FileFlags::O_PATH == 0
                        && count >= crate::fs::ext4::file::GUP_DIO_READ_MIN
                        && buf % 512 == 0
                        && file.get_ops().is_some_and(|o| {
                            core::ptr::eq(
                                o as *const _,
                                &crate::fs::ext4::file::EXT4_FILE_OPS as *const _,
                            )
                        })
                    {
                        if let Some(n) =
                            crate::fs::ext4::file::ext4_file_pread_dio_user_vfs(
                                &file,
                                offset as u64,
                                buf as *mut u8,
                                count,
                            )
                        {
                            return n as i64;
                        }
                    }
                }
                // RACE fix (review批次1): pread must not touch the shared fd
                // position — the old get_pos/set_pos/restore dance corrupted
                // concurrent reads on other threads sharing the fd. Use the
                // position-invariant read_at() instead.
                // Chunked (SYSA-C1): bounded staging buffer, sequential
                // offset advance; short read ends the loop.
                // O_DIRECT ext4 exception (paired-test item 1): the
                // batched direct reader coalesces whole requests; stage
                // MiBs so one pread carries the full request (fio's psync
                // engine preads — the 64 KiB cap serialized a 1 MiB read
                // into 16 windows).
                let stage_cap = pw_stage_cap(&file, count);
                let mut kernel_buf = crate::fs::file::alloc_staging_buf(count.min(stage_cap));
                let mut total: usize = 0;
                let mut err: i32 = 0;
                let mut user_ptr = buf;
                let mut remaining = count;
                let mut cur_off = offset as u64;
                loop {
                    let chunk = remaining.min(stage_cap);
                    if chunk == 0 {
                        break;
                    }
                    let result = file.read_at_slice(cur_off, &mut kernel_buf[..chunk]);
                    if result <= 0 {
                        if result < 0 && total == 0 {
                            err = result as i32;
                        }
                        break;
                    }
                    let n = result as usize;
                    // Within the validated [buf, buf+count) window.
                    let uncopied = crate::arch::uaccess_safe::copy_out(
                        user_ptr,
                        &kernel_buf[..n],
                    );
                    if uncopied > 0 {
                        if total == 0 {
                            err = -errno::EFAULT as i32;
                        }
                        break;
                    }
                    total += n;
                    remaining -= n;
                    user_ptr = user_ptr.wrapping_add(n);
                    cur_off += n as u64;
                    if n < chunk {
                        break;
                    }
                }

                if total > 0 {
                    total as i64
                } else {
                    err as i64
                }
            }
            None => -errno::EBADF as i64,
    }
}

/// sys_write - Write data to file descriptor
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: buf - source buffer pointer
/// - args[2]: count - number of bytes to write
///
/// # Returns
/// Returns number of bytes written on success, negative error code on failure
pub fn sys_write(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf = args[1] as usize;
    let count = clamp_rw_count(args[2] as usize);

    // Check if buffer address is in valid user space using access_ok
    if !crate::arch::uaccess::access_ok(buf, count) {
        return -errno::EFAULT as i64;
    }

    // Check if count is reasonable
    if count == 0 {
        return 0;
    }

    // OH bring-up: dump late-boot services' short writes to OTHER fds
    // (hilog traffic goes to the hilog socket fd — every OH service's
    // diagnostics are invisible on serial without this). Per-PID budget:
    // one early service retrying "GetSystemAbilityManager failed" burned
    // the whole global 4000 budget in ~3999 lines (boot b43) and the
    // graphics services' output stayed invisible.
    if count <= 256
        && fd != 1
        && fd != 2
        && crate::trace::EVENT_WRITETRACE.armed()
    {
        // 512/pid: samgr's runtime HILOGE lines (the SAMStub
        // "PERMISSION DENIED"/"interfaceToken failed" family) arrive after
        // its ~20 init-time frames; the old 48/pid budget cut exactly
        // there and the AddSystemAbility(5100) failure reason stayed
        // invisible (rux:writetrace (retired dfx=writetrace) boots only).
        const WTRACE_PID_MAX: usize = 512;
        const WTRACE_SLOTS: usize = 256;
        static WTRACE_USED: [core::sync::atomic::AtomicU8; WTRACE_SLOTS] =
            [const { core::sync::atomic::AtomicU8::new(0) }; WTRACE_SLOTS];
        static WTRACE_TAG: [core::sync::atomic::AtomicU32; WTRACE_SLOTS] =
            [const { core::sync::atomic::AtomicU32::new(0) }; WTRACE_SLOTS];
        let pid = crate::process::current_pid();
        if pid >= 313 {
            let slot = (pid as usize) % WTRACE_SLOTS;
            let tag = WTRACE_TAG[slot].load(core::sync::atomic::Ordering::Relaxed);
            let used = if tag == pid {
                WTRACE_USED[slot].fetch_add(1, core::sync::atomic::Ordering::Relaxed)
            } else {
                WTRACE_TAG[slot].store(pid, core::sync::atomic::Ordering::Relaxed);
                WTRACE_USED[slot].store(0, core::sync::atomic::Ordering::Relaxed);
                0
            };
            if used < WTRACE_PID_MAX as u8 {
                // 480 bytes: enough to zlib-inflate a hilog frame offline
                // (HiLogAdapter compresses each socket message; 200 cut the
                // stream mid-dictionary and the frames read as pure noise).
                let len = core::cmp::min(count, 480);
                let mut kb = [0u8; 480];
                // buf/count validated by access_ok above.
                let uncopied = crate::arch::uaccess_safe::copy_in(&mut kb[..len], buf);
                if uncopied == 0 {
                    // Hex prefix (exact bytes, first 192) for offline
                    // zlib decoding of compressed hilog frames, plus a
                    // printable render of the whole sample for reading.
                    let mut hexout = alloc::string::String::with_capacity(192 * 2);
                    for &b in kb.iter().take(192) {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        hexout.push(HEX[(b >> 4) as usize] as char);
                        hexout.push(HEX[(b & 0xf) as usize] as char);
                    }
                    let text = kb[..len]
                        .iter()
                        .map(|&b| if b.is_ascii_graphic() || b == b' ' { b } else { b'.' })
                        .collect::<alloc::vec::Vec<u8>>();
                    if let Ok(t) = core::str::from_utf8(&text) {
                        // Skip binary hilog frames: require a mostly-printable
                        // head (text logs start with '<N>[pid=..]' or words).
                        let head: usize = t.as_bytes().iter()
                            .take(32)
                            .filter(|&&b| b.is_ascii_graphic() || b == b' ')
                            .count();
                        if head >= 24 {
                            crate::pr_info!("w pid {} fd {} hx {}: {}", pid, fd, hexout, t);
                        }
                    }
                }
            }
        }
    }


    // fdget fast path (the read twin): unshared fdtable borrows the
    // File with no irq/rcu bracket and no refcount RMW; shared tables
    // take the full get_file (fget). User pointers validated above.
    match crate::fs::file::get_file_fd_fast(fd) {
        Some(f) => write_file_core(fd, f.file(), buf, count),
        None => {
            // childhang lane: the bench hang loses a benchmp control
            // pipe byte to an EBADF on a VALID fd — name the lookup
            // leg at the failure instant (bench-shaped tasks only,
            // budget 8/boot).
            {
                static EBF_N: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if EBF_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                }
            }
            -errno::EBADF as i64
        }
    }
}

/// Leg-52 lever A: post-lookup write core shared by sys_write and
/// sys_writev's stream loop (see read_file_core's note — the old writev
/// paid one fdtable lookup per iovec through sys_write). `fd` rides
/// along for the console fast-path check and the dfx stashes.
///
/// The user window `buf..buf+count` must be access_ok-validated by the
/// caller.
fn write_file_core(fd: usize, file: &crate::fs::file::File, buf: usize, count: usize) -> i64 {
    // One flags load serves both gates (see read_file_core — the
    // Relaxed loads were not CSE-able).
    let flags = file.flags.load(core::sync::atomic::Ordering::Relaxed);
    // Linux: writing to a read-only (O_RDONLY) descriptor fails
    // with EBADF (the fd is "not open for writing") — LTP
    // write03/write04.
    if flags & crate::fs::file::FileFlags::O_ACCMODE
        == crate::fs::file::FileFlags::O_RDONLY
    {
        // childhang lane: name the flags leg — a VALID /dev/null fd
        // (opened O_WRONLY) reading back O_RDONLY here is a flags-field
        // clobber, not a lookup miss (budget 8, bench-shaped only).
        {
            static EBR_N: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            if EBR_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                if let Some(t) = crate::sched::current() {
                    let comm = alloc::string::ToString::to_string(&t.comm_str());
                    if comm.starts_with("lat_") {
                        use crate::console::putchar_no_lock as eput;
                        let mut s = alloc::string::String::new();
                        use core::fmt::Write;
                        let _ = write!(
                            s,
                            "W-EBADF-ROFLAGS pid={} comm='{}' fd={} flags={:#x} file={:#x} fid={} table={:#x} box={:#x} recheck={:#x} slots=[{}]\n",
                            t.pid(),
                            comm,
                            fd,
                            flags,
                            file as *const _ as usize,
                            file.file_id,
                            t.try_fdtable()
                                .map(|tb| tb as *const _ as usize)
                                .unwrap_or(0),
                            {
                                let bx = t.try_fdtable()
                                    .map(|tb| tb.slots_box_base())
                                    .unwrap_or(0);
                                let _ = core::hint::black_box(&bx);
                                bx
                            },
                            {
                                // second read microseconds later — an
                                // oscillating word convicts concurrent
                                // writers (allocator-level overlap).
                                let p = t.try_fdtable()
                                    .and_then(|tb| tb.get_file_borrow(3))
                                    .map(|f| f as *const _ as usize)
                                    .unwrap_or(0);
                                let _ = core::hint::black_box(&p);
                                p
                            },
                            {
                                // childhang: slots[0..8] as file pointers — a
                                // whole box of runner-era values convicts the
                                // zombie-box face (freed-reused-preserved).
                                let mut dump = alloc::string::String::new();
                                use core::fmt::Write as _;
                                if let Some(tb) = t.try_fdtable() {
                                    for k in 0..8usize {
                                        match tb.get_file_borrow(k) {
                                            Some(f) => {
                                                let _ = write!(dump, "{:x},", f as *const _ as usize);
                                            }
                                            None => {
                                                dump.push_str("0,");
                                            }
                                        }
                                    }
                                }
                                dump
                            }
                        );
                        for &c in s.as_bytes() {
                            eput(c);
                        }
                    }
                }
            }
        }
        return -errno::EBADF as i64;
    }
    // O_PATH descriptors permit no I/O (LTP open13).
    if flags & crate::fs::file::FileFlags::O_PATH != 0 {
        return -errno::EBADF as i64;
    }
    // Check if this is the original console (UART) stdout/stderr
    // by checking if the file ops match UART_OPS
    use crate::fs::char_dev::UART_OPS;
    let ops = (*file).get_ops();

    if (fd == 1 || fd == 2) && ops.is_some_and(|o| core::ptr::eq(o, &UART_OPS as *const _)) {
        // Console output: write directly to UART fixmap address
        // Use a small stack buffer to avoid heap allocation
        const CHUNK_SIZE: usize = 256;
        let mut kernel_buf = [0u8; CHUNK_SIZE];
        let mut expand_buf = [0u8; CHUNK_SIZE * 2];
        let mut remaining = count;
        let mut total_written = 0;
        let mut user_ptr = buf;

        while remaining > 0 {
            let to_copy = core::cmp::min(remaining, CHUNK_SIZE);

            let uncopied = crate::arch::uaccess_safe::copy_in(
                &mut kernel_buf[..to_copy],
                user_ptr,
            );

            if uncopied > 0 {
                // Failed to copy some bytes
                if total_written == 0 {
                    return -errno::EFAULT as i64;
                }
                break;
            }

            // \n -> \r\n expansion (the unconditional OPOST translation
            // this fast path has always applied, byte-for-byte), then ONE
            // call into the chunked batched TX path (perf-console: the
            // old inline loop held a single irqsave UART lock across the
            // whole 256-byte chunk and pushed every byte through
            // per-byte putc register traffic — the OH init/hilog boot
            // volume, ~26k prints, rode exactly this loop. Delegating to
            // char_dev::uart_write_kernel keeps the 32-byte
            // lock/cond_resched discipline and the FIFO-burst TX of the
            // shared path.)
            let mut n = 0usize;
            for &b in &kernel_buf[..to_copy] {
                if b == b'\n' {
                    expand_buf[n] = b'\r';
                    n += 1;
                }
                expand_buf[n] = b;
                n += 1;
            }
            let _ = crate::fs::char_dev::uart_write_kernel(&expand_buf[..n]);

            total_written += to_copy;
            remaining -= to_copy;
            user_ptr = user_ptr.wrapping_add(to_copy);
        }
        return total_written as i64;
    }

    // Regular file or redirected output
    // A direct request of an ext4 file is laid out on the blocks of the
    // device or it is EINVAL (direct_io_error). Asked here, ahead of the
    // small-count staging, which would serve one odd byte. The flag is
    // the one loaded above, and the position is read only for a direct
    // descriptor: a write that is not direct pays the one test (Tier 1
    // reads the in-kernel time of a small write).
    if flags & crate::fs::file::FileFlags::O_DIRECT != 0 {
        if let Some(e) = direct_io_error(file, false, file.get_pos(), buf, count) {
            return e;
        }
    }
    // Pipe fast path: transfer directly user↔ring (see the
    // matching branch in sys_read). ops was loaded once above for
    // the UART check — the is_X_file() helpers re-read the cell.
    if ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::pipe::PIPE_OPS as *const _)) {
        return crate::fs::pipe::pipe_write_user(&file, buf as *const u8, count) as i64;
    }
    // AF_UNIX write fast path (perf-ipc): build the segment with the ONE
    // user→kernel copy — the generic staging below paid an alloc + copy
    // here and a SECOND alloc + copy at the segment enqueue
    // (unix_send's data.to_vec()). Bounded at RW_CHUNK (heap discipline:
    // no giant single segment); larger writes keep the generic chunked
    // shape. Semantics identical (EFAULT on a faulting source with
    // nothing sent; blocking/EPIPE per the engine).
    if count <= RW_CHUNK
        && ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::net::unix::UNIX_SOCKET_OPS as *const _))
    {
        return crate::net::unix::unix_write_user(&file, buf as *const u8, count) as i64;
    }
    // Small-count stack staging (perf-r3): same lever as read_file_core —
    // a short write (1 byte to /dev/null, hilog-class records) paid a
    // slab alloc + free pair per call in the chunk loop below. One
    // copy-in, one dispatch, identical error semantics to the loop's
    // first iteration (EFAULT before any side effect; a non-positive
    // write result propagates as-is).
    // (Not taken for plain ext4 buffered writes — the user fast path
    // below serves every size with ONE user→frame copy.)
    const SMALL_STAGE: usize = 256;
    // /dev/null fast path (null sink consumes nothing — the reference's
    // NULL write_iter never touches the user buffer): skip the copy_in
    // AND the staging zero-init entirely. count was access_ok-validated
    // at entry, so the "write" is just the length acceptance.
    if ops.is_some_and(|o| {
        core::ptr::eq(o as *const _, &crate::fs::devfs::NULLDEV_OPS as *const _)
    }) || ops.is_some_and(|o| {
        core::ptr::eq(o as *const _, &crate::fs::devfs::ZERODEV_OPS as *const _)
    }) {
        return count as i64;
    }
    if count <= SMALL_STAGE
        && !ops.is_some_and(|o| {
            core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _)
        })
    {
        let mut sbuf = [0u8; SMALL_STAGE];
        let uncopied =
            crate::arch::uaccess_safe::copy_in(&mut sbuf[..count], buf);
        if uncopied > 0 {
            return -errno::EFAULT as i64;
        }
        let result = file.write_slice(&sbuf[..count]);
        if result <= 0 {
            return result as i32 as i64;
        }
        return result as i64;
    }
    // ext4 buffered fast path (BUFW-2X, the write twin of the read fast
    // path above): bytes go user→page-cache-frame in ONE copy inside the
    // file layer — the generic chunked path below stages the whole
    // request into a kernel buffer first (alloc + copy) and the page
    // cache then copies staging→frame, the double copy the 1 MiB
    // buffered-write row paid 114 µs/op against the reference's 89
    // (DIO-CONC §8). Durability flags (O_SYNC/O_DSYNC/O_DIRECT) keep the
    // generic staged shape. `buf` was access_ok-validated at sys_write
    // entry / per-iovec in writev (same contract as the read twin).
    if flags & (crate::fs::file::FileFlags::O_DIRECT
        | crate::fs::file::FileFlags::O_SYNC
        | crate::fs::file::FileFlags::O_DSYNC)
        == 0
        && ops.is_some_and(|o| {
            core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _)
        })
    {
        return crate::fs::ext4::file::ext4_file_write_user_vfs(
            file,
            buf as *const u8,
            count,
        ) as i64;
    }
    // GUP O_DIRECT fast path (GUP-DIO): plain O_DIRECT writes on ext4
    // pin the user pages and DMA from the frames — no staging copy (the
    // ~56 µs/op copyin term on the 1 MiB direct-write row). O_SYNC /
    // O_DSYNC combinations keep the staged write-through shape. None =
    // not applicable (small, unaligned, pin hole, no SG) — the staged
    // loop below is untouched.
    if flags & crate::fs::file::FileFlags::O_DIRECT != 0
        && flags & (crate::fs::file::FileFlags::O_SYNC
            | crate::fs::file::FileFlags::O_DSYNC)
            == 0
        && count >= crate::fs::ext4::file::GUP_DIO_WRITE_MIN
        && buf % 512 == 0
        && ops.is_some_and(|o| {
            core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _)
        })
    {
        if let Some(n) = crate::fs::ext4::file::ext4_file_write_dio_user_vfs(
            file,
            buf as *const u8,
            count,
        ) {
            return n as i64;
        }
    }
    // Chunked write (SYSA-C1): bounded staging buffer so a huge
    // count cannot OOM the kernel heap; a partial chunk write
    // ends the loop and returns what was accepted (POSIX
    // partial-write semantics).
    //
    // O_DIRECT ext4 exception (paired-test item 1, 2026-11-17): one
    // whole-MiB write call carries the request into ext4's journal
    // bracket ONCE and lets the post-write plugged drain push the whole
    // range as one span (the 64 KiB cap paid 16 brackets + 16 drains
    // per 1 MiB direct write).
    //
    // Buffered ext4 exception (DIO-CONC, 2026-11-17): the same
    // whole-MiB staging for plain buffered writes — the 64 KiB cap
    // split a 1 MiB write into 16 ext4_buffered_write calls, each with
    // its own staging alloc, size-CAS and per-page cache round trips
    // (measured 154 µs/op vs the reference's 88 µs on the pair rig).
    const DIO_STAGE_MAX: usize = 1024 * 1024;
    let stage_cap = if ops.is_some_and(|o| core::ptr::eq(o as *const _, &crate::fs::ext4::file::EXT4_FILE_OPS as *const _))
    {
        DIO_STAGE_MAX
    } else {
        RW_CHUNK
    };
    let mut kernel_buf = crate::fs::file::alloc_staging_buf(count.min(stage_cap));
    let mut total: usize = 0;
    let mut user_ptr = buf;
    let mut remaining = count;
    let mut first_err: i32 = 0;
    loop {
        let chunk = remaining.min(stage_cap);
        if chunk == 0 {
            break;
        }
        let uncopied = crate::arch::uaccess_safe::copy_in(
            &mut kernel_buf[..chunk],
            user_ptr,
        );
        if uncopied > 0 {
            if total == 0 {
                return -errno::EFAULT as i64;
            }
            break;
        }
        let result = file.write_slice(&kernel_buf[..chunk]);
        if result <= 0 {
            if result < 0 && total == 0 {
                first_err = result as i32;
                // 118th EIO hunt (rux:eiotrace (retired dfx=eiotrace)): 'Failed to write event
                // ret -5' from init_hisysevent — name the exact file the
                // write failed on (ops identity + file_id + first bytes),
                // pid + comm, budgeted. Direct console (no printk/console
                // recursion through this very path) with a reentrancy
                // guard; direct prints are release no-ops.
                if first_err == -5
                    && crate::trace::EVENT_EPOLL_DELIVERY.armed()
                {
                    eio_report(fd, file, &kernel_buf[..core::cmp::min(chunk, 24)]);
                }
            }
            break;
        }
        let n = result as usize;
        total += n;
        remaining -= n;
        user_ptr = user_ptr.wrapping_add(n);
        if n < chunk {
            break; // short write: destination full / non-blocking
        }
    }
    if total > 0 {
        total as i64
    } else {
        first_err as i64
    }
}

/// IOV_MAX — Linux's limit on the number of iovec entries per call.
const IOV_MAX: usize = 1024;

/// Validate an iovec array header shared by readv/writev/preadv/pwritev:
/// IOV_MAX bound, overflow-safe size computation, and user-range check.
/// Returns Ok(size) of the array or the (negative errno) error.
fn check_iov_array(iov_addr: usize, iovcnt: usize) -> Result<usize, i64> {
    if iovcnt == 0 {
        return Ok(0);
    }
    if iovcnt > IOV_MAX {
        return Err(-(errno::EINVAL as i64));
    }
    let iov_size = core::mem::size_of::<Iovec>()
        .checked_mul(iovcnt)
        .ok_or(-(errno::EINVAL as i64))?;
    if !crate::arch::uaccess::access_ok(iov_addr, iov_size) {
        return Err(-(errno::EFAULT as i64));
    }
    Ok(iov_size)
}

/// Per-entry iovec verdict shared by the vector syscalls' upfront
/// whole-vector validation (reference rw_copy_check_uvector parity).
/// Returns Some(-errno) to fail the WHOLE call before any transfer, or
/// None when the entry is usable or harmless:
///   - a length whose signed view is negative -> EINVAL (checked
///     before any address test: access_ok on it first misclassifies
///     the case as EFAULT — LTP readv02/writev01 feed iov_len = -1
///     and expect EINVAL)
///   - NULL base with a positive length       -> EFAULT
///   - a base outside user VA (a kernel-range pointer), whatever its
///     length — including 0                  -> EFAULT
/// A zero-length entry with ANY user-range base (NULL included) is
/// harmless and contributes nothing: a total-0 vector is a no-op that
/// returns 0, never EFAULT. This is the round-15 writev decode: musl
/// 1.2.5's vfprintf on an unbuffered stream ends every fprintf with
/// writev(fd, [{staged_buf, 0}, {NULL, 0}], 2) — the old tail
/// ("no iov produced a transfer" => EFAULT) turned that into -EFAULT
/// AFTER the mid-format flush had already delivered the text, the
/// exact EFAULTTRAC nr=66 shape seen on every lmbench usage()-style
/// error path (wvefault probe S2/S2b/S4/S9; reference column: 0).
#[inline]
pub(crate) fn iov_entry_error(base: usize, len: usize) -> Option<i64> {
    if (len as isize) < 0 {
        return Some(-(errno::EINVAL as i64));
    }
    if base == 0 && len > 0 {
        return Some(-(errno::EFAULT as i64));
    }
    if !crate::arch::uaccess::access_ok(base, len) {
        return Some(-(errno::EFAULT as i64));
    }
    None
}

/// Validate every iovec entry BEFORE any transfer. The reference
/// imports the whole vector first (rw_copy_check_uvector), so a bad
/// entry fails the call with NOTHING transferred — our old per-iov
/// lazy validation wrote the iovs preceding the bad one first (probe
/// S5: [{stack,3},{kernel_addr,5}] delivered 3 bytes then EFAULT'd;
/// reference: EFAULT, 0 bytes).
fn validate_iov_entries(iov_addr: usize, iovcnt: usize) -> Option<i64> {
    for i in 0..iovcnt {
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return Some(-(errno::EFAULT as i64));
        };
        if let Some(e) = iov_entry_error(iov.iov_base as usize, iov.iov_len) {
            return Some(e);
        }
    }
    None
}

/// sys_writev - Write multiple buffers to file descriptor
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: iov - pointer to iovec structure array
/// - args[2]: iovcnt - length of iovec array
///
/// # Returns
/// Returns total bytes written on success, negative error code on failure
pub fn sys_writev(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let iov_addr = args[1] as usize;
    let iovcnt = args[2] as usize;

    // IOV_MAX + overflow-safe iovec array validation (review批次1 OVERFLOW)
    if let Err(e) = check_iov_array(iov_addr, iovcnt) {
        return e;
    }

    // Leg-52 lever A: resolve the descriptor ONCE for the whole vector —
    // the old shape paid a fresh get_file for the unix family probe, a
    // second one on the gathered dgram path, and one PER IOVEC through
    // sys_write on the stream path (perf-report 8.10.22). EBADF moves to
    // the head, the errno the first iov's sys_write used to produce.
    // fdtable read only; the Arc is dropped at function exit.
    let file = match crate::fs::file::get_file_fd_safe(fd) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };

    // Whole-vector validation before any transfer (reference import
    // order): a bad entry fails the call with nothing written, and a
    // total-0 vector falls through to return 0 below (probe S2-S6).
    if let Some(e) = validate_iov_entries(iov_addr, iovcnt) {
        return e;
    }
    // A direct vector is checked whole before anything is transferred.
    // The flag first, and the position only for a direct descriptor.
    if file.flags.load(core::sync::atomic::Ordering::Relaxed)
        & crate::fs::file::FileFlags::O_DIRECT
        != 0
    {
        if let Some(e) =
            direct_io_vector_error(&file, false, file.get_pos(), iov_addr, iovcnt)
        {
            return e;
        }
    }

    // Datagram writev must gather (Linux semantics): one writev() on a
    // SOCK_DGRAM/SOCK_SEQPACKET unix socket is ONE datagram built from
    // all iovecs concatenated — never one datagram per iovec. libhilog
    // sends every HilogMsg as writev(header28, tag, content) on its
    // connected DGRAM; the old per-iovec loop delivered three separate
    // datagrams, so hilogd never saw a single well-formed log record
    // (query output stayed empty, and the kernel hilog tap only ever
    // saw orphaned binary headers and bare tag/content fragments).
    // SOCK_STREAM keeps the per-iov loop: a byte stream has no record
    // boundaries, so sequential writes are indistinguishable.
    if let Some((usock, _)) = crate::net::unix::unix_file_of_file(&file) {
        if matches!(
            usock.kind,
            crate::net::unix::UnixKind::Dgram | crate::net::unix::UnixKind::Seqpacket
        ) && iovcnt > 0
        {
            // unixrd probe: outer bracket + outcome counts (libhilog's
            // writev(header, tag, content) storm producer anatomy).
            let ur_t0 = crate::debug::unixrd::now();
            crate::debug::unixrd::bump(&crate::debug::unixrd::WV_N);
            // Bound the gathered datagram like sys_sendmsg does (R7-D4
            // heap discipline; Linux answers an oversized message with
            // EMSGSIZE).
            const GATHER_MAX_TOTAL: usize = RW_CHUNK.saturating_mul(4);
            let mut gathered: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
            // 39th (u2v7 profile): pre-reserve the whole gathered length
            // before the copy loop. The entries were whole-vector
            // validated above; this pass only READS the iovec array
            // again (no copies, no observable change). Without it the
            // per-iov try_reserve_exact in gather_append_user re-grew
            // the Vec per iovec — hilogd's writev(header, tag, content)
            // paid three realloc+memcpy growth rounds per record
            // (UNIXRD-WV gather phase 4.7 us/op).
            for i in 0..iovcnt {
                let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
                    iov_addr + i * core::mem::size_of::<Iovec>(),
                ) else {
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                    return -errno::EFAULT as i64;
                };
                if !iov.iov_base.is_null() && iov.iov_len != 0 {
                    if gathered.try_reserve_exact(iov.iov_len).is_err() {
                        crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                        return -errno::ENOMEM as i64;
                    }
                }
            }
            // Entries were whole-vector validated above; zero-length and
            // NULL-base entries contribute nothing (a total-0 dgram
            // writev is a no-op returning 0, like the reference).
            let ur_t_gather = crate::debug::unixrd::now();
            for i in 0..iovcnt {
                // Read the iovec entry through the exception-table copy.
                let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
                    iov_addr + i * core::mem::size_of::<Iovec>(),
                ) else {
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                    return -errno::EFAULT as i64;
                };
                let base = iov.iov_base as usize;
                let len = iov.iov_len;
                if base == 0 || len == 0 {
                    continue;
                }
                if gathered.len().saturating_add(len) > GATHER_MAX_TOTAL {
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_GATHER_NS, ur_t_gather);
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                    return -errno::EMSGSIZE as i64;
                }
                // perf-ipc: reserve + copy over the reserved window — the
                // old resize(start+len, 0) zero-filled every iov before
                // copy_in overwrote it (hilogd's writev(h28, tag, content)
                // paid a full memset of the record per call).
                if !crate::fs::file::gather_append_user(&mut gathered, base, len) {
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_GATHER_NS, ur_t_gather);
                    crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                    return -errno::EFAULT as i64;
                }
            }
            crate::debug::unixrd::add(&crate::debug::unixrd::WV_GATHER_NS, ur_t_gather);
            crate::debug::unixrd::addb(&crate::debug::unixrd::WV_GATHER_B, gathered.len() as u64);
            if gathered.is_empty() {
                crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                return 0;
            }
            // Leg-52 lever A: write through the file resolved at the head
            // (the gathered buffer is a kernel slice, so the write needs
            // no user copy).
            // O_RDONLY writev fails EBADF like write (write03/04 parity;
            // the stream path below inherits the check from
            // write_file_core, this gathered path needs its own).
            let mode = file.flags.load(core::sync::atomic::Ordering::Relaxed)
                & crate::fs::file::FileFlags::O_ACCMODE;
            if mode == crate::fs::file::FileFlags::O_RDONLY {
                crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
                return -errno::EBADF as i64;
            }
            // perf-ipc: hand the gathered buffer to the unix engine OWNED
            // (write_slice would re-copy it into the segment).
            let ur_t_send = crate::debug::unixrd::now();
            let sent = crate::net::unix::unix_write_slice_owned(&file, gathered) as i64;
            crate::debug::unixrd::add(&crate::debug::unixrd::WV_SEND_NS, ur_t_send);
            if sent < 0 {
                if sent == -11 {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::WV_EA_N);
                } else {
                    crate::debug::unixrd::bump(&crate::debug::unixrd::WV_ERR_N);
                }
            } else {
                crate::debug::unixrd::bump(&crate::debug::unixrd::WV_OK_N);
            }
            crate::debug::unixrd::add(&crate::debug::unixrd::WV_OUTER_NS, ur_t0);
            return sent;
        }
    }

    let mut total_written: isize = 0;

    // Entries were whole-vector validated above (access_ok per entry,
    // before any transfer). Zero-length and NULL-base entries are the
    // harmless shapes the validator lets through — skip them here; a
    // vector of only such entries transfers nothing and returns 0.
    // /dev/kmsg is record-oriented: the whole writev is ONE record (the
    // reference's devkmsg_write consumes one iov_iter). The per-iovec
    // loop below split systemd's kmsg writev(header, ident, pid-suffix,
    // message) into separate ring records and console lines.
    if file
        .get_ops()
        .is_some_and(|o| core::ptr::eq(o as *const _, &crate::printk::KMSG_OPS))
    {
        let mut gathered: alloc::vec::Vec<u8> = alloc::vec::Vec::new();
        for i in 0..iovcnt {
            let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
                iov_addr + i * core::mem::size_of::<Iovec>(),
            ) else {
                return -errno::EFAULT as i64;
            };
            if iov.iov_base.is_null() || iov.iov_len == 0 {
                continue;
            }
            if gathered.len() + iov.iov_len > 4096 {
                return -errno::EINVAL as i64;
            }
            let mut tmp = alloc::vec![0u8; iov.iov_len];
            if crate::arch::uaccess_safe::copy_in(&mut tmp, iov.iov_base as usize) != 0 {
                return -errno::EFAULT as i64;
            }
            gathered.extend_from_slice(&tmp);
        }
        return crate::printk::kmsg_write_buf(&gathered) as i64;
    }

    for i in 0..iovcnt {
        // Read the iovec entry through the exception-table copy.
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return -errno::EFAULT as i64;
        };

        let base = iov.iov_base as usize;
        let len = iov.iov_len;

        // Skip the harmless shapes (validated above).
        if base == 0 || len == 0 {
            continue;
        }

        // Leg-52 lever A: one lookup per writev, not per iovec.
        let result = write_file_core(fd, &file, base, len);

        if result < 0 {
            if total_written == 0 {
                return result;
            }
            break;
        }
        total_written += result as isize;
    }

    total_written as i64
}

/// sys_readv - Read data into multiple buffers
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: iov - pointer to iovec structure array
/// - args[2]: iovcnt - length of iovec array
///
/// # Returns
/// Returns total bytes read on success, negative error code on failure
pub fn sys_readv(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let iov_addr = args[1] as usize;
    let iovcnt = args[2] as usize;

    // IOV_MAX + overflow-safe iovec array validation (review批次1 OVERFLOW)
    if let Err(e) = check_iov_array(iov_addr, iovcnt) {
        return e;
    }

    // Leg-52 lever A: one fdtable lookup per readv (was one per iovec
    // through sys_read). EBADF at the head matches the errno the first
    // iov's sys_read used to produce.
    let file = match crate::fs::file::get_file_fd_safe(fd) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };

    // Whole-vector validation before any transfer (probe S9: a total-0
    // readv returns 0 instead of EFAULT; the reference never blocks on
    // it either).
    if let Some(e) = validate_iov_entries(iov_addr, iovcnt) {
        return e;
    }
    // A direct vector is checked whole before anything is transferred.
    // The flag first, and the position only for a direct descriptor.
    if file.flags.load(core::sync::atomic::Ordering::Relaxed)
        & crate::fs::file::FileFlags::O_DIRECT
        != 0
    {
        if let Some(e) =
            direct_io_vector_error(&file, true, file.get_pos(), iov_addr, iovcnt)
        {
            return e;
        }
    }

    let mut total_read: isize = 0;

    // Entries were whole-vector validated above; the harmless shapes
    // (zero length / NULL base) transfer nothing.
    for i in 0..iovcnt {
        // Read the iovec entry through the exception-table copy.
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return -errno::EFAULT as i64;
        };

        let base = iov.iov_base as usize;
        let len = iov.iov_len;

        // Skip the harmless shapes (validated above).
        if base == 0 || len == 0 {
            continue;
        }

        // Leg-52 lever A: one lookup per readv, not per iovec.
        let result = read_file_core(fd, &file, base, len);

        if result < 0 {
            if total_read == 0 {
                return result;
            }
            break;
        }
        total_read += result as isize;
        if result == 0 {
            break; // EOF
        }
        // Short read: for pipes this means the buffered data was
        // exhausted — return the batch now instead of blocking on the
        // next iov (Linux readv never blocks after a partial
        // fill; review批次1 "readv/writev pipe 一次拿可用").
        if (result as usize) < len {
            break;
        }
    }

    total_read as i64
}

/// sys_dup - Duplicate file descriptor
pub fn sys_dup(args: SyscallArgs) -> i64 {
    let oldfd = args[0] as usize;

    // get_current_fdtable returns a valid fdtable reference for the
    // current task (a safe fn — the old unsafe wrapper was vestigial).
    match crate::sched::get_current_fdtable() {
        Some(fdtable) => match fdtable.dup_fd_strict(oldfd) {
            Ok(newfd) => newfd as i64,
            Err(e) => e as i64,
        },
        None => -errno::EBADF as i64,
    }
}

/// sys_dup2 - Duplicate file descriptor to specified number
pub fn sys_dup2(args: SyscallArgs) -> i64 {
    let oldfd = args[0] as usize;
    let newfd = args[1] as usize;

    // get_current_fdtable returns a valid fdtable reference for the
    // current task (a safe fn — the old unsafe wrapper was vestigial).
    match crate::sched::get_current_fdtable() {
        Some(fdtable) => {
            match fdtable.dup2_fd(oldfd, newfd) {
                Some(fd) => fd as i64,
                None => -errno::EBADF as i64,
            }
        }
        None => -errno::EBADF as i64,
    }
}

/// sys_dup3 - Duplicate file descriptor to specified number with flags
/// Syscall number: 24
pub fn sys_dup3(args: SyscallArgs) -> i64 {
    let oldfd = args[0] as usize;
    let newfd = args[1] as usize;
    let flags = args[2] as u32;

    // dup3 returns EINVAL if oldfd == newfd (unlike dup2)
    if oldfd == newfd {
        return -errno::EINVAL as i64;
    }

    // Only O_CLOEXEC is valid for dup3
    if flags & !(crate::fs::file::FileFlags::O_CLOEXEC) != 0 {
        return -errno::EINVAL as i64;
    }

    // get_current_fdtable returns a valid fdtable reference for the
    // current task (a safe fn — the old unsafe wrapper was vestigial).
    match crate::sched::get_current_fdtable() {
        Some(fdtable) => {
            match fdtable.dup2_fd(oldfd, newfd) {
                Some(fd) => {
                    // dup3 O_CLOEXEC applies to the NEW descriptor only
                    if (flags & crate::fs::file::FileFlags::O_CLOEXEC) != 0 {
                        fdtable.set_fd_cloexec(fd, true);
                    }
                    fd as i64
                }
                None => -errno::EBADF as i64,
            }
        }
        None => -errno::EBADF as i64,
    }
}

/// sys_fcntl - File control
pub fn sys_fcntl(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let cmd = args[1] as usize;
    let arg = args[2] as usize;

    match crate::fs::vfs::file_fcntl(fd, cmd, arg) {
        Ok(result) => result as i64,
        Err(errno) => errno as i64,
    }
}

/// sys_ioctl - IO control
pub fn sys_ioctl(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let request = args[1] as u32;
    let arg = args[2] as usize;

    // Linux fdget() gate: an ioctl on an fd that is not open fails with
    // EBADF before the request is even looked at (LTP sockioctl01 uses
    // fd=1025 with SIOCATMARK and expects EBADF, not ENOTTY).
    if fd < 0 || crate::fs::file::get_file_fd_safe(fd as usize).is_none() {
        return -errno::EBADF as i64;
    }

    // O_PATH descriptors permit no ioctls either (Linux empty-fops; LTP
    // open13: ioctl(FIGETBSZ) on an O_PATH fd is EBADF).
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if file.flags().bits() & crate::fs::file::FileFlags::O_PATH != 0 {
                return -errno::EBADF as i64;
            }
        }
    }

    // Framebuffer ioctls dispatch on the FILE's ops identity (R22-2
    // spirit, minus the fd>=1000 heuristic that only worked for the
    // side-namespace fd range). Arch-generic: /dev/fb0 and its ioctls
    // exist on x86_64 too — the riscv64-only gate made every FBIOGET_*
    // return ENOTTY there, so udesk fell back to a default 640x480 mode
    // and died past-EOF on the resulting wrong-size mapping.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if crate::drivers::gpu::fbdev::is_fb_file(&file) {
                return crate::drivers::gpu::fbdev_ioctl(request, arg) as i64;
            }
        }
    }

    // DRM ioctls (/dev/dri/card0 + renderD128, OH display HDI): dispatch
    // on the File's ops identity (evdev/fbdev pattern). Prime fds
    // (drmPrimeHandleToFD exports) carry their own ops table — only
    // DMA_BUF_IOCTL_SYNC reaches them.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if crate::drivers::drm::is_drm_file(&file) {
                let ret = crate::drivers::drm::drm_ioctl(request, arg);
                // oh-svc T1: name the llvmpipe displaytarget_map failure —
                // the render_service assert (jit_tex->base, lp_setup.c:1072)
                // fires exactly when the kms sw winsys's MAP_DUMB or its
                // node mmap fails inside RS while the same chain works in
                // isolation (glmprobe). Trace the MAP_DUMB requests and
                // every failing drm ioctl. Gated behind rux:ohhunt (retired dfx=ohhunt)
                // (known-gap 4: hunt taps off the hot path by default).
                if crate::trace::EVENT_OHHUNT.armed()
                    && request == 0xc010_64b3
                {
                    // struct drm_mode_map_dumb: handle@0 (read via uaccess;
                    // a bad arg just reports 0 — the trace is diagnostic).
                    // Safe boundary: uaccess_safe::read_user returns None
                    // on a bad arg (the trace reports 0 — diagnostic only).
                    let handle = crate::arch::uaccess_safe::read_user::<u32>(arg)
                        .unwrap_or(0);
                    static MAPDUMB_N: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    let n = MAPDUMB_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n < 64 {
                        crate::pr_warn!(
                            "drm: MAP_DUMB pid={} fd={} handle={:#x} ret={}",
                            crate::process::current_pid(),
                            fd,
                            handle,
                            ret
                        );
                    }
                }
                if ret < 0
                    && crate::trace::EVENT_OHHUNT.armed()
                {
                    static IOCTLFAIL_N: core::sync::atomic::AtomicU32 =
                        core::sync::atomic::AtomicU32::new(0);
                    let n = IOCTLFAIL_N.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    if n < 40 {
                        crate::pr_warn!(
                            "drm: ioctl-fail req={:#x} pid={} fd={} ret={}",
                            request,
                            crate::process::current_pid(),
                            fd,
                            ret
                        );
                    }
                }
                return ret;
            }
            if crate::drivers::drm::is_prime_file(&file) {
                if let Some(ret) = crate::drivers::drm::prime_file_ioctl(&file, request, arg) {
                    return ret;
                }
            }
            // Compose-content oracle: a prime import aimed at a live but
            // non-DRM fd (the sender's fd number leaked through a parcel)
            // fails here with ENOTTY before any DRM code runs — silent
            // userspace-side. Log it; fall through to the generic path.
            crate::drivers::drm::trace_foreign_prime_ioctl(request, fd, 25 /* ENOTTY */);
        } else {
            // fd number closed: EBADF, same silent-userspace effect.
            crate::drivers::drm::trace_foreign_prime_ioctl(request, fd, 9 /* EBADF */);
        }
    }

    // Binder IPC ioctls (BINDER_WRITE_READ etc. on /dev/binder): dispatch
    // on the File's ops identity (evdev/loop pattern). The driver handles
    // its own version/size checks.
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::ipc::binder::binder_file_ioctl(&file, request, arg) {
                return ret;
            }
            // perf-event ioctls (PERF_EVENT_IOC_ENABLE/DISABLE/… on
            // perf_event_open fds): dispatch on the File's ops identity,
            // same pattern as binder.
            if let Some(ret) = crate::perf::perf_file_ioctl(&file, request, arg) {
                return ret;
            }
            // /dev/access_token_id ioctls (OH token registry): dispatch on
            // the File's ops identity, same pattern as binder.
            if let Some(ret) = crate::ipc::access_token::access_token_file_ioctl(&file, request, arg) {
                return ret;
            }
            // The random nodes (/dev/random, /dev/urandom: RNDGETENTCNT and
            // the requests around it), same pattern.
            if let Some(ret) = crate::fs::devfs::rand_file_ioctl(&file, request, arg) {
                return ret;
            }
            // HDF io-service ioctls (/dev/hdf/*): dispatch on the File's
            // ops identity, same pattern as binder.
            if let Some(ret) = crate::drivers::hdf_service::hdf_file_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // Per-fd evdev ioctls (EVIOCG*/EVIOCGBIT/EVIOCGRAB on
    // /dev/input/eventX): dispatch on the File's ops identity. Without
    // this, input-capability queries (EVIOCGBIT above all) failed with
    // ENOTTY and every input stack (xf86-input-evdev/libinput/evtest)
    // aborted its device probe.
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::drivers::input::evdev::evdev_file_ioctl(&file, request, arg)
            {
                return ret;
            }
        }
    }

    // Per-fd terminal ioctls (pty master/slave): dispatch on the File's ops
    // identity. Non-pty files (or pty-unhandled requests like FIONBIO)
    // return None here and fall through to the console-global handling
    // below — the terminal state must follow the fd, not the system.
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::fs::pty::pty_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // VT-layer ioctls (/dev/tty0../dev/ttyN: VT_OPENQRY/ACTIVATE/
    // WAITACTIVE/SETMODE/GETMODE/GETSTATE/RELDISP + the KD_* family —
    // gdm-session-worker's new-vt protocol, Xorg's VT takeover, logind
    // TakeControl): dispatch on the File's ops identity (evdev/pty
    // pattern). Non-VT files or unhandled requests return None.
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::fs::vt::vt_file_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // Loop-family ioctls (LOOP_SET_FD/LOOP_CLR_FD/LOOP_GET_STATUS64/
    // LOOP_CTL_GET_FREE on /dev/loopN and /dev/loop-control): dispatch on
    // the File's ops identity (losetup / LTP tst_acquire_device).
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::drivers::loop_dev::loop_file_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // /dev/watchdog ioctls (WDIOC_KEEPALIVE/SETTIMEOUT/GETTIMEOUT/... —
    // OH watchdog_service init_watchdog.c loop): dispatch on the File's
    // ops identity (evdev/loop pattern). Non-firing softdog.
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::drivers::watchdog::watchdog_file_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // ashmem ioctls (ASHMEM_SET_NAME/SET_SIZE/PIN/UNPIN/GET_PIN_STATUS/...
    // on /dev/ashmem): dispatch on the File's ops identity (OH libc's
    // buffer management; port plan §6 item 2).
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) = crate::drivers::ashmem::ashmem_file_ioctl(&file, request, arg) {
                return ret;
            }
        }
    }

    // access_tokenid ioctls (GET/SET TOKENID/FTOKENID on
    // /dev/access_token_id): dispatch on the File's ops identity (OH ATM;
    // port plan §6 item 3).
    // SAFETY: get_file_fd returns a valid Arc<File> or None.
    if fd >= 0 {
        if let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) {
            if let Some(ret) =
                crate::drivers::access_tokenid::tokenid_file_ioctl(&file, request, arg)
            {
                return ret;
            }
        }
    }

    // FS_IOC_GETFLAGS / FS_IOC_SETFLAGS (chattr flags on regular files
    // and directories). LTP unlink09 marks files IMMUTABLE/APPEND-only
    // and expects unlink(2) to fail EPERM; before this the ioctls
    // answered ENOTTY and the test TBROK'd in setup. Non-regular,
    // non-directory fds keep ENOTTY (Linux file_ioctl gate).
    if request == 0x8008_6601 || request == 0x4008_6602 {
        const FS_IOC_GETFLAGS: u32 = 0x8008_6601;
        use crate::fs::inode::{
            FS_APPEND_FL, FS_FL_USER_MODIFIABLE, FS_FL_USER_VISIBLE, FS_IMMUTABLE_FL,
        };
        // get_file_fd_safe returns a valid Arc<File> or None; the fd
        // existence was already validated above.
        let Some(file) = crate::fs::file::get_file_fd_safe(fd as usize) else {
            return -errno::EBADF as i64;
        };
        let Some(inode) = file.get_inode() else {
            return -errno::ENOTTY as i64;
        };
        if !inode.mode.is_regular_file() && !inode.mode.is_directory() {
            return -errno::ENOTTY as i64;
        }
        if arg == 0 || !crate::arch::uaccess::access_ok(arg, 4) {
            return -errno::EFAULT as i64;
        }
        if request == FS_IOC_GETFLAGS {
            let flags =
                inode.ioc_flags.load(core::sync::atomic::Ordering::Acquire) & FS_FL_USER_VISIBLE;
            // arg validated non-null, 4-byte writable.
            if !crate::arch::uaccess_safe::write_user(arg, flags) {
                return -errno::EFAULT as i64;
            }
            return 0;
        }
        // FS_IOC_SETFLAGS
        // arg validated non-null, 4-byte readable.
        let Some(new_flags) = crate::arch::uaccess_safe::read_user::<u32>(arg) else {
            return -errno::EFAULT as i64;
        };
        if new_flags & !FS_FL_USER_MODIFIABLE != 0 {
            return -errno::EOPNOTSUPP as i64;
        }
        // Owner or CAP_FOWNER (Linux ioctl_setflags).
        let owner_ok = crate::sched::current().map(|t| {
            t.cred().fsuid == inode.uid.load(core::sync::atomic::Ordering::Acquire)
                || crate::security::capable(crate::security::CAP_FOWNER)
        }).unwrap_or(false);
        if !owner_ok {
            return -errno::EACCES as i64;
        }
        let old = inode.ioc_flags.load(core::sync::atomic::Ordering::Acquire);
        if (new_flags ^ old) & (FS_IMMUTABLE_FL | FS_APPEND_FL) != 0
            && !crate::security::capable(crate::security::CAP_LINUX_IMMUTABLE)
        {
            return -errno::EPERM as i64;
        }
        let merged = (old & !FS_FL_USER_MODIFIABLE) | (new_flags & FS_FL_USER_MODIFIABLE);
        inode.ioc_flags.store(merged, core::sync::atomic::Ordering::Release);
        // ext4: persist into the on-disk i_flags so the flags survive an
        // icache eviction (the VFS copy is reseeded from disk at iget).
        // The ops-identity gate and EXT4_BIG_LOCK discipline live in the
        // ext4-owned entry (kernel: fs internals behind a typed fn).
        crate::fs::ext4::inode::persist_ioc_flags(inode, merged);
        return 0;
    }

    // P0-2: interface-management ioctls (SIOCGIFCONF / SIOCGIFADDR /
    // SIOCSIFADDR / SIOCGIFFLAGS / SIOCSIFFLAGS / SIOCGIFHWADDR / ...) —
    // forwarded to the network layer when the fd is a socket (any family).
    if crate::net::netlink::is_if_ioctl(request) {
        // Linux checks the fd BEFORE the request: an ioctl on a nonexistent
        // fd is EBADF, not ENOTTY (LTP sockioctl01 "bad file descriptor").
        let file_opt = if fd >= 0 {
            crate::fs::file::get_file_fd_safe(fd as usize)
        } else {
            None
        };
        if file_opt.is_none() {
            return -errno::EBADF as i64;
        }
        let is_socket = file_opt
            .map(|file| {
                let ops = file.get_ops();
                match ops {
                    Some(ops) => {
                        core::ptr::eq(ops as *const _, &crate::net::socket::SOCKET_OPS as *const _)
                            || core::ptr::eq(
                                ops as *const _,
                                &crate::net::unix::UNIX_SOCKET_OPS as *const _,
                            )
                            || core::ptr::eq(
                                ops as *const _,
                                &crate::net::netlink::NETLINK_OPS as *const _,
                            )
                            || core::ptr::eq(
                                ops as *const _,
                                &crate::net::raw::RAW_OPS as *const _,
                            )
                    }
                    None => false,
                }
            })
            .unwrap_or(false);
        if is_socket {
            return crate::net::netlink::net_if_ioctl(request, arg);
        }
        return -errno::ENOTTY as i64;
    }

    // SIOCATMARK (0x8905) — socket-only, and Linux only wires it for
    // stream sockets: a UDP socket gets ENOTTY (LTP sockioctl01 "ATMARK on
    // UDP"), a non-socket fd gets ENOTTY ("not a socket"), and a bad
    // result pointer is EFAULT ("invalid option buffer" — the arg is an
    // int* written with the at-OOB-mark flag; we never generate urgent
    // data, so the answer is always 0).
    if request == 0x8905 {
        let file_opt = if fd >= 0 {
            crate::fs::file::get_file_fd_safe(fd as usize)
        } else {
            None
        };
        let is_socket = file_opt
            .as_ref()
            .map(|file| {
                let ops = file.get_ops();
                match ops {
                    Some(ops) => {
                        core::ptr::eq(ops as *const _, &crate::net::socket::SOCKET_OPS as *const _)
                            || core::ptr::eq(
                                ops as *const _,
                                &crate::net::unix::UNIX_SOCKET_OPS as *const _,
                            )
                    }
                    None => false,
                }
            })
            .unwrap_or(false);
        if !is_socket {
            return -errno::ENOTTY as i64;
        }
        // TCP socket: report "not at mark". The unix-socket case falls
        // through with 0 too (Linux treats SIOCATMARK as a generic sock
        // op; AF_UNIX has no urgent data either).
        if let Some(file) = file_opt.as_ref() {
            let is_stream = file
                .get_ops()
                .map(|ops| {
                    core::ptr::eq(ops as *const _, &crate::net::socket::SOCKET_OPS as *const _)
                })
                .and_then(|is_inet| {
                    if !is_inet {
                        return Some(true); // AF_UNIX: no datagram distinction
                    }
                    // The socket type carried by the INET socket file
                    // (net-owned typed entry; a file with no installed
                    // private_data counts as stream, as before).
                    Some(
                        crate::net::socket::inet_socket_type(file)
                            .map(|st| st == crate::net::socket::SocketType::Tcp)
                            .unwrap_or(true),
                    )
                })
                .unwrap_or(true);
            if !is_stream {
                return -errno::ENOTTY as i64;
            }
        }
        if arg == 0 || !crate::arch::uaccess::access_ok(arg, 4) {
            return -errno::EFAULT as i64;
        }
        // arg validated non-null with access_ok(4).
        if !crate::arch::uaccess_safe::write_user(arg, 0i32) {
            return -errno::EFAULT as i64;
        }
        return 0;
    }

    // TTY ioctl commands — but only on fds that ARE terminals.
    //
    // This whole block used to run the CONSOLE-GLOBAL tty state for any fd,
    // with no per-fd type check: a PIPE fd answered TCGETS (isatty!) and
    // TIOCGPGRP with success. An interactive shell wired to pipes then took
    // the job-control path forever — observed with dash under fbterm
    // (stdin/stdout/stderr = pipes): isatty(0)=true -> setjobctl ->
    // TIOCGPGRP returned the console's foreign fg_pgrp, kill(-pgrp, SIGTTIN)
    // returned ESRCH, and dash spun in the tcsetpgrp retry loop at 100%
    // CPU, freezing the screen on the banner and starving everything else
    // (syscall trace: kill/ioctl(0x540F)/getpid x N forever).
    // FIONREAD (0x541B) and FIONBIO (0x5421) work on any fd on Linux and
    // stay ungated.
    if matches!(request,
        0x5401..=0x540F | 0x5410 | 0x5413 | 0x5414)
        || (request & 0xFF00) == 0x5400 && !matches!(request, 0x541B | 0x5421)
    {
        match crate::fs::file::get_file_fd_safe(fd as usize) {
            None => return -errno::EBADF as i64,
            Some(file) => {
                if !crate::fs::tty::file_is_tty(&file) {
                    return -errno::ENOTTY as i64;
                }
            }
        }
    }

    match request {
        // TCGETS - Get terminal attributes (0x5401)
        0x5401 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            // Check address validity (kernel-ABI termios = 36 bytes)
            if !crate::arch::uaccess::access_ok(arg, crate::fs::tty::TERMIOS_KERNEL_SIZE) {
                return -errno::EFAULT as i64;
            }
            // Fill termios structure from the shared console tty state
            // (fs::tty — full termios persistence; the c_lflag half is what
            // console.rs consults for ISIG/echo).
            let tio = crate::fs::tty::console().get_termios();
            // Kernel-ABI termios = 36 bytes (c_cc[19]); glibc's tcgetattr
            // stack buffer is exactly that size — the old 52-byte copy
            // smashed its canary (the ls/grep/dpkg abort family).
            let mut termios_buf = [0u8; crate::fs::tty::TERMIOS_KERNEL_SIZE];
            crate::fs::tty::termios_to_kernel_bytes(&tio, &mut termios_buf);

            // Copy to user space with SUM bit properly set
            // (arg validated with access_ok(36) above).
            let uncopied = crate::arch::uaccess_safe::copy_out(arg, &termios_buf);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            0
        }
        // TCSETS, TCSETSW, TCSETSF - Set terminal attributes
        0x5402 | 0x5403 | 0x5404 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            // Check address validity (kernel-ABI termios = 36 bytes)
            if !crate::arch::uaccess::access_ok(arg, crate::fs::tty::TERMIOS_KERNEL_SIZE) {
                return -errno::EFAULT as i64;
            }
            // Read termios structure from user space using copy_in
            // (kernel-ABI 36-byte layout, c_cc[19]).
            // (arg validated with access_ok(36) above.)
            let mut termios_buf = [0u8; crate::fs::tty::TERMIOS_KERNEL_SIZE];
            let uncopied = crate::arch::uaccess_safe::copy_in(&mut termios_buf, arg);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            // Store the full termios into the shared console tty state
            // (console.rs reads the c_lflag half for ISIG/echo decisions).
            let tio = crate::fs::tty::termios_from_kernel_bytes(&termios_buf);
            if request == 0x5404 {
                crate::fs::tty::console().flush_input();
            }
            crate::fs::tty::console().set_termios(tio);
            0
        }
        // TCGETA / TCSETA / TCSETAW / TCSETAF - termio (BSD-style) variants
        0x5405 | 0x5406 | 0x5407 | 0x5408 => {
            let set = request != 0x5405;
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            if !crate::arch::uaccess::access_ok(arg, 17) {
                return -errno::EFAULT as i64;
            }
            let console_tty = crate::fs::tty::console();
            let mut kbuf = [0u8; 17]; // struct termio: 4x u16 + c_line + c_cc[8]
            if set {
                // (arg validated with access_ok(17) above.)
                if crate::arch::uaccess_safe::copy_in(&mut kbuf, arg) > 0 {
                    return -errno::EFAULT as i64;
                }
                let base = console_tty.get_termios();
                let tio = crate::fs::tty::termios_from_termio_bytes(&kbuf, &base);
                if request == 0x5408 {
                    console_tty.flush_input();
                }
                console_tty.set_termios(tio);
            } else {
                let tio = console_tty.get_termios();
                crate::fs::tty::termios_to_termio_bytes(&tio, &mut kbuf);
                // (arg validated with access_ok(17) above.)
                if crate::arch::uaccess_safe::copy_out(arg, &kbuf) > 0 {
                    return -errno::EFAULT as i64;
                }
            }
            0
        }
        // TIOCSCTTY - Make this fd the controlling terminal (0x540E).
        // gdm-session-worker's session child does setsid() then
        // ioctl(STDIN, TIOCSCTTY, 0) — the tty is the session VT.
        // Controlling-terminal bookkeeping (SIGHUP delivery, TTY job
        // control) is not modeled yet; accepting the request matches the
        // observable contract for every current caller (the worker only
        // logs on failure).
        0x540E => 0,
        // TIOCGPGRP - Get foreground process group (0x540F)
        0x540F => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            if !crate::arch::uaccess::access_ok(arg, 4) {
                return -errno::EFAULT as i64;
            }
            let pgid = crate::fs::tty::console().fg_pgrp.load(Ordering::Acquire);
            // No foreground pgrp set on the console: report the caller's
            // own process group (Linux sets fg_pgrp when the session
            // leader acquires the ctty on open; without a ctty model this
            // is the same answer for the first shell). Returning a
            // foreign/zero pgid or ENOTTY makes shell job-control loops
            // spin — mrsh 4c81598 (init shell) burned 100% CPU forever
            // comparing tcgetpgrp to its own pgrp.
            let pgid = if pgid == 0 {
                crate::process::current_pgid()
            } else {
                pgid
            };
            let pgid_bytes = (pgid as u32).to_le_bytes();
            // (arg validated with access_ok(4) above.)
            let uncopied = crate::arch::uaccess_safe::copy_out(arg, &pgid_bytes);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            0
        }
        // TIOCSPGRP - Set foreground process group (0x5410)
        0x5410 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            if !crate::arch::uaccess::access_ok(arg, 4) {
                return -errno::EFAULT as i64;
            }
            let mut pgid_bytes = [0u8; 4];
            // (arg validated with access_ok(4) above.)
            let uncopied = crate::arch::uaccess_safe::copy_in(&mut pgid_bytes, arg);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            let pgid = u32::from_le_bytes(pgid_bytes);
            crate::fs::tty::console()
                .fg_pgrp
                .store(pgid, Ordering::Release);
            0
        }
        // TIOCGWINSZ - Get window size (0x5413)
        0x5413 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            // Check address validity (winsize struct 8 bytes)
            if !crate::arch::uaccess::access_ok(arg, 8) {
                return -errno::EFAULT as i64;
            }

            // Read the shared console tty window size (default 25x80)
            let winsize_buf = crate::fs::tty::console().get_winsize().to_le_bytes();

            // Copy to user space with SUM bit properly set
            // (arg validated with access_ok(8) above.)
            let uncopied = crate::arch::uaccess_safe::copy_out(arg, &winsize_buf);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            0
        }
        // TIOCSWINSZ - Set window size (0x5414)
        0x5414 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            if !crate::arch::uaccess::access_ok(arg, 8) {
                return -errno::EFAULT as i64;
            }
            let mut kbuf = [0u8; 8];
            // (arg validated with access_ok(8) above.)
            if crate::arch::uaccess_safe::copy_in(&mut kbuf, arg) > 0 {
                return -errno::EFAULT as i64;
            }
            let ws = crate::fs::tty::WinSize::from_le_bytes(&kbuf);
            let console_tty = crate::fs::tty::console();
            if console_tty.set_winsize(ws) {
                console_tty.send_sigwinch();
            }
            0
        }
        // FIONREAD - Get readable byte count (0x541B)
        0x541B => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            // Check address validity
            if !crate::arch::uaccess::access_ok(arg, 4) {
                return -errno::EFAULT as i64;
            }
            // Real readable count (review批次1: previously hard-coded 0):
            // pipes report their buffered bytes; netlink sockets report
            // the FRONT datagram's size (Linux SIOCINQ — sd-device-
            // monitor's size-probe fallback); regular files report
            // size - position; other objects report 0.
            // An AF_UNIX socket answers by its own rule (net/unix.rs
            // unix_inq_len), and a listening one with an error, so it is
            // settled before the count below: its file has no inode, and
            // the count's last arm would have answered 0 for it.
            let put = |value: i32| -> i64 {
                let bytes = value.to_le_bytes();
                // (arg validated with access_ok(4) above.)
                if crate::arch::uaccess_safe::copy_out(arg, &bytes) > 0 {
                    return -errno::EFAULT as i64;
                }
                0
            };
            let file = crate::fs::file::get_file_fd_safe(fd as usize);
            if let Some((usock, _)) = file
                .as_ref()
                .and_then(|file| crate::net::unix::unix_file_of_file(file))
            {
                return match crate::net::unix::unix_inq_len(&usock) {
                    Ok(n) => put(n as i32),
                    Err(e) => e as i64,
                };
            }
            let readable: i32 = file
                .map(|file| {
                    if let Some(n) = crate::fs::pipe::pipe_fionread(&file) {
                        n as i32
                    } else if let Some((nlsock, _)) = crate::net::netlink::netlink_file_of_file(&file) {
                        crate::net::netlink::netlink_fionread(&nlsock) as i32
                    } else if let Some(inode) = file.get_inode() {
                        let size = inode.get_size();
                        let pos = file.get_pos();
                        if size > pos { (size - pos) as i32 } else { 0 }
                    } else {
                        0
                    }
                })
                .unwrap_or(0);
            put(readable)
        }
        // FIONBIO - Set/clear O_NONBLOCK (0x5421). Previously swallowed by
        // the generic 0x5400 fallback as fake success — the flag never
        // reached the File, so non-blocking pipes/ttys blocked anyway.
        0x5421 => {
            if arg == 0 {
                return -errno::EFAULT as i64;
            }
            if !crate::arch::uaccess::access_ok(arg, 4) {
                return -errno::EFAULT as i64;
            }
            let mut flag_buf = [0u8; 4];
            // (arg validated with access_ok(4) above.)
            let uncopied = crate::arch::uaccess_safe::copy_in(&mut flag_buf, arg);
            if uncopied > 0 {
                return -errno::EFAULT as i64;
            }
            let on = i32::from_le_bytes(flag_buf) != 0;
            let file = crate::fs::file::get_file_fd_safe(fd as usize);
            match file {
                Some(file) => {
                    use crate::fs::file::FileFlags;
                    let mut bits = file.flags_bits();
                    if on {
                        bits |= FileFlags::O_NONBLOCK;
                    } else {
                        bits &= !FileFlags::O_NONBLOCK;
                    }
                    file.set_flags(FileFlags::new(bits));
                    0
                }
                None => -errno::EBADF as i64,
            }
        }
        // Unhandled 'T' (tty) commands: ENOTTY, exactly like Linux for an
        // ioctl the driver does not implement. The old blanket success
        // here was load-bearing in the worst way: glibc's openpty() takes
        // the TIOCGPTPEER result as an fd NUMBER, so "0" handed it a
        // phantom slave at fd 0 (really the console), and every shell
        // spawned via openpty wired stdio to the wrong file — bash hung
        // silently, dash spun in its tcsetpgrp retry loop. Callers probe
        // ioctls and expect ENOTTY for unsupported ones; fake success
        // corrupts anything that interprets the return value.
        _ if (request & 0xFF00) == 0x5400 => -errno::ENOTTY as i64,
        // Other commands: ENOTTY for every fd — including stdio. Same
        // reasoning: a probing caller must see "not supported", never a
        // fabricated success for an ioctl that did nothing.
        _ => -errno::ENOTTY as i64,
    }
}

/// sys_flock - File lock (BSD semantics, real implementation — P0-5)
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: operation - LOCK_SH/LOCK_EX/LOCK_UN [| LOCK_NB]
///
/// # Returns
/// 0 on success, negative errno on failure
///
/// - RISC-V: 32
///
/// Locks are owned by the open file description (dup'd fds share them,
/// fork copies keep them alive, a second open() of the same path gets an
/// independent, CONFLICTING lock). Released automatically when the last
/// fd of the description closes. Conflicting requests block unless
/// LOCK_NB, in which case -EWOULDBLOCK (-EAGAIN) is returned.
pub fn sys_flock(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let operation = args[1] as i32;

    let file = match crate::fs::file::get_file_fd_safe(fd) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };

    match crate::fs::locks::flock_lock(&file, operation) {
        Ok(()) => 0,
        Err(e) => e.as_neg_i32() as i64, // the one ABI mapping for flock
    }
}

/// sys_pwrite64 - Write to file descriptor at a given offset
///
/// # Arguments
/// - args[0]: fd - file descriptor
/// - args[1]: buf - source buffer pointer
/// - args[2]: count - number of bytes to write
/// - args[3]: offset - file offset (signed)
///
/// # Returns
/// Number of bytes written on success, negative errno on failure
///
/// - RISC-V: 68
pub fn sys_pwrite64(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let buf = args[1] as usize;
    let count = clamp_rw_count(args[2] as usize);
    let offset = args[3] as i64;

    // Validate offset
    if offset < 0 {
        return -errno::EINVAL as i64;
    }
    // Check buffer accessibility
    if !crate::arch::uaccess::access_ok(buf, count) {
        return -errno::EFAULT as i64;
    }
    if count == 0 {
        return 0;
    }

    match crate::fs::file::get_file_fd_safe(fd) {
        Some(file) => {
            if let Some(e) = direct_io_error(&file, false, offset as u64, buf, count) {
                return e;
            }
            // ext4 buffered fast path (BUFW-2X, the pwrite twin of
            // write_file_core's): plain buffered pwrites on ext4 copy
            // user→page-cache-frame directly — the generic loop below
            // stages 64 KiB chunks (a 1 MiB buffered pwrite paid 16
            // staging allocs + 16 copies + a second copy per page in the
            // cache batch). `buf` was access_ok-validated above.
            // An appending descriptor takes the generic way below, where
            // the offset is the end of the file (File::write_at), as the
            // reference resolves it (generic_write_checks, IOCB_APPEND):
            // LTP pwrite04's second pwrite, at offset 0 on a descriptor
            // opened with O_APPEND, extends the file.
            let pflags = file.flags.load(core::sync::atomic::Ordering::Relaxed);
            if pflags & (crate::fs::file::FileFlags::O_DIRECT
                | crate::fs::file::FileFlags::O_SYNC
                | crate::fs::file::FileFlags::O_DSYNC
                | crate::fs::file::FileFlags::O_APPEND)
                == 0
                && file
                    .get_ops()
                    .is_some_and(|o| {
                        core::ptr::eq(
                            o as *const _,
                            &crate::fs::ext4::file::EXT4_FILE_OPS as *const _,
                        )
                    })
            {
                // f_mode + O_PATH gates: same EBADF pair as the staged
                // path's File::write_at wrapper (LTP write03/04, open13).
                if pflags & crate::fs::file::FileFlags::O_ACCMODE
                    == crate::fs::file::FileFlags::O_RDONLY
                {
                    return -errno::EBADF as i64;
                }
                if pflags & crate::fs::file::FileFlags::O_PATH != 0 {
                    return -errno::EBADF as i64;
                }
                return crate::fs::ext4::file::ext4_file_pwrite_user_vfs(
                    &file,
                    offset as u64,
                    buf as *const u8,
                    count,
                ) as i64;
            }
            // GUP O_DIRECT fast path (GUP-DIO): the pwrite twin — fio's
            // psync engine pwrites. Plain O_DIRECT only; None = staged.
            {
                let pflags = file.flags.load(core::sync::atomic::Ordering::Relaxed);
                if pflags & crate::fs::file::FileFlags::O_DIRECT != 0
                    && pflags & (crate::fs::file::FileFlags::O_SYNC
                        | crate::fs::file::FileFlags::O_DSYNC
                        | crate::fs::file::FileFlags::O_APPEND)
                        == 0
                    && pflags & crate::fs::file::FileFlags::O_ACCMODE
                        != crate::fs::file::FileFlags::O_RDONLY
                    && pflags & crate::fs::file::FileFlags::O_PATH == 0
                    && count >= crate::fs::ext4::file::GUP_DIO_WRITE_MIN
                    && buf % 512 == 0
                    && file.get_ops().is_some_and(|o| {
                        core::ptr::eq(
                            o as *const _,
                            &crate::fs::ext4::file::EXT4_FILE_OPS as *const _,
                        )
                    })
                {
                    if let Some(n) =
                        crate::fs::ext4::file::ext4_file_pwrite_dio_user_vfs(
                            &file,
                            offset as u64,
                            buf as *const u8,
                            count,
                        )
                    {
                        return n as i64;
                    }
                }
            }
            // RACE fix (review批次1): use the position-invariant
            // write_at() — the old set_pos/restore dance corrupted the
            // shared fd position under concurrent I/O.
            // Chunked (SYSA-C1): bounded staging, sequential offset
            // advance; partial chunk write ends the loop.
            // O_DIRECT ext4 exception (paired-test item 1): one
            // whole-MiB write call = one journal bracket + one plugged
            // drain per direct pwrite (the 64 KiB cap paid 16 brackets
            // per 1 MiB).
            let stage_cap = pw_stage_cap(&file, count);
            let mut kernel_buf = crate::fs::file::alloc_staging_buf(count.min(stage_cap));
            let mut total: usize = 0;
            let mut err: i32 = 0;
            let mut user_ptr = buf;
            let mut remaining = count;
            let mut cur_off = offset as u64;
            loop {
                let chunk = remaining.min(stage_cap);
                if chunk == 0 {
                    break;
                }
                let uncopied = crate::arch::uaccess_safe::copy_in(
                    &mut kernel_buf[..chunk],
                    user_ptr,
                );
                if uncopied > 0 {
                    if total == 0 {
                        err = -errno::EFAULT as i32;
                    }
                    break;
                }
                let result = file.write_at_slice(cur_off, &kernel_buf[..chunk]);
                if result <= 0 {
                    if result < 0 && total == 0 {
                        err = result as i32;
                    }
                    break;
                }
                let n = result as usize;
                total += n;
                remaining -= n;
                user_ptr = user_ptr.wrapping_add(n);
                cur_off += n as u64;
                if n < chunk {
                    break;
                }
            }

            if total > 0 {
                total as i64
            } else {
                err as i64
            }
        }
        None => -errno::EBADF as i64,
    }
}

/// sys_preadv - Read from file descriptor at a given offset into multiple buffers
///
/// - RISC-V: 69
pub fn sys_preadv(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let iov_addr = args[1] as usize;
    let iovcnt = args[2] as usize;
    // On riscv64 the offset is a single 64-bit register (arg[3]).
    // arg[4] is unused garbage — do NOT combine it into a 128-bit offset.
    let offset = args[3] as u64 as u128;

    // IOV_MAX + overflow-safe iovec array validation (review批次1 OVERFLOW)
    if let Err(e) = check_iov_array(iov_addr, iovcnt) {
        return e;
    }

    if offset > i64::MAX as u128 {
        return -errno::EINVAL as i64;
    }

    // Whole-vector validation before any transfer (rw_copy_check_uvector
    // parity; see iov_entry_error).
    if let Some(e) = validate_iov_entries(iov_addr, iovcnt) {
        return e;
    }
    // A direct vector is checked whole before anything is transferred
    // (one entry alone is checked by the pread that serves it).
    // The flag through a borrow of the descriptor (get_file_fd_fast):
    // a vector that is not direct pays that one load.
    if iovcnt > 1 {
        if let Some(fast) = crate::fs::file::get_file_fd_fast(fd) {
            let file = fast.file();
            if file.flags.load(core::sync::atomic::Ordering::Relaxed)
                & crate::fs::file::FileFlags::O_DIRECT
                != 0
            {
                if let Some(e) =
                    direct_io_vector_error(file, true, offset as u64, iov_addr, iovcnt)
                {
                    return e;
                }
            }
        }
    }

    let mut total_read: isize = 0;
    // Each successive iov reads from the advancing offset (previously every
    // iov re-read the SAME offset — preadv(N iovs) returned N copies).
    let mut cur_off: u64 = offset as u64;

    // Entries were whole-vector validated above; harmless shapes skip.
    for i in 0..iovcnt {
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return -errno::EFAULT as i64;
        };

        let base = iov.iov_base as usize;
        let len = iov.iov_len;
        if base == 0 || len == 0 { continue; }
        let pread_args = [fd as u64, base as u64, len as u64, cur_off, 0, 0];
        let result = sys_pread64(pread_args);
        if result < 0 {
            if total_read == 0 { return result; }
            break;
        }
        cur_off = cur_off.saturating_add(result as u64);
        total_read += result as isize;
        // Short read ends the vector (EOF / pipe drained).
        if (result as usize) < len {
            break;
        }
    }

    total_read as i64
}

/// sys_pwritev - Write to file descriptor at a given offset from multiple buffers
///
/// - RISC-V: 70
pub fn sys_pwritev(args: SyscallArgs) -> i64 {
    let fd = args[0] as usize;
    let iov_addr = args[1] as usize;
    let iovcnt = args[2] as usize;
    // On riscv64 the offset is a single 64-bit register (arg[3]).
    // arg[4] is unused garbage — do NOT combine it into a 128-bit offset.
    let offset = args[3] as u64 as u128;

    // IOV_MAX + overflow-safe iovec array validation (review批次1 OVERFLOW)
    if let Err(e) = check_iov_array(iov_addr, iovcnt) {
        return e;
    }

    if offset > i64::MAX as u128 {
        return -errno::EINVAL as i64;
    }

    // Whole-vector validation before any transfer (rw_copy_check_uvector
    // parity; see iov_entry_error).
    if let Some(e) = validate_iov_entries(iov_addr, iovcnt) {
        return e;
    }
    // A direct vector is checked whole before anything is transferred
    // (one entry alone is checked by the pwrite that serves it).
    // The flag through a borrow of the descriptor (get_file_fd_fast):
    // a vector that is not direct pays that one load.
    if iovcnt > 1 {
        if let Some(fast) = crate::fs::file::get_file_fd_fast(fd) {
            let file = fast.file();
            if file.flags.load(core::sync::atomic::Ordering::Relaxed)
                & crate::fs::file::FileFlags::O_DIRECT
                != 0
            {
                if let Some(e) =
                    direct_io_vector_error(file, false, offset as u64, iov_addr, iovcnt)
                {
                    return e;
                }
            }
        }
    }

    let mut total_written: isize = 0;
    // Successive iovs write at the advancing offset (previously every
    // iov wrote over the SAME offset).
    let mut cur_off: u64 = offset as u64;

    // Entries were whole-vector validated above; harmless shapes skip.
    for i in 0..iovcnt {
        // Read the iovec entry through the exception-table copy.
        let Some(iov) = crate::arch::uaccess_safe::read_user::<Iovec>(
            iov_addr + i * core::mem::size_of::<Iovec>(),
        ) else {
            return -errno::EFAULT as i64;
        };

        let base = iov.iov_base as usize;
        let len = iov.iov_len;
        if base == 0 || len == 0 { continue; }
        let pwrite_args = [fd as u64, base as u64, len as u64, cur_off, 0, 0];
        let result = sys_pwrite64(pwrite_args);
        if result < 0 {
            if total_written == 0 { return result; }
            break;
        }
        cur_off = cur_off.saturating_add(result as u64);
        total_written += result as isize;
        // Short write ends the vector.
        if (result as usize) < len {
            break;
        }
    }

    total_written as i64
}

/// sys_pipe2 - Create pipe with flags
pub fn sys_pipe2(args: SyscallArgs) -> i64 {

    let pipefd = args[0] as usize;
    let flags = args[1] as u32;

    // Check pointer using access_ok
    if pipefd == 0 {
        return -errno::EFAULT as i64;
    }

    if !crate::arch::uaccess::access_ok(pipefd, 8) {  // 2 * sizeof(int)
        return -errno::EFAULT as i64;
    }

    // O_CLOEXEC, O_NONBLOCK and O_DIRECT are valid for pipe2. O_DIRECT
    // (kernel 3.4+) applies to the WRITE end only — it marks packets for
    // future buffer-flag use; Linux rejects anything else with EINVAL.
    const VALID_FLAGS: u32 = crate::fs::file::FileFlags::O_CLOEXEC
        | crate::fs::file::FileFlags::O_NONBLOCK
        | crate::fs::file::FileFlags::O_DIRECT;
    if flags & !VALID_FLAGS != 0 {
        return -errno::EINVAL as i64;
    }

    // Create pipe
    let (mut read_file, mut write_file) = crate::fs::pipe::create_pipe();

    // Set O_NONBLOCK on both ends if requested
    if (flags & crate::fs::file::FileFlags::O_NONBLOCK) != 0 {
        // Use atomic OR to set O_NONBLOCK — no exclusive access needed.
        use core::sync::atomic::Ordering;
        read_file.flags.fetch_or(crate::fs::file::FileFlags::O_NONBLOCK, Ordering::Release);
        write_file.flags.fetch_or(crate::fs::file::FileFlags::O_NONBLOCK, Ordering::Release);
    }
    // O_DIRECT on the write end (LTP pipe2_01 checks F_GETFL shows it).
    if (flags & crate::fs::file::FileFlags::O_DIRECT) != 0 {
        use core::sync::atomic::Ordering;
        write_file.flags.fetch_or(crate::fs::file::FileFlags::O_DIRECT, Ordering::Release);
    }

    // Get current process fdtable
    let fdtable = match crate::sched::get_current_fdtable() {
        Some(ft) => ft,
        None => {
            // The pipe ends were never installed: run their close op or
            // the raw Arc<Pipe> refs (and the 64 KiB ring) leak.
            crate::fs::pipe::abort_pipe_creation(&mut read_file, &mut write_file);
            return -errno::EMFILE as i64;
        }
    };

    // Allocate file descriptors. A failure here must abort the creation
    // through abort_pipe_creation — a bare return drops the Arc<File>s
    // without the pipe close op and leaks a 128 KiB buddy block per call
    // (the s11 fsfuzz heap-exhaustion repro; see abort_uninstalled_end).
    let read_fd = match fdtable.alloc_fd() {
        Some(fd) => fd,
        None => {
            crate::fs::pipe::abort_pipe_creation(&mut read_file, &mut write_file);
            return -errno::EMFILE as i64;
        }
    };

    let write_fd = match fdtable.alloc_fd() {
        Some(fd) => fd,
        None => {
            crate::fs::pipe::abort_pipe_creation(&mut read_file, &mut write_file);
            return -errno::EMFILE as i64;
        }
    };

    // Install files to fdtable
    if fdtable.install_fd(read_fd, read_file.clone()).is_err() {
        // Neither end made it into the table.
        crate::fs::pipe::abort_pipe_creation(&mut read_file, &mut write_file);
        return -errno::EMFILE as i64;
    }
    if fdtable.install_fd(write_fd, write_file.clone()).is_err() {
        // Close read_fd on write_fd install failure. read_fd IS installed:
        // unwind it through the real close path (close_fd runs the op on
        // the last ref); the write end never made it in, so abort it
        // directly — dropping it without the op would leak the Pipe.
        drop(read_file);
        fdtable.close_fd(read_fd as usize);
        crate::fs::pipe::abort_uninstalled_end(&mut write_file);
        return -errno::EMFILE as i64;
    }

    // Set close-on-exec if O_CLOEXEC is set (per-descriptor)
    if (flags & crate::fs::file::FileFlags::O_CLOEXEC) != 0 {
        fdtable.set_fd_cloexec(read_fd, true);
        fdtable.set_fd_cloexec(write_fd, true);
    }

    // Write fd pair to userspace via the exception-table copy (fault-safe)
    let fds: [i32; 2] = [read_fd as i32, write_fd as i32];
    let mut fds_bytes = [0u8; 8];
    fds_bytes[0..4].copy_from_slice(&fds[0].to_le_bytes());
    fds_bytes[4..8].copy_from_slice(&fds[1].to_le_bytes());
    let uncopied = crate::arch::uaccess_safe::copy_out(pipefd, &fds_bytes);
    if uncopied != 0 {
        fdtable.close_fd(read_fd as usize);
        fdtable.close_fd(write_fd as usize);
        return -errno::EFAULT as i64;
    }
    0
}

/// sys_splice - Move data between file descriptors
///
/// # Arguments
/// - args[0]: fd_in - input file descriptor
/// - args[1]: off_in - pointer to offset (NULL = use current)
/// - args[2]: fd_out - output file descriptor
/// - args[3]: off_out - pointer to offset (NULL = use current)
/// - args[4]: len - number of bytes to transfer
/// - args[5]: flags - SPLICE_F_MOVE, SPLICE_F_NONBLOCK, etc.
pub fn sys_splice(args: SyscallArgs) -> i64 {
    let fd_in = args[0] as i32;
    let off_in = args[1] as usize;
    let fd_out = args[2] as i32;
    let off_out = args[3] as usize;
    let len = args[4] as usize;
    let _flags = args[5] as u32;

    if len == 0 { return 0; }

    // The checks run in the reference's order: the two descriptors
    // (EBADF), the two offset words (EFAULT for an address that cannot
    // be read, EINVAL for a negative value), whether the input is open
    // for reading and the output for writing (EBADF), then the rules
    // of the branch that runs.
    let in_file = match crate::fs::file::get_file_fd_safe(fd_in as usize) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };
    let out_file = match crate::fs::file::get_file_fd_safe(fd_out as usize) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };

    // Read the caller-provided offsets through the exception-table copy
    // path — bare dereferences of user pointers fault the kernel (review批次1).
    // A non-NULL offset drives position-invariant I/O and must NOT disturb
    // the fd's own position (Linux semantics).
    let mut in_off: Option<u64> = None;
    if off_in != 0 {
        if !crate::arch::uaccess::access_ok(off_in, 8) {
            return -errno::EFAULT as i64;
        }
        // (off_in validated with access_ok(8) above.)
        let Some(v) = crate::arch::uaccess_safe::read_user::<i64>(off_in) else {
            return -errno::EFAULT as i64;
        };
        if v < 0 { return -errno::EINVAL as i64; }
        in_off = Some(v as u64);
    }
    let mut out_off: Option<u64> = None;
    if off_out != 0 {
        if !crate::arch::uaccess::access_ok(off_out, 8) {
            return -errno::EFAULT as i64;
        }
        // (off_out validated with access_ok(8) above.)
        let Some(v) = crate::arch::uaccess_safe::read_user::<i64>(off_out) else {
            return -errno::EFAULT as i64;
        };
        if v < 0 { return -errno::EINVAL as i64; }
        out_off = Some(v as u64);
    }

    use crate::fs::file::FileFlags;
    // The reference's first check in do_splice(): the input is open for
    // reading and the output for writing. An O_PATH descriptor is open
    // for neither (it carries no access mode).
    let in_readable =
        !in_file.flags().is_writeonly() && in_file.flags().bits() & FileFlags::O_PATH == 0;
    let out_writable =
        !out_file.flags().is_readonly() && out_file.flags().bits() & FileFlags::O_PATH == 0;
    if !in_readable || !out_writable {
        return -errno::EBADF as i64;
    }

    // Offsets already read into kernel memory.
    {
        let ipipe = crate::fs::pipe::pipe_of_file(&in_file);
        let opipe = crate::fs::pipe::pipe_of_file(&out_file);

        // Linux do_splice(): one of the two ends must be a pipe.
        if ipipe.is_some() && opipe.is_some() {
            // pipe → pipe
            if off_in != 0 || off_out != 0 {
                return -errno::ESPIPE as i64;
            }
            if core::ptr::eq(ipipe.unwrap() as *const _, opipe.unwrap() as *const _) {
                return -errno::EINVAL as i64; // splicing to self
            }
            let in_pipe = ipipe.unwrap();
            let mut total = 0usize;
            while total < len {
                let chunk = core::cmp::min(len - total, 4096);
                let mut buf = alloc::vec![0u8; chunk];
                // Consume from the input pipe (File::read carries the
                // blocking/EOF semantics of pipe_file_read).
                let n = in_file.read_slice(&mut buf[..chunk]);
                if n <= 0 {
                    if n < 0 && total == 0 { return n as i64; }
                    break;
                }
                // Publish ALL of it into the output pipe (pipe_file_write
                // blocks until written; EPIPE propagates).
                let mut w = 0usize;
                while w < n as usize {
                    let r = out_file.write_slice(&buf[w..n as usize]);
                    if r <= 0 {
                        if r < 0 && total == 0 && w == 0 { return r as i64; }
                        // Reader died mid-transfer: report what moved.
                        return writeback_and_return(
                            off_in, in_off, off_out, out_off, total as i64,
                        );
                    }
                    w += r as usize;
                }
                total += n as usize;
                // Linux splice_pipe_to_pipe moves whatever the input pipe
                // holds and RETURNS once it is momentarily empty — it never
                // waits for the producer to refill toward the full len.
                // Blocking here hangs a splice whose len exceeds the pipe
                // content with the writer fd still open.
                if in_pipe.fill_bytes() == 0 {
                    break;
                }
            }
            return writeback_and_return(off_in, in_off, off_out, out_off, total as i64);
        }

        if let Some(in_pipe) = ipipe {
            // pipe → file (the reference's ipipe branch).
            if off_in != 0 {
                return -errno::ESPIPE as i64;
            }
            if out_file.flags().bits() & FileFlags::O_APPEND != 0 {
                return -errno::EINVAL as i64;
            }
            // The reference's do_splice_from(): a file whose operations
            // have no splice_write is refused here, before the pipe is
            // read for data. Checked only by the write that follows, an
            // epoll or eventfd descriptor as the target left the caller
            // waiting on an empty pipe (LTP splice07).
            if !out_file.get_ops().is_some_and(|ops| ops.splice_write) {
                return -errno::EINVAL as i64;
            }
            let mut total = 0usize;
            while total < len {
                let chunk = core::cmp::min(len - total, 8192);
                let mut buf = alloc::vec![0u8; chunk];
                let n = in_file.read_slice(&mut buf[..chunk]);
                if n <= 0 {
                    if n < 0 && total == 0 { return n as i64; }
                    break; // EOF
                }
                let n = n as usize;
                let mut written = 0usize;
                while written < n {
                    let w = match out_off {
                        Some(off) => out_file.write_at_slice(off + total as u64 + written as u64,
                                                       &buf[written..n]),
                        None => out_file.write_slice(&buf[written..n]),
                    };
                    if w <= 0 {
                        if total + written > 0 {
                            return writeback_and_return(
                                off_in, in_off, off_out,
                                out_off.map(|o| o + total as u64 + written as u64),
                                (total + written) as i64);
                        }
                        return w as i64;
                    }
                    written += w as usize;
                }
                total += written;
                // Linux __splice_from_pipe returns num_spliced as soon as
                // the pipe is momentarily empty (empty + num_spliced>0 →
                // return); it does NOT sleep to fill the caller's len.
                // Without this check the next read_slice blocks on the
                // open-but-empty pipe forever (splice06 case 2: 4 bytes
                // in the pipe, len=100, writer still open).
                if in_pipe.fill_bytes() == 0 {
                    break;
                }
            }
            return writeback_and_return(
                off_in, in_off, off_out,
                out_off.map(|o| o + total as u64),
                total as i64,
            );
        }

        if let Some(_pipe) = opipe {
            // file → pipe (the reference's opipe branch).
            if off_out != 0 {
                return -errno::ESPIPE as i64;
            }
            // The reference's vfs_splice_read(): a file whose operations
            // have no splice_read is refused before anything is read
            // from it. An inotify, timerfd or eventfd descriptor read
            // directly waits for what the caller cannot supply (LTP
            // splice07 hung on inotify). Sockets stay refused: their
            // read path is not a splice_read (sock_no_splice_read →
            // EINVAL; a blocking read of an empty socket hung the
            // fd-matrix sweep).
            if !in_file.get_ops().is_some_and(|ops| ops.splice_read) {
                return -errno::EINVAL as i64;
            }
            let mut total = 0usize;
            while total < len {
                let chunk = core::cmp::min(len - total, 8192);
                let mut buf = alloc::vec![0u8; chunk];
                let n = match in_off {
                    Some(off) => in_file.read_at_slice(off, &mut buf[..chunk]),
                    None => in_file.read_slice(&mut buf[..chunk]),
                };
                if n <= 0 {
                    if n < 0 && total == 0 { return n as i64; }
                    break; // EOF on source
                }
                let n = n as usize;
                let mut written = 0usize;
                while written < n {
                    let w = out_file.write_slice(&buf[written..n]);
                    if w <= 0 {
                        if total + written > 0 {
                            return writeback_and_return(
                                off_in, in_off, off_out, out_off,
                                (total + written) as i64);
                        }
                        return w as i64;
                    }
                    written += w as usize;
                }
                in_off = in_off.map(|o| o + n as u64);
                total += written;
            }
            return writeback_and_return(off_in, in_off, off_out, out_off, total as i64);
        }

        // Neither end is a pipe.
        -errno::EINVAL as i64
    }
}

/// Publish the consumed offsets (splice off_in/off_out contract) and return
/// the byte count. Both addresses were access_ok(8)-validated by the caller
/// before any copy; the stores go through the exception-table copy, so a
/// racing unmap surfaces as EFAULT, never a kernel fault.
fn writeback_and_return(
    off_in: usize,
    in_off: Option<u64>,
    off_out: usize,
    out_off: Option<u64>,
    ret: i64,
) -> i64 {
    if off_in != 0 {
        if let Some(off) = in_off {
            if crate::arch::uaccess_safe::copy_out(off_in, &(off as i64).to_le_bytes()) > 0 {
                return -errno::EFAULT as i64;
            }
        }
    }
    if off_out != 0 {
        if let Some(off) = out_off {
            if crate::arch::uaccess_safe::copy_out(off_out, &(off as i64).to_le_bytes()) > 0 {
                return -errno::EFAULT as i64;
            }
        }
    }
    ret
}

/// sys_tee - Duplicate pipe content into another pipe without consuming
///
/// Contract (tee(2)): fd_in and fd_out must both refer to pipes (EINVAL
/// otherwise, LTP tee02), and must not be two ends of the SAME pipe
/// (EINVAL). Up to len bytes are duplicated from fd_in's ring into
/// fd_out's ring; the source bytes stay readable. SPLICE_F_NONBLOCK
/// (0x2) makes an empty source EAGAIN instead of a 0-return; unknown
/// flags are EINVAL.
///
/// # Arguments
/// - args[0]: fd_in - input pipe fd
/// - args[1]: fd_out - output pipe fd
/// - args[2]: len - number of bytes to copy
/// - args[3]: flags - SPLICE_F_* flags
pub fn sys_tee(args: SyscallArgs) -> i64 {
    let fd_in = args[0] as i32;
    let fd_out = args[1] as i32;
    let len = args[2] as usize;
    let flags = args[3] as u32;

    const SPLICE_F_MOVE: u32 = 1;
    const SPLICE_F_NONBLOCK: u32 = 2;
    const SPLICE_F_MORE: u32 = 4;
    const SPLICE_F_GIFT: u32 = 8;
    if flags & !(SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_MORE | SPLICE_F_GIFT) != 0 {
        return -errno::EINVAL as i64;
    }

    // get_file_fd_safe returns valid File references for the fds.
    {
        let in_file = match crate::fs::file::get_file_fd_safe(fd_in as usize) {
            Some(f) => f,
            None => return -errno::EBADF as i64,
        };
        let out_file = match crate::fs::file::get_file_fd_safe(fd_out as usize) {
            Some(f) => f,
            None => return -errno::EBADF as i64,
        };

        let ipipe = crate::fs::pipe::pipe_of_file(&in_file);
        let opipe = crate::fs::pipe::pipe_of_file(&out_file);

        // Both ends must be pipes (tee02: file fd on either side EINVAL).
        let (src, dst) = match (ipipe, opipe) {
            (Some(s), Some(d)) => (s, d),
            _ => return -errno::EINVAL as i64,
        };
        // Same pipe on both sides is EINVAL (tee02 case 3).
        if core::ptr::eq(src as *const _, dst as *const _) {
            return -errno::EINVAL as i64;
        }

        let n = src.tee_into(dst, len) as isize;
        if n == 0 && (flags & SPLICE_F_NONBLOCK) != 0 && src.fill_bytes() == 0 {
            return -errno::EAGAIN as i64;
        }
        n as i64
    }
}

/// sys_vmsplice - Map user pages into a pipe
///
/// Linux semantics (LTP vmsplice01..04):
/// - EBADF: fd not open, or does not refer to a pipe
/// - EINVAL: unknown flags, or nr_segs > IOV_MAX (1024)
/// - write end: fill available pipe space with user bytes, return the
///   (possibly short) count; block while the pipe is FULL (EAGAIN with
///   SPLICE_F_NONBLOCK)
/// - read end: drain pipe bytes into the user iovs
///
/// # Arguments
/// - args[0]: fd - pipe file descriptor
/// - args[1]: iov - pointer to iovec array
/// - args[2]: nr_segs - number of iovec entries
/// - args[3]: flags - SPLICE_F_MOVE/NONBLOCK/MORE/GIFT
pub fn sys_vmsplice(args: SyscallArgs) -> i64 {
    let fd = args[0] as i32;
    let iov_addr = args[1] as usize;
    let nr_segs = args[2] as usize;
    let flags = args[3] as u32;

    const SPLICE_F_MOVE: u32 = 0x1;
    const SPLICE_F_NONBLOCK: u32 = 0x2;
    const SPLICE_F_MORE: u32 = 0x4;
    const SPLICE_F_GIFT: u32 = 0x8;
    if flags & !(SPLICE_F_MOVE | SPLICE_F_NONBLOCK | SPLICE_F_MORE | SPLICE_F_GIFT) != 0 {
        return -errno::EINVAL as i64;
    }
    if nr_segs == 0 {
        return 0;
    }
    const IOV_MAX: usize = 1024;
    if nr_segs > IOV_MAX {
        return -errno::EINVAL as i64;
    }
    if iov_addr == 0 {
        return -errno::EFAULT as i64;
    }
    if !crate::arch::uaccess::access_ok(iov_addr, nr_segs * 16) {
        return -errno::EFAULT as i64;
    }

    // Copy the iovec array in (16 bytes per entry on LP64).
    let mut raw = alloc::vec![0u8; nr_segs * 16];
    // (iov_addr validated with access_ok above; exception-table copy.)
    if crate::arch::uaccess_safe::copy_in(&mut raw, iov_addr) != 0 {
        return -errno::EFAULT as i64;
    }
    let mut iovs: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::with_capacity(nr_segs);
    for i in 0..nr_segs {
        let base = u64::from_le_bytes(raw[i * 16..i * 16 + 8].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(raw[i * 16 + 8..i * 16 + 16].try_into().unwrap()) as usize;
        if len == 0 {
            continue;
        }
        if !crate::arch::uaccess::access_ok(base, len.min(4096)) {
            return -errno::EFAULT as i64;
        }
        iovs.push((base, len));
    }
    if iovs.is_empty() {
        return 0;
    }

    // fd must be a pipe (Linux get_pipe_info failure → EBADF).
    let file = match crate::fs::file::get_file_fd_safe(fd as usize) {
        Some(f) => f,
        None => return -errno::EBADF as i64,
    };
    if crate::fs::pipe::pipe_of_file(&file).is_none() {
        return -errno::EBADF as i64;
    }

    let nonblock = flags & SPLICE_F_NONBLOCK != 0;
    // Direction from the fd's access mode (Linux: FMODE_WRITE → to pipe).
    let f = file.flags();
    let ret = if !f.is_readonly() {
        crate::fs::pipe::pipe_vmsplice_to(&file, &iovs, nonblock)
    } else if !f.is_writeonly() {
        crate::fs::pipe::pipe_vmsplice_from(&file, &iovs, nonblock)
    } else {
        return -errno::EBADF as i64;
    };
    ret as i64
}

/// sys_sendfile - Transfer data between file descriptors
///
/// # Arguments
/// - args[0]: out_fd - output file descriptor
/// - args[1]: in_fd - input file descriptor
/// - args[2]: offset - pointer to offset (NULL = use current position)
/// - args[3]: count - number of bytes to transfer
///
/// # Returns
/// Number of bytes transferred on success, negative error code on failure
///
/// - RISC-V: 40
pub fn sys_sendfile(args: SyscallArgs) -> i64 {
    let out_fd = args[0] as usize;
    let in_fd = args[1] as usize;
    let offset_ptr = args[2] as usize;
    let count = args[3] as usize;

    // Validate count
    if count == 0 {
        return 0;
    }

    // Validate offset pointer and read its value through the exception-table
    // copy path (review批次1: bare dereference of a user pointer).
    let mut saved_offset: i64 = 0;
    if offset_ptr != 0 {
        if !crate::arch::uaccess::access_ok(offset_ptr, core::mem::size_of::<i64>()) {
            return -errno::EFAULT as i64;
        }
        // (offset_ptr validated with access_ok(8) above.)
        match crate::arch::uaccess_safe::read_user::<i64>(offset_ptr) {
            Some(v) => saved_offset = v,
            None => return -errno::EFAULT as i64,
        }
        if saved_offset < 0 {
            return -errno::EINVAL as i64;
        }
    }

    // Offset already read into kernel memory.
    {
        let in_file = match crate::fs::file::get_file_fd_safe(in_fd) {
            Some(f) => f,
            None => return -errno::EBADF as i64,
        };
        let out_file = match crate::fs::file::get_file_fd_safe(out_fd) {
            Some(f) => f,
            None => return -errno::EBADF as i64,
        };

        // Reference fd-mode gates (do_sendfile): in_fd must be READABLE
        // and out_fd WRITABLE — the wrong direction is EBADF (LTP
        // sendfile03: in_fd O_WRONLY and out_fd O_RDONLY must both
        // fail).
        if in_file.flags().is_writeonly() {
            return -errno::EBADF as i64;
        }
        if !out_file.flags().is_writeonly()
            && !(out_file.flags().bits() & crate::fs::file::FileFlags::O_ACCMODE
                == crate::fs::file::FileFlags::O_RDWR)
        {
            return -errno::EBADF as i64;
        }

        // With a non-NULL offset, sendfile(2) reads from that offset and
        // leaves the fd's own position untouched (the old code set_pos'd the
        // shared position mid-transfer and only restored it on success).
        let use_offset = offset_ptr != 0;
        let mut cur_off = saved_offset as u64;

        // Transfer data in chunks
        let mut total_transferred: usize = 0;
        let mut remaining = count;
        let chunk_size = core::cmp::min(remaining, 8192);
        let mut tmp_buf = alloc::vec![0u8; chunk_size];

        while remaining > 0 {
            let to_read = core::cmp::min(remaining, 8192);
            // Resize buffer if needed
            if tmp_buf.len() < to_read {
                tmp_buf.resize(to_read, 0);
            }

            let n_read = if use_offset {
                in_file.read_at_slice(cur_off, &mut tmp_buf[..to_read])
            } else {
                in_file.read_slice(&mut tmp_buf[..to_read])
            };
            if n_read <= 0 {
                break;
            }
            let n_read = n_read as usize;

            let mut written: usize = 0;
            while written < n_read {
                let n_write = out_file.write_slice(&tmp_buf[written..n_read]);
                if n_write <= 0 {
                    // Publish progress through the caller's offset before bailing.
                    if use_offset && total_transferred + written > 0 {
                        let v = (cur_off + written as u64) as i64;
                        // (offset_ptr validated with access_ok(8) above.)
                        crate::arch::uaccess_safe::copy_out(
                            offset_ptr,
                            &v.to_le_bytes(),
                        );
                    }
                    // Linux do_sendfile: an error on the FIRST write attempt
                    // surfaces as the sendfile errno — a full nonblocking
                    // out_fd must report EAGAIN, not a silent 0-byte
                    // "success" (LTP sendfile07).
                    if n_write < 0 && total_transferred + written == 0 {
                        return n_write as i64;
                    }
                    return total_transferred as i64;
                }
                written += n_write as usize;
            }
            cur_off += n_read as u64;
            total_transferred += written;
            remaining -= written;
        }

        // Update offset through the exception-table copy (fd position untouched)
        if use_offset {
            let v = cur_off as i64;
            // (offset_ptr validated with access_ok(8) above.)
            if crate::arch::uaccess_safe::copy_out(offset_ptr, &v.to_le_bytes()) > 0 {
                return -errno::EFAULT as i64;
            }
        }

        total_transferred as i64
    }
}

/// 118th EIO hunt, syscall-exit face (rux:eiotrace (retired dfx=eiotrace) rides EpollTrace): the
/// write(2)-path logger never fired while 'Failed to write event ret -5'
/// prints — so the -5 rides a DIFFERENT syscall. One budgeted line per
/// -EIO syscall exit: nr, args head, pid, comm. Direct console, guarded.
pub fn syscall_eio_line(nr: usize, args: [u64; 6]) {
    use crate::console::putchar_no_lock as putchar;
    static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) >= 60 {
        return;
    }
    fn phex(mut v: u64) {
        use crate::console::putchar_no_lock as putchar;
        for sh in (0..16).rev() {
            let b = ((v >> (sh * 4)) & 0xF) as u8;
            putchar(if b < 10 { b'0' + b } else { b'a' + b - 10 });
        }
    }
    fn pdec(mut v: u64) {
        use crate::console::putchar_no_lock as putchar;
        let mut buf = [0u8; 20];
        let mut n = 0;
        if v == 0 {
            putchar(b'0');
            return;
        }
        while v > 0 {
            buf[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            putchar(buf[n]);
        }
    }
    const M: &[u8] = b"\nSYSCALL-EIO nr=";
    for &b in M {
        putchar(b);
    }
    pdec(nr as u64);
    let pid = crate::process::current_pid();
    const M2: &[u8] = b" pid=";
    for &b in M2 {
        putchar(b);
    }
    pdec(pid as u64);
    let mut comm = [0u8; 16];
    if let Some(t) = crate::sched::current() {
        let c: &[u8; 16] = (*t).comm();
        comm.copy_from_slice(c);
    }
    putchar(b'(');
    for &b in comm.iter() {
        if b == 0 {
            break;
        }
        if (0x20..0x7f).contains(&b) {
            putchar(b);
        }
    }
    putchar(b')');
    for i in 0..3 {
        const M3: &[u8] = b" a";
        for &b in M3 {
            putchar(b);
        }
        putchar(b'0' + i as u8);
        putchar(b'=');
        phex(args[i]);
    }
    putchar(b'\n');
}

/// 118th EIO hunt (rux:eiotrace (retired dfx=eiotrace) rides DfxSwitch::EpollTrace): one budgeted
/// line per failing write — pid, comm, fd, ops identity (symbolizes against
/// the kernel ELF), file_id, and the first bytes of the payload (names the
/// protocol — e.g. a hisysevent frame). Direct console with a reentrancy
/// guard: this runs on the write error path, printk here could re-enter
/// console write and print forever.
fn eio_report(fd: usize, file: &crate::fs::file::File, head: &[u8]) {
    use crate::console::putchar_no_lock as putchar;
    static IN_EIO: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
    static N: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    if IN_EIO.swap(true, core::sync::atomic::Ordering::AcqRel) {
        return;
    }
    if N.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 40 {
        fn phex(mut v: u64) {
            use crate::console::putchar_no_lock as putchar;
            for sh in (0..16).rev() {
                let b = ((v >> (sh * 4)) & 0xF) as u8;
                putchar(if b < 10 { b'0' + b } else { b'a' + b - 10 });
            }
        }
        const M: &[u8] = b"\nWRITE-EIO pid=";
        for &b in M {
            putchar(b);
        }
        let pid = crate::process::current_pid();
        let mut d = [0u8; 10];
        let mut n = 0;
        let mut v = pid as u64;
        if v == 0 {
            d[0] = b'0';
            n = 1;
        }
        while v > 0 {
            d[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            putchar(d[n]);
        }
        let mut comm = [0u8; 16];
        if let Some(t) = crate::sched::current() {
            let c: &[u8; 16] = (*t).comm();
            comm.copy_from_slice(c);
        }
        putchar(b'(');
        for &b in comm.iter() {
            if b == 0 {
                break;
            }
            if (0x20..0x7f).contains(&b) {
                putchar(b);
            }
        }
        putchar(b')');
        const M2: &[u8] = b" fd=";
        for &b in M2 {
            putchar(b);
        }
        let mut v = fd as u64;
        n = 0;
        if v == 0 {
            d[0] = b'0';
            n = 1;
        }
        while v > 0 {
            d[n] = b'0' + (v % 10) as u8;
            v /= 10;
            n += 1;
        }
        while n > 0 {
            n -= 1;
            putchar(d[n]);
        }
        const M3: &[u8] = b" ops=";
        for &b in M3 {
            putchar(b);
        }
        phex(file.get_ops().map(|o| o as *const _ as usize).unwrap_or(0) as u64);
        const M4: &[u8] = b" fid=";
        for &b in M4 {
            putchar(b);
        }
        phex(file.file_id);
        const M5: &[u8] = b" head=";
        for &b in M5 {
            putchar(b);
        }
        for &b in head.iter().take(24) {
            let c = if (0x20..0x7f).contains(&b) { b } else { b'.' };
            putchar(c);
        }
        putchar(b'\n');
    }
    IN_EIO.store(false, core::sync::atomic::Ordering::Release);
}
