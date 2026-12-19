//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! Character Device File Operations
//!
//! Implements read/write operations for character devices, mainly supports UART devices

// (INV-CHARDEV-PRIV-1: the char-device fd family — private_data
// holds the driver's installed tag/state word; the stat/read/write
// rows read it under INV-FS-FILEPRIV-1's cell discipline.)
#![forbid(unsafe_code)]
use crate::console;

#[repr(C)]
#[derive(Debug, Copy, Clone, PartialEq)]
pub enum CharDevType {
    /// UART console
    UartConsole,
    /// Other character devices
    Other,
}

#[repr(C)]
pub struct CharDev {
    /// Device type
    pub dev_type: CharDevType,
    /// Device number
    pub dev: u64,
}

impl CharDev {
    /// Create new character device
    pub const fn new(dev_type: CharDevType, dev: u64) -> Self {
        Self { dev_type, dev }
    }

    /// Read from character device
    pub fn read(&self, buf: &mut [u8]) -> isize {
        match self.dev_type {
            CharDevType::UartConsole => uart_read(buf),
            CharDevType::Other => -38_i32 as isize, // ENOSYS
        }
    }

    /// Write to character device
    pub fn write(&self, buf: &[u8]) -> isize {
        match self.dev_type {
            CharDevType::UartConsole => uart_write(buf),
            CharDevType::Other => -38_i32 as isize, // ENOSYS
        }
    }
}

pub fn uart_read(buf: &mut [u8]) -> isize {
    // POSIX: read(fd, buf, 0) returns 0 without touching the buffer. The
    // loop below stores slice[bytes_read] BEFORE checking bytes_read >=
    // count, so a zero-length slice would panic on index-out-of-bounds the
    // moment a character is available (sys_read filters count==0 today, but
    // File::read is callable from other kernel paths).
    let count = buf.len();
    if count == 0 {
        return 0;
    }
    let mut bytes_read: usize = 0;
    let slice = buf;

    loop {
        // Try to read a character from console (ring buffer + hardware)
        if let Some(c) = console::getchar() {
            slice[bytes_read] = c;
            bytes_read += 1;
            if c == b'\n' || bytes_read >= count {
                break;
            }
        } else {
            // No data available — sleep
            let wq = console::read_waitq();
            let ret = crate::wait_event_interruptible!(wq, console::uart_has_data());

            if ret != 0 {
                if bytes_read > 0 {
                    return bytes_read as isize;
                }
                return -(crate::errno::constants::EINTR) as isize;
            }
        }
    }

    bytes_read as isize
}

/// Task-context console TX over a kernel-owned slice: 32-byte chunked
/// locking (R20-4 atomicity / 2026-10-20 IRQ-off window bounds), batched
/// register traffic per chunk (perf-console), cond_resched between
/// chunks (leg-32B discipline). See `uart_write` for the history.
/// Lossless UART TX for USER-facing writes (/dev/console, /dev/ttyS0).
/// Retries stalls with yields under a wall-clock bound instead of
/// dropping (printk's drop contract does not apply to user data); on a
/// persistent stall returns the emitted count so write(2) reports a
/// POSIX partial write and the libc retries.
pub fn uart_write_user(slice: &[u8]) -> isize {
    const UART_TX_CHUNK: usize = 32;
    // NO-PROGRESS budget: 500 ms without emitting a single byte (after
    // lock acquisition — time spent WAITING for the printk burst to
    // release the console lock does not count; under boot churn that
    // wait alone exceeded the old fixed 250 ms deadline and turned
    // every contended write into a bogus partial that mksh's one-shot
    // echo never retried).
    const USER_TX_STALL: u64 = crate::config::TIMER_CLOCK_FREQ_HZ / 2;
    let mut last_progress = crate::arch::cpu::read_time();
    let mut idx = 0usize;
    while idx < slice.len() {
        let n = {
            let uart = console::lock();
            let end = core::cmp::min(idx + UART_TX_CHUNK, slice.len());
            // SAFETY-free slice call; the batch only reads the slice.
            uart.puts_batch_user(&slice[idx..end])
        };
        if n > 0 {
            idx += n;
            last_progress = crate::arch::cpu::read_time();
        } else if crate::arch::cpu::read_time().saturating_sub(last_progress) >= USER_TX_STALL {
            break; // true chardev stall: POSIX partial write
        }
        crate::sched::cond_resched();
    }
    idx as isize
}

pub fn uart_write_kernel(slice: &[u8]) -> isize {
    const UART_TX_CHUNK: usize = 32;
    let mut idx = 0usize;
    while idx < slice.len() {
        let end = core::cmp::min(idx + UART_TX_CHUNK, slice.len());
        {
            let uart = console::lock();
            uart.puts_batch(&slice[idx..end]);
        }
        idx = end;
        crate::sched::cond_resched();
    }
    slice.len() as isize
}

pub fn uart_write(buf: &[u8]) -> isize {
    // R20-4 (PIPE2 pp=0 root cause): console output must stay atomic
    // against other task-context writers, or the nettest PIPE2 marker
    // splits and the gate greps 0 hits. The old fix took the UART lock
    // ONCE for the whole buffer.
    //
    // UART perf gate (2026-10-20): that whole-buffer acquisition is
    // `lock_irqsave` — a 256-byte condev chunk then held IRQs disabled
    // for the entire chunk's THRE pacing (and up to the full putc stall
    // budget on a slow chardev), which under the OH hilog volume
    // (~34k lines/boot through /dev/ttyS0) produced the multi-second
    // IRQ-off windows behind TIMER-SOFTIRQ-STALL / TIMER-LATE-FIRE /
    // WAKE-STRANDED and the 102 s IPC SendRequest regressions.
    // Compromise: re-acquire per UART_TX_CHUNK bytes. Atomicity is
    // preserved at 32-byte granularity — every status marker the test
    // suites grep (PIPE-OK\n, PASS/FAIL lines) fits well inside 32
    // bytes, so two task-context writers still cannot split one, while
    // the IRQ-off windows shrink from whole-buffer to sub-chunk (the
    // per-byte putc stall bound lives in console.rs). Byte dropping on
    // TX_STALLED is unchanged (putc latches and drops per its budget).
    uart_write_kernel(buf)
}

/// UART character device file operations (public access)
fn uart_file_poll(_file: &crate::fs::File, events: u16) -> u16 {
    use crate::fs::event_notify::poll_events::*;
    let mut ready = 0u16;
    if events & POLLIN != 0 && crate::console::uart_data_ready() {
        ready |= POLLIN | POLLRDNORM;
    }
    if events & POLLOUT != 0 {
        ready |= POLLOUT | POLLWRNORM;
    }
    ready
}

/// UART character device file operations (public access)
pub static UART_OPS: crate::fs::FileOps = crate::fs::FileOps::builder()
    .read(uart_file_read)
    .write(uart_file_write)
    .poll(uart_file_poll)
    .splice(true, true)
    .build();

/// Synthetic st_dev for kernel-console char-device Files (no other Rux
/// filesystem uses this id, so it can never alias a pipe or a real file).
const CHAR_DEV_STAT_DEV: u64 = 0x636f_6e73_6f6c_6501;

/// fstat(2) for console char-device file descriptions (no backing inode).
///
/// The std fds created by `init_std_fds_for_task` are inode-less UART
/// Files; fstat on them used to fail (and the re-negated +9 made glibc
/// skip writing the buffer entirely — the cat "input file is output
/// file" false positive). Report a stable S_IFCHR identity keyed on the
/// CharDev itself: all console fds are the same device, and never equal
/// to a pipe or a regular file.
///
/// Returns `Some(0)` when `file` is a UART File, `None` otherwise.
pub fn char_dev_file_stat(file: &crate::fs::File, stat: &mut crate::fs::Stat) -> Option<i32> {
    let ops = file.get_ops()?;
    if !core::ptr::eq(ops as *const _, &UART_OPS as *const _) {
        return None;
    }
    // SAFETY: ops identity confirms a UART File; private_data points at the
    // static CharDev installed by init_std_fds_for_task (or equivalent).
    let ptr = file.private_data_ptr()?;
    // SAFETY: the &'static CharDev init_std_fds stored (file-lifetime).
    let dev = crate::fs::edges::raw_ref(ptr as *const CharDev);
    stat.st_dev = CHAR_DEV_STAT_DEV;
    stat.st_ino = ptr as usize as u64;
    stat.st_nlink = 1;
    stat.st_uid = 0;
    stat.st_gid = 0;
    stat.st_rdev = dev.dev;
    stat.st_size = 0;
    stat.st_blocks = 0;
    stat.st_blksize = 1024;
    stat.set_char_device();
    stat.st_mode |= 0o620;
    Some(0)
}

fn uart_file_read(file: &crate::fs::File, buf: &mut [u8]) -> isize {
    // Check O_NONBLOCK flag
    let nonblock = (file.flags().bits() & crate::fs::file::FileFlags::O_NONBLOCK) != 0;

    if nonblock {
        // Non-blocking: check once and return if no data
        if !console::uart_data_ready() {
            return -(crate::errno::constants::EAGAIN) as isize;
        }
    }

    if let Some(priv_data) = file.private_data_ptr() {
        // SAFETY: init_std_fds stored a &'static CharDev (file-lifetime).
        let char_dev = crate::fs::edges::raw_ref(priv_data as *const CharDev);
        char_dev.read(buf)
    } else {
        -9  // EBADF
    }
}

fn uart_file_write(file: &crate::fs::File, buf: &[u8]) -> isize {
    if file.private_data_ptr().is_some() {
        // Lossless user TX (TASK 87.7#2): the char_dev path funnels into
        // the printk drop contract; user data must retry, not drop.
        uart_write_user(buf)
    } else {
        -9  // EBADF
    }
}

/// Check if file is a character device and fill stat structure
///
/// Returns Some(()) if it's a character device, None if not
pub fn char_dev_stat(file: &crate::fs::File, stat: &mut crate::fs::Stat) -> Option<()> {
    {
        if let Some(ops) = file.get_ops() {
            // Check if it's a UART character device (by comparing ops pointer)
            let ops_ptr = ops as *const _ as *const crate::fs::FileOps;
            let uart_ops_ptr = &UART_OPS as *const crate::fs::FileOps;

            if ops_ptr == uart_ops_ptr {
                // This is a UART character device
                stat.st_dev = 0;
                stat.st_ino = 0;
                stat.st_nlink = 1;
                stat.st_uid = 0;
                stat.st_gid = 0;
                stat.st_rdev = 0x0500;  // ttyS0 device number
                stat.st_size = 0;
                stat.st_blksize = 1024;
                stat.st_blocks = 0;
                stat.set_char_device();
                stat.set_mode(0o620);  // crw--w---- (tty permissions)
                stat.st_atime = 0;
                stat.st_atime_nsec = 0;
                stat.st_mtime = 0;
                stat.st_mtime_nsec = 0;
                stat.st_ctime = 0;
                stat.st_ctime_nsec = 0;
                return Some(());
            }
        }
    }
    None
}
