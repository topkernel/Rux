//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Unit test module
//!
//! All unit test functions are in this module, controlled by `unit-test` feature.
//!
//! Run tests:
//! ```bash
//! cargo build --package rux --features riscv64,unit-test
//! qemu-system-riscv64 -M virt -cpu rv64 -m 2G -nographic \
//!   -kernel target/riscv64gc-unknown-none-elf/debug/rux
//! ```

use core::sync::atomic::{AtomicUsize, Ordering};
use crate::sync::spinlock::Spinlock;

/// Direct UART output for test results.
/// println! routes through printk (ring buffer only, no UART output).
/// Tests need visible output, so we write directly to UART via console::puts.
#[cfg(feature = "unit-test")]
pub fn test_println(args: core::fmt::Arguments) {
    use core::fmt::Write;
    let mut uart = crate::console::lock();
    let _ = write!(uart, "{}", args);
    uart.putc(b'\r');
    uart.putc(b'\n');
}

/// Macro wrapper for test_println (convenience, same as println! syntax).
#[cfg(feature = "unit-test")]
#[macro_export]
macro_rules! test_println {
    () => ({
        $crate::tests::test_println_str("\n")
    });
    ($($arg:tt)*) => ({
        $crate::tests::test_println(format_args!($($arg)*))
    });
}

#[cfg(feature = "unit-test")]
fn test_println_str(s: &str) {
    // Same byte stream as the old per-byte loop: raw bytes, with a '\r'
    // AFTER each '\n' (the original emitted b then '\r').
    let mut buf = [0u8; 64];
    let mut n = 0usize;
    for &b in s.as_bytes() {
        if n < buf.len() {
            buf[n] = b;
            n += 1;
        }
        if b == b'\n' && n < buf.len() {
            buf[n] = b'\r';
            n += 1;
        }
    }
    let uart = crate::console::lock();
    uart.puts_batch(&buf[..n]);
}

/// Maximum number of failed tests to record
const MAX_FAILED_TESTS: usize = 32;

/// Failed test record
#[cfg(feature = "unit-test")]
struct FailedTest {
    name: [u8; 64],
    name_len: usize,
    reason: [u8; 128],
    reason_len: usize,
}

#[cfg(feature = "unit-test")]
impl FailedTest {
    const fn new() -> Self {
        Self {
            name: [0; 64],
            name_len: 0,
            reason: [0; 128],
            reason_len: 0,
        }
    }

    fn set(&mut self, name: &str, reason: &str) {
        self.name_len = name.as_bytes().len().min(64);
        self.name[..self.name_len].copy_from_slice(&name.as_bytes()[..self.name_len]);
        self.reason_len = reason.as_bytes().len().min(128);
        self.reason[..self.reason_len].copy_from_slice(&reason.as_bytes()[..self.reason_len]);
    }

    fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("???")
    }

    fn reason(&self) -> &str {
        core::str::from_utf8(&self.reason[..self.reason_len]).unwrap_or("???")
    }
}

/// Global test statistics
#[cfg(feature = "unit-test")]
static TEST_PASSED: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "unit-test")]
static TEST_FAILED: AtomicUsize = AtomicUsize::new(0);
#[cfg(feature = "unit-test")]
static TEST_CURRENT: AtomicUsize = AtomicUsize::new(0);

/// Failed test list
#[cfg(feature = "unit-test")]
static FAILED_TESTS: Spinlock<[FailedTest; MAX_FAILED_TESTS]> = Spinlock::new([const { FailedTest::new() }; MAX_FAILED_TESTS]);
#[cfg(feature = "unit-test")]
static FAILED_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Record test pass
#[cfg(feature = "unit-test")]
pub fn test_pass(name: &str) {
    TEST_PASSED.fetch_add(1, Ordering::SeqCst);
    test_println!("test:   \u{1b}[32mPASS\u{1b}[0m {}", name);
}

/// Record test fail
#[cfg(feature = "unit-test")]
pub fn test_fail(name: &str, reason: &str) {
    TEST_FAILED.fetch_add(1, Ordering::SeqCst);
    test_println!("test:   \u{1b}[31mFAIL\u{1b}[0m {} - {}", name, reason);

    // Record failed test
    let idx = FAILED_COUNT.fetch_add(1, Ordering::SeqCst);
    if idx < MAX_FAILED_TESTS {
        let mut failed = FAILED_TESTS.lock();
        failed[idx].set(name, reason);
    }
}

/// Record test skip
#[cfg(feature = "unit-test")]
pub fn test_skip(name: &str, reason: &str) {
    test_println!("test:   \u{1b}[33mSKIP\u{1b}[0m {} - {}", name, reason);
}

/// Start a test group
#[cfg(feature = "unit-test")]
pub fn test_group_start(name: &str) {
    let idx = TEST_CURRENT.fetch_add(1, Ordering::SeqCst);
    test_println!("\ntest: [{}] {} ================================", idx + 1, name);
}

/// Assert macro - records but doesn't panic on failure
#[cfg(feature = "unit-test")]
#[macro_export]
macro_rules! test_assert {
    ($cond:expr, $name:expr) => {
        if $cond {
            $crate::tests::test_pass($name);
        } else {
            $crate::tests::test_fail($name, "assertion failed");
        }
    };
    ($cond:expr, $name:expr, $reason:expr) => {
        if $cond {
            $crate::tests::test_pass($name);
        } else {
            $crate::tests::test_fail($name, $reason);
        }
    };
}

/// Assert equal macro
#[cfg(feature = "unit-test")]
#[macro_export]
macro_rules! test_assert_eq {
    ($left:expr, $right:expr, $name:expr) => {
        if $left == $right {
            $crate::tests::test_pass($name);
        } else {
            $crate::tests::test_fail($name, concat!("expected ", stringify!($left), " == ", stringify!($right)));
        }
    };
}

// ===== Pure logic tests =====
#[cfg(feature = "unit-test")]
pub mod binder;
#[cfg(feature = "unit-test")]
pub mod fs_io;
#[cfg(feature = "unit-test")]
pub mod fs_pins;
#[cfg(feature = "unit-test")]
pub mod mm_sched_pins;
#[cfg(feature = "unit-test")]
pub mod percpu_pins;
#[cfg(feature = "unit-test")]
pub mod wait_preempt;
#[cfg(feature = "unit-test")]
pub mod net_hdrs;
#[cfg(feature = "unit-test")]
pub mod net_pins;
#[cfg(feature = "unit-test")]
pub mod procfs;
#[cfg(feature = "unit-test")]
pub mod procfs_all;
#[cfg(feature = "unit-test")]
pub mod kprobe_all;
#[cfg(feature = "unit-test")]
pub mod kernel_misc;
#[cfg(feature = "unit-test")]
pub mod printk_format;
#[cfg(feature = "unit-test")]
pub mod printk_flush;
#[cfg(feature = "unit-test")]
pub mod dentry_drop;
#[cfg(feature = "unit-test")]
pub mod ext4_parse;
#[cfg(feature = "unit-test")]
pub mod vfs_edges;
#[cfg(all(feature = "unit-test", feature = "riscv64"))]
pub mod syscall_dispatch_probe;
#[cfg(all(feature = "unit-test", feature = "riscv64"))]
pub mod dispatch_probe2;
#[cfg(feature = "unit-test")]
pub mod futex_mach_drives;
#[cfg(all(feature = "unit-test", feature = "riscv64"))]
pub mod dispatch_probe3;
#[cfg(all(feature = "unit-test", feature = "riscv64"))]
pub mod dispatch_probe4;
#[cfg(all(feature = "unit-test", feature = "riscv64"))]
pub mod dispatch_probe5;
#[cfg(feature = "unit-test")]
pub mod jbd2_parse_drives;
#[cfg(feature = "unit-test")]
pub mod vma_vmops;
#[cfg(feature = "unit-test")]
pub mod mm_compaction_remap;
#[cfg(all(feature = "unit-test", target_arch = "x86_64"))]
pub mod segv_forensics_lock;
#[cfg(feature = "unit-test")]
pub mod report_lock;
#[cfg(feature = "unit-test")]
pub mod unhandled_signal;
#[cfg(feature = "unit-test")]
pub mod pipe_signal_edges;
#[cfg(feature = "unit-test")]
pub mod page_cache_sched;
#[cfg(feature = "unit-test")]
pub mod page_cache_writeback;
#[cfg(feature = "unit-test")]
pub mod extent_tree_read;
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod pt_regs;
#[cfg(feature = "unit-test")]
pub mod perf;
#[cfg(feature = "unit-test")]
pub mod tmpfs;
#[cfg(feature = "unit-test")]
pub mod dev_t;
#[cfg(feature = "unit-test")]
pub mod checksum;
#[cfg(feature = "unit-test")]
pub mod errno_test;
#[cfg(feature = "unit-test")]
pub mod bpf;
#[cfg(feature = "unit-test")]
pub mod config_test;
#[cfg(feature = "unit-test")]
pub mod vma_flags;

// ===== Core data structures =====
#[cfg(feature = "unit-test")]
pub mod listhead;
#[cfg(feature = "unit-test")]
pub mod safety_primitives;
#[cfg(feature = "unit-test")]
pub mod path;
#[cfg(feature = "unit-test")]
pub mod file_flags;
#[cfg(feature = "unit-test")]
pub mod fileops_caps;
#[cfg(feature = "unit-test")]
pub mod fdtable;
#[cfg(feature = "unit-test")]
pub mod signal;

// ===== Memory management =====
#[cfg(feature = "unit-test")]
pub mod heap_allocator;
#[cfg(feature = "unit-test")]
pub mod small_alloc;
#[cfg(feature = "unit-test")]
pub mod page_allocator;
#[cfg(feature = "unit-test")]
pub mod mm_pcp;
#[cfg(feature = "unit-test")]
pub mod swap_refs;
#[cfg(feature = "unit-test")]
pub mod fork_release;
#[cfg(feature = "unit-test")]
pub mod gfp_zero;
#[cfg(feature = "unit-test")]
pub mod kmsg_read;
#[cfg(feature = "unit-test")]
pub mod sleep_mutex;
#[cfg(feature = "unit-test")]
pub mod buffer_state;
#[cfg(feature = "unit-test")]
pub mod file_buffer;
#[cfg(feature = "unit-test")]
pub mod mount_flags;
#[cfg(feature = "unit-test")]
pub mod percpu;

#[cfg(target_arch = "x86_64")]
pub mod p2_own_stack_switch;
pub mod lockkey;
#[cfg(feature = "unit-test")]
pub mod sync_locks;
/// Spinlock-deadlock last-gasp synthetic test (debug-dlspin lane, D-31).
/// The module under test is compile-out class (debug-dlspin feature) of
/// the release-gate consolidation; the test build carries the feature
/// (scripts/test/run.sh test feature set), so the suite count is
/// unchanged. A bare unit-test build without the feature skips the
/// module.
#[cfg(feature = "unit-test")]
#[cfg(feature = "debug-dlspin")]
pub mod dlspin;

// ===== Process management =====
#[cfg(feature = "unit-test")]
pub mod scheduler;
#[cfg(feature = "unit-test")]
pub mod process_tree;
pub mod reparent_safety;
#[cfg(feature = "unit-test")]
pub mod cgroup_membership;
#[cfg(feature = "unit-test")]
pub mod cgroup_memcg;
#[cfg(feature = "unit-test")]
pub mod timerfd_clockids;
#[cfg(feature = "unit-test")]
pub mod fork;
#[cfg(feature = "unit-test")]
pub mod execve;
#[cfg(feature = "unit-test")]
pub mod wait4;
#[cfg(feature = "unit-test")]
pub mod getpid;
#[cfg(feature = "unit-test")]
pub mod sleep_wakeup;
#[cfg(feature = "unit-test")]
pub mod pid_test;

// ===== Synchronization =====
#[cfg(feature = "unit-test")]
pub mod semaphore;
#[cfg(feature = "unit-test")]
pub mod futex_test;

// ===== Scheduler =====
#[cfg(feature = "unit-test")]
pub mod smp;
#[cfg(feature = "unit-test")]
pub mod smp_schedule;
pub mod rcu;
#[cfg(feature = "unit-test")]
pub mod preemptive_scheduler;
pub mod fair_timeline;

// ===== Filesystem =====
#[cfg(feature = "unit-test")]
pub mod file_open;
#[cfg(feature = "unit-test")]
pub mod dcache;
pub mod dentry_reclaim;
pub mod heap_reclaim;
#[cfg(feature = "unit-test")]
pub mod icache;
#[cfg(feature = "unit-test")]
pub mod fstat;
#[cfg(feature = "unit-test")]
pub mod fcntl;
#[cfg(feature = "unit-test")]
pub mod tty_input;
#[cfg(feature = "unit-test")]
pub mod mkdir_unlink;
#[cfg(feature = "unit-test")]
pub mod writeback_inode;
pub mod kernel_write_visible;
#[cfg(feature = "unit-test")]
pub mod ext4_owner_ids;
#[cfg(feature = "unit-test")]
pub mod capability_exec;
#[cfg(feature = "unit-test")]
pub mod proc_status;
#[cfg(feature = "unit-test")]
pub mod ext4_xattr;
#[cfg(feature = "unit-test")]
pub mod posix_acl;
#[cfg(feature = "unit-test")]
pub mod posix_acl_vfs;
#[cfg(feature = "unit-test")]
pub mod sysfs_links;
#[cfg(feature = "unit-test")]
pub mod evdev_props;
#[cfg(feature = "unit-test")]
pub mod hdf_service;
#[cfg(feature = "unit-test")]
pub mod ext4_reservation;
#[cfg(feature = "unit-test")]
pub mod evdev_absinfo;
#[cfg(feature = "unit-test")]
pub mod evdev_touch_frame;
#[cfg(feature = "unit-test")]
pub mod evdev_clients;
#[cfg(feature = "unit-test")]
pub mod drm_damage;
#[cfg(feature = "unit-test")]
pub mod sysfs_attr_notify;
#[cfg(feature = "unit-test")]
pub mod ipc_shm_rmid;
#[cfg(feature = "unit-test")]
pub mod shm_attach_pair;
#[cfg(feature = "unit-test")]
pub mod vma_file;
#[cfg(feature = "unit-test")]
pub mod stack_growth;
#[cfg(feature = "unit-test")]
pub mod thread_group_cputime;
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod mprotect_walk;
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod munmap_pieces;
#[cfg(feature = "unit-test")]
pub mod exec_segments;
#[cfg(feature = "unit-test")]
pub mod random_ioctl;
#[cfg(feature = "unit-test")]
pub mod settimeofday_order;
#[cfg(feature = "unit-test")]
pub mod mmap_fd_order;
#[cfg(feature = "unit-test")]
pub mod link_dir_cache;
#[cfg(feature = "unit-test")]
pub mod rename_dir_cache;
#[cfg(feature = "unit-test")]
pub mod shm_remap_pages;
#[cfg(feature = "unit-test")]
pub mod ext4_instance_registry;
#[cfg(feature = "unit-test")]
pub mod exit_autoreap;
#[cfg(feature = "unit-test")]
pub mod ext4_truncate_size;
#[cfg(feature = "unit-test")]
pub mod pty_packet;
#[cfg(feature = "unit-test")]
pub mod pty_break;
#[cfg(feature = "unit-test")]
pub mod fifo_open;
#[cfg(feature = "unit-test")]
pub mod pty_devpts;
#[cfg(feature = "unit-test")]
pub mod wait_chldexit;
pub mod exec_stack;
#[cfg(feature = "unit-test")]
pub mod link;
#[cfg(feature = "unit-test")]
pub mod pipe2;
#[cfg(feature = "unit-test")]
pub mod pipe_size;
#[cfg(feature = "unit-test")]
pub mod io_uring_abi;
#[cfg(feature = "unit-test")]
pub mod ext4_allocator;
#[cfg(feature = "unit-test")]
pub mod ext4_file_write;
#[cfg(feature = "unit-test")]
pub mod ext4_group_desc;

// ===== IPC =====
#[cfg(feature = "unit-test")]
pub mod signal_procmask;
#[cfg(feature = "unit-test")]
pub mod ipc_poll;
#[cfg(feature = "unit-test")]
pub mod ipc_epoll;
#[cfg(feature = "unit-test")]
pub mod ipc_eventfd;

// ===== IPC System V =====
#[cfg(feature = "unit-test")]
pub mod ipc_sysv;
#[cfg(feature = "unit-test")]
pub mod sysv_sem_block;

// ===== Memory syscalls =====
#[cfg(feature = "unit-test")]
pub mod mem_mmap;
#[cfg(feature = "unit-test")]
pub mod mem_cow;

// ===== Network =====
#[cfg(feature = "unit-test")]
pub mod tcp_handshake;
#[cfg(feature = "unit-test")]
pub mod tcp_semantics;
#[cfg(feature = "unit-test")]
pub mod virtio_net;
#[cfg(feature = "unit-test")]
pub mod network;

// ===== Drivers =====
#[cfg(feature = "unit-test")]
pub mod virtio_queue;
#[cfg(feature = "unit-test")]
pub mod framebuffer;

// ===== Boundary (destructive) =====
#[cfg(feature = "unit-test")]
pub mod boundary;

// ===== VFS create-mode rules (creat09 / CVE-2018-13405) =====
#[cfg(feature = "unit-test")]
pub mod sgid_mode;

// ===== initrd (gzip inflate + cpio newc unpack) =====
#[cfg(feature = "unit-test")]
pub mod initrd;

// ===== tmpfs mknod (OH Phase 1b: device nodes on a tmpfs /dev) =====
#[cfg(feature = "unit-test")]
pub mod tmpfs_mknod;

// ===== open(2) flags on a symbolic link (O_DIRECTORY | O_NOFOLLOW) =====
#[cfg(feature = "unit-test")]
pub mod open_nofollow;

// ===== pwrite(2) on a descriptor opened with O_APPEND =====
#[cfg(feature = "unit-test")]
pub mod pwrite_append;

// ===== devfs (devtmpfs) regular files: append mode and in-place writes =====
#[cfg(feature = "unit-test")]
pub mod devfs_append;

// ===== ext4 directory inode time stamp and checksum seal =====
#[cfg(feature = "unit-test")]
pub mod ext4_dir_times;
#[cfg(feature = "unit-test")]
pub mod ext4_extent_walk;

// ===== unix datagram sendto to an abstract address =====
#[cfg(feature = "unit-test")]
pub mod unix_abstract_dgram;

// ===== writev(2) gather append =====
#[cfg(feature = "unit-test")]
pub mod gather_append;

// ===== stub device readiness =====
#[cfg(feature = "unit-test")]
pub mod stub_devices;

// ===== an O_PATH descriptor of a device node without a driver =====
#[cfg(feature = "unit-test")]
pub mod opath_device;
pub mod ptrace_peek;
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod ptrace_debugreg;
pub mod memfd_shmem;
#[cfg(feature = "unit-test")]
pub mod memfd_reopen;
pub mod file_image;
#[cfg(feature = "unit-test")]
pub mod page_block;
pub mod dio_gate;
#[cfg(feature = "unit-test")]
pub mod if_name_by_index;
#[cfg(feature = "unit-test")]
pub mod direct_io_layout;
// ===== the size of the next message on an AF_UNIX socket =====
#[cfg(feature = "unit-test")]
pub mod unix_msg_size;
// ===== every AF_NETLINK socket answers to a port id of its own =====
#[cfg(feature = "unit-test")]
pub mod netlink_portid;
// ===== the uid and gid maps of a user namespace =====
#[cfg(feature = "unit-test")]
pub mod userns_map;

// ===== a datagram socket's peer close is not EOF =====
#[cfg(feature = "unit-test")]
pub mod unix_dgram_peer_close;

// ===== getdents64 listing cache (F4 route-4) =====
#[cfg(feature = "unit-test")]
pub mod getdents_cache;

// ===== hmdfs: the local device's view of a lower directory =====
#[cfg(feature = "unit-test")]
pub mod hmdfs;

// ===== System call interface =====
#[cfg(feature = "unit-test")]
pub mod syscall_file;
#[cfg(feature = "unit-test")]
pub mod syscall_io;
pub mod loop_flags;
#[cfg(feature = "unit-test")]
pub mod syscall_process;
#[cfg(feature = "unit-test")]
pub mod syscall_memory;
#[cfg(feature = "unit-test")]
pub mod syscall_time;
#[cfg(feature = "unit-test")]
pub mod time_units;
// x86_64 only: the chip it reads exists on PCs alone.
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod rtc_cmos;
// x86_64 only, see the call site in run_all_tests.
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod wake_timer_state;
#[cfg(all(feature = "unit-test", feature = "x86_64"))]
pub mod tick_rearm;
#[cfg(feature = "unit-test")]
pub mod timer_wheel;
#[cfg(feature = "unit-test")]
pub mod timer_wheel_drives;
#[cfg(feature = "unit-test")]
pub mod blkdev_request;
#[cfg(feature = "unit-test")]
pub mod syscall_network;
#[cfg(feature = "unit-test")]
pub mod syscall_sched;
#[cfg(feature = "unit-test")]
pub mod syscall_signal;
#[cfg(feature = "unit-test")]
pub mod syscall_misc;
#[cfg(feature = "unit-test")]
pub mod trace_filter;

/// Install a fresh fdtable (with the UART console as fd 0) on the current
/// boot task so fd-allocating syscall tests exercise the real fd path.
/// See the call site in `run_all_tests` for why this is safe.
#[cfg(feature = "unit-test")]
fn setup_boot_task_fdtable() {
    use alloc::sync::Arc;

    let Some(task) = crate::sched::current() else {
        return;
    };
    // SAFETY: we hold the sole &'static mut to the current task for the
    // duration of the test suite (timer interrupts are disabled and the
    // scheduler is not running); nothing else can alias it concurrently.
    unsafe {
        if (*task).try_fdtable().is_none() {
            (*task).set_fdtable(Some(Arc::new(crate::fs::FdTable::new())));
        }
        // Console file as fd 0: TTY-class ioctls (TCGETS/TIOCGWINSZ/...)
        // are gated on file_is_tty(), and the CONDEV_OPS backing is the
        // same one /dev/console opens hand out.
        let console_file = Arc::new(crate::fs::File::new(
            crate::fs::file::FileFlags::new(crate::fs::file::FileFlags::O_RDWR),
        ));
        console_file.set_ops(&crate::fs::devfs::CONDEV_OPS);
        if let Some(ft) = (*task).try_fdtable() {
            if let Some(fd) = ft.alloc_fd() {
                let _ = ft.install_fd(fd, console_file);
            }
        }
    }
}

#[cfg(feature = "unit-test")]
pub fn run_all_tests() {
    test_println!("test: ===== Starting Rux OS Unit Tests =====");

    // The suite runs on the kernel-main boot task (pid 0) which carries no
    // fdtable — fd-allocating syscall tests (eventfd/epoll/ioctl/pipes)
    // would all see EBADF. Give it a throwaway table with the UART console
    // installed as fd 0 (mirroring init's stdio): the unit-test kernel
    // never execs init (it halts or panics when the suite finishes), so
    // nothing else observes this state.
    setup_boot_task_fdtable();

    // ===== 1. Pure logic tests =====
    test_group_start("dev_t");
    dev_t::test_dev_t();

    test_group_start("checksum");
    checksum::test_checksum();

    test_group_start("errno");
    errno_test::test_errno();

    test_group_start("bpf");
    bpf::test_bpf();

    test_group_start("trace-filter");
    trace_filter::test_trace_filter();

    test_group_start("config");
    config_test::test_config();

    test_group_start("initrd");
    initrd::test_initrd();

    test_group_start("tmpfs-mknod");
    tmpfs_mknod::test_tmpfs_mknod();

    // open on a symbolic link: O_DIRECTORY | O_NOFOLLOW does not follow it.
    open_nofollow::test_open_nofollow();

    // pwrite on an appending descriptor: the end of the file is where it goes.
    pwrite_append::test_pwrite_append();

    // devfs regular files: O_APPEND lands at the end, an in-place write
    // keeps the size.
    devfs_append::test_devfs_append();

    // getdents64 listing cache (F4 route-4): stability + invalidation.
    getdents_cache::test_getdents_cache();

    // hmdfs view layout, option parsing, statfs and a bind of a view
    // (tests/hmdfs.rs).
    hmdfs::test_hmdfs();

    // procfile! shape floors + conversion pins (leg-35 wiring: the
    // bare #[cfg(test)] forms never join the unit-test feature build,
    // D-4 kvtab slice (refactor lane): /proc/[pid]/status — key order,
    // tab shape and value formats pinned against a live render.
    // procfs renderer pins (kernel/src/tests/procfs.rs): /proc/cpuinfo
    // per-arch key table + /proc/[pid]/status shape and order. Formerly
    // in-module cpuinfo_file_tests/status_file_tests blocks.
    procfs::test_procfs();

    // Whole-procfs renderer sweep (kernel/src/tests/procfs_all.rs): one
    // kernel-side generate() per /proc file + the /proc/net tables +
    // sysrq/sysctl render paths — the renderers that previously sat at
    // 0% because no suite or userspace test ever opened their files.
    procfs_all::test_procfs_all();

    // ACTIVE instrumentation self-test (dbg-active lane): the kprobe/
    // kretprobe breakpoint-step-rearm engines against a dedicated
    // target function — hit, arg capture, re-arm, kretprobe relay.
    kprobe_all::test_kprobe_all();

    // tmpfs group (kernel/src/tests/tmpfs.rs): page store, truncate
    // tails, dir ops, and the mount-option page budget. Formerly an
    // in-module unit-test fn plus a dead #[cfg(test)] block in
    // fs/tmpfs.rs — all tmpfs unit tests live under kernel/src/tests/.
    tmpfs::test_tmpfs();

    test_group_start("vma_flags");
    vma_flags::test_vma_flags();

    // ===== 2. Core data structures =====
    test_group_start("listhead");
    listhead::test_listhead();

    // Safety primitives (unsafe-slim round 3 lane A): KPtr/StaticRef/
    // DmaBlock/MmioRegion/safety_cast.
    test_group_start("safety primitives");
    safety_primitives::test_safety_primitives();
    safety_primitives::test_safety_primitives_r4();
    safety_primitives::test_probe_read_kernel();

    test_group_start("path");
    path::test_path();

    test_group_start("file_flags");
    file_flags::test_file_flags();

    // D-6 (§1 capability declarations): capability-matrix pins for the
    // builder-converted ops tables + the central missing-op errno map.
    test_group_start("fileops-caps");
    fileops_caps::test_fileops_caps();
    fileops_caps::test_fileops_splice();

    test_group_start("fdtable");
    fdtable::test_fdtable();

    test_group_start("signal");
    signal::test_signal();

    // perf events: ABI record encoding + ring arithmetic + freq floor
    // (moved from the in-module perf::tests block into tests/perf.rs).
    perf::test_perf();

    // ===== 3. Memory management =====
    test_group_start("heap_allocator");
    heap_allocator::test_heap_allocator();

    test_group_start("small_alloc");
    small_alloc::test_small_alloc();

    test_group_start("percpu");
    percpu::test_percpu();

    #[cfg(target_arch = "x86_64")]
    test_group_start("p2_own_stack_switch");
    #[cfg(target_arch = "x86_64")]
    p2_own_stack_switch::test_p2_own_stack_switch();

    // Typed lock keys (§3 GRQ typed-key slice): the CanNestInside
    // mechanics + the GRQ claim pattern.
    test_group_start("lockkey");
    lockkey::test_lockkey();

    // Sync primitives (review-s2-c): SeqLock writer-guard accounting
    // (the try_write fix) + RwSpinlock two-phase write mechanics.
    test_group_start("sync_locks");
    sync_locks::test_sync_locks();

    // Spinlock-deadlock last-gasp (debug-dlspin lane, D-31): the
    // synthetic 2-CPU wedge — the bundle must fire and name both sides
    // (the serial log is the full evidence).
    #[cfg(feature = "debug-dlspin")]
    dlspin::test_dlspin();

    test_group_start("page_allocator");
    page_allocator::test_page_allocator();

    test_group_start("mm_pcp");
    mm_pcp::test_pcp_pagesets();
    swap_refs::test_swap_slot_refs();
    fork_release::test_fork_copy_release();
    gfp_zero::test_gfp_zero();

    // The reader checks of /proc/kmsg (tests/kmsg_read.rs) read in a
    // kernel thread that waits on a wake timer and is woken by a record
    // or a signal. x86_64 only, for the reason of wake_timer_state above:
    // on riscv64 and aarch64 the wake of that thread does not complete
    // before boot does, and the suite stopped here (2026-12-14).
    #[cfg(feature = "x86_64")]
    {
        test_group_start("kmsg read");
        kmsg_read::test_kmsg_read();
    }

    // The sleeping mutex (tests/sleep_mutex.rs): kernel threads take,
    // nest, queue for and give up its lock; the runner only polls.
    sleep_mutex::test_sleep_mutex();

    test_group_start("buffer_state");
    buffer_state::test_buffer_state();

    test_group_start("file_buffer");
    file_buffer::test_file_buffer();

    test_group_start("mount_flags");
    mount_flags::test_mount_flags();

    // ===== 4. Process management =====
    // x86_64 ABI pins (kernel/src/tests/pt_regs.rs) — run only on
    // x86_64 kernels (make test PLATFORM=x86_64).
    #[cfg(feature = "x86_64")]
    pt_regs::test_pt_regs();

    test_group_start("scheduler");
    scheduler::test_scheduler();

    test_group_start("process_tree");
    process_tree::test_process_tree();

    test_group_start("reparent_safety");
    reparent_safety::test_reparent_safety();
    // cgroup v2 membership hooks on a synthetic task (attach / migrate /
    // fork-inherit / exit-leave): kernel/src/tests/cgroup_membership.rs.
    cgroup_membership::test_cgroup_membership();
    // cgroup.procs migration permission with the opener's credentials:
    // kernel/src/tests/cgroup_membership.rs.
    cgroup_membership::test_cgroup_procs_write_permission();
    // Every control file keeps its chmod (kernel/src/tests/cgroup_membership.rs).
    cgroup_membership::test_cgroup_control_file_attrs();
    // The reclaim interface of the memory manager service (memory.app_score,
    // memory.zswapd_single_memcg_param, memory.avail_buffers):
    // kernel/src/tests/cgroup_memcg.rs.
    cgroup_memcg::test_cgroup_memcg_interface();
    // timerfd_create clockid set (kernel/src/tests/timerfd_clockids.rs).
    timerfd_clockids::test_timerfd_clockids();

    test_group_start("fork");
    fork::test_fork();

    test_group_start("execve");
    execve::test_execve();

    test_group_start("wait4");
    wait4::test_wait4();

    test_group_start("getpid");
    getpid::test_getpid();

    test_group_start("sleep_wakeup");
    sleep_wakeup::test_sleep_and_wakeup();

    test_group_start("pid");
    pid_test::test_pid();

    // ===== 5. Synchronization =====
    test_group_start("semaphore");
    semaphore::test_semaphore();

    test_group_start("futex");
    futex_test::test_futex();
    futex_test::test_futex_wake_op_decode();
    futex_test::test_futex_unqueue();

    // ===== 6. Scheduler =====
    test_group_start("smp");
    smp::test_smp();

    test_group_start("smp_schedule");
    smp_schedule::test_smp_schedule();

    test_group_start("rcu");
    rcu::test_rcu();

    test_group_start("preemptive_scheduler");
    preemptive_scheduler::test_preemptive_scheduler();

    // grq-10ns: entity-embedded intrusive CFS timeline (sorted order,
    // shuffled erase, leftmost cache, tie keys, pick/requeue cycles).
    test_group_start("fair_timeline");
    fair_timeline::test_fair_timeline();

    // ===== 7. Filesystem =====
    test_group_start("file_open");
    file_open::test_file_open();

    test_group_start("dcache");
    dcache::test_dcache();

    test_group_start("icache");
    icache::test_icache();

    heap_reclaim::test_heap_reclaim();
    dentry_reclaim::test_dentry_reclaim();

    test_group_start("fstat");
    fstat::test_fstat();

    test_group_start("fcntl");
    fcntl::test_fcntl();

    test_group_start("tty_input");
    tty_input::test_tty_input();

    test_group_start("mkdir_unlink");
    mkdir_unlink::test_mkdir_unlink();

    test_group_start("writeback_inode");
    writeback_inode::test_writeback_after_icache_eviction();
    test_group_start("kernel_write_visible");
    kernel_write_visible::test_kernel_write_visible();

    // ext4 owner ids above 65535 (tests/ext4_owner_ids.rs): both halves
    // of the id on chown, on create and on every read back.
    ext4_owner_ids::test_ext4_owner_ids();

    // The capability sets an exec gives the new program
    // (tests/capability_exec.rs).
    capability_exec::test_capability_exec();

    // The values /proc/[pid]/status reports for a task
    // (tests/proc_status.rs).
    proc_status::test_proc_status();

    // The extended attributes of an ext4 inode on the disk
    // (tests/ext4_xattr.rs).
    ext4_xattr::test_ext4_xattr();

    // The access control lists of POSIX (tests/posix_acl.rs and
    // tests/posix_acl_vfs.rs).
    posix_acl::test_posix_acl();
    posix_acl_vfs::test_posix_acl_vfs();

    test_group_start("sysfs_links");
    sysfs_links::test_sysfs_links_resolve_from_their_directory();

    test_group_start("evdev_props");
    evdev_props::test_input_device_property_bitmap();

    test_group_start("hdf_service");
    hdf_service::test_hdf_service();

    ext4_reservation::test_ext4_write_reservation();

    evdev_absinfo::test_evdev_absinfo_request();

    test_group_start("evdev_touch_frame");
    evdev_touch_frame::test_touchscreen_frames();
    test_group_start("evdev_clients");
    evdev_clients::test_evdev_clients();
    test_group_start("drm_damage");
    drm_damage::test_drm_damage();
    test_group_start("sysfs_attr_notify");
    sysfs_attr_notify::test_sysfs_attr_notify();
    ipc_shm_rmid::test_ipc_shm_rmid();
    shm_attach_pair::test_shm_attach_pair();
    vma_file::test_vma_file_installed_with_record();
    stack_growth::test_stack_growth_rules();
    thread_group_cputime::test_thread_group_cputime();
    #[cfg(feature = "x86_64")]
    mprotect_walk::test_mprotect_walk();
    #[cfg(feature = "x86_64")]
    munmap_pieces::test_munmap_pieces();
    exec_segments::test_exec_segments();
    settimeofday_order::test_settimeofday_order();
    random_ioctl::test_random_ioctl();
    mmap_fd_order::test_mmap_fd_order();
    link_dir_cache::test_link_dir_cache();
    link_dir_cache::test_link_one_inode();
    rename_dir_cache::test_rename_dir_cache();
    shm_remap_pages::test_shm_remap_pages();
    ext4_instance_registry::test_ext4_instance_registry();
    exit_autoreap::test_exit_autoreap();
    ext4_truncate_size::test_ext4_truncate_size();
    test_group_start("pty_packet");
    pty_packet::test_pty_packet_mode();
    pty_break::test_pty_break();
    fifo_open::test_fifo_open();
    test_group_start("pty_devpts");
    pty_devpts::test_pty_devpts();
    wait_chldexit::test_wait_chldexit();
    exec_stack::test_exec_stack();

    test_group_start("link");
    link::test_link();

    test_group_start("pipe2");
    pipe2::test_pipe2();

    // F_SETPIPE_SZ: what a request grants (round_pipe_size).
    pipe_size::test_pipe_size();

    test_group_start("io_uring abi");
    io_uring_abi::test_io_uring_abi();

    test_group_start("ext4_allocator");
    ext4_allocator::test_ext4_allocator();

    // The mount-time check of the group descriptors (tests/
    // ext4_group_desc.rs), the reference's ext4_check_descriptors().
    ext4_group_desc::test_ext4_group_descriptors();

    test_group_start("ext4_file_write");
    ext4_file_write::test_ext4_file_write();

    // ===== 8. IPC =====
    test_group_start("signal_procmask");
    signal_procmask::test_sigprocmask();

    test_group_start("ipc_poll");
    ipc_poll::test_poll();

    test_group_start("ipc_epoll");
    ipc_epoll::test_epoll();

    test_group_start("ipc_eventfd");
    ipc_eventfd::test_eventfd();

    test_group_start("ipc_sysv");
    ipc_sysv::test_ipc_sysv();

    // Real-filesystem test suite (kernel/src/tests/fs_io.rs): the ext4
    // root is mounted BEFORE the suite runs — drive it (create/write/
    // read-back/fsync-shape/stat/append/getdents/unlink + errno pins).
    fs_io::test_fs_io();

    // VFS path-resolution edges (kernel/src/tests/vfs_edges.rs): dot
    // components, trailing slashes, oversized names, op-vs-type errno
    // rows — the resolution branches no caller walked.
    vfs_edges::test_vfs_edges();

    // FS + MM/sched pins (kernel/src/tests/{fs_pins,mm_sched_pins}.rs):
    // stat/superblock/vt/rootfs/ext4 csum+indirect, slab classes, VMA,
    // page flags/refcount/mapcount, fair weights, cmdline parsers.
    fs_pins::test_fs_pins();
    mm_sched_pins::test_mm_sched_pins();

    // Per-CPU access interface pins (kernel/src/tests/percpu_pins.rs):
    // pin identity/nesting/count balance, irqsave restore, elem row
    // indexing, the form-2 NEED_RESCHED word round-trip, and the
    // lost-update proof (4 kthreads x 4000 non-atomic RMW through the
    // pin; the sum is exact only if the pin excludes everything).
    percpu_pins::test_percpu_pins();

    // Wait-queue preemption (kernel/src/tests/wait_preempt.rs): a waiter
    // preempted between prepare_to_wait and its condition check stays
    // runnable — the reference deactivates prev only on a voluntary
    // schedule(), and a waiter parked there has no wake pending.
    wait_preempt::test_wait_preempt();

    // Grace-period sequence-number predicates (kernel/src/tests/rcu.rs):
    // the rcu_seq_completed_gp / rcu_seq_new_gp answers on the numbers
    // the grace-period kthread writes, including "previous grace period
    // completed -> next one started" for a cpu that noticed the
    // completed value.
    rcu::test_rcu_gp_seq_predicates();

    // Network pins (kernel/src/tests/net_pins.rs): skb core, header
    // sizes, UDP/TCP state machines, checksums, ARP, routes, IPv6,
    // loopback. LAST — it plants ARP/route table entries.
    net_pins::test_net_pins();

    // Binder group (kernel/src/tests/binder.rs): alloc recycle, event
    // name table, device contexts. Formerly an in-module test inside
    // ipc/binder.rs — all binder unit tests live under kernel/src/tests/.
    binder::test_binder();

    test_group_start("sysv_sem_block");
    sysv_sem_block::test_sysv_sem_block();

    // ===== 9. Memory syscalls =====
    test_group_start("mem_mmap");
    mem_mmap::test_mmap_syscalls();

    test_group_start("mem_cow");
    mem_cow::test_cow();

    // ===== 10. Network =====
    test_group_start("net_hdrs");
    net_hdrs::test_net_hdrs();

    test_group_start("tcp_handshake");
    tcp_handshake::test_tcp_handshake();

    test_group_start("tcp_semantics");
    tcp_semantics::test_tcp_semantics();

    test_group_start("virtio_net");
    virtio_net::test_virtio_net();

    test_group_start("network");
    network::test_network();

    // ===== 11. Drivers =====
    test_group_start("virtio_queue");
    virtio_queue::test_virtio_queue();

    // The synchronous block request's buffer outlives the request once a
    // chain built from it was abandoned unfinished (kernel/src/tests/
    // blkdev_request.rs): the device may still DMA from or into it.
    blkdev_request::test_blkdev_request_buffer();

    test_group_start("framebuffer");
    framebuffer::test_framebuffer();

    // ===== 12. System call interface =====
    test_group_start("syscall_file");
    syscall_file::test_syscall_file();

    test_group_start("syscall_io");
    syscall_io::test_syscall_io();

    test_group_start("loop+flags");
    loop_flags::test_loop_flags();

    test_group_start("syscall_process");
    syscall_process::test_syscall_process();

    test_group_start("syscall_memory");
    syscall_memory::test_syscall_memory();

    test_group_start("syscall_time");
    syscall_time::test_syscall_time();

    // The nanosecond ↔ tick conversions (tests/time_units.rs): the
    // 64-bit products used to saturate at 1844.674 s.
    time_units::test_time_unit_conversions();
    time_units::test_ticks_to_nanoseconds();

    // The boot-time wall clock source of x86_64, the CMOS RTC
    // (tests/rtc_cmos.rs): what a reading means, and a reading from the
    // chip of this machine against the system clock.
    #[cfg(feature = "x86_64")]
    rtc_cmos::test_rtc_cmos();

    // The park check's view of a sleeper's wake timer
    // (tests/wake_timer_state.rs): taken by a fire is not lost.
    //
    // x86_64 only. The test waits for its probe thread to be woken and
    // scheduled wherever the wake places it. On riscv64 the unit-test
    // kernel runs the suite before the secondaries leave
    // secondary_cpu_entry (they spin there until boot completes), and a
    // wake whose target CPU is one of them never completes: the suite
    // sat here for its whole 200 s budget (2026-12-07; through gdb the
    // probe was still INTERRUPTIBLE on cpu 0 after the timer's wake and
    // kthread_stop's). Left as it is — the gate for that platform is
    // the minimal-system boot, not this suite.
    #[cfg(feature = "x86_64")]
    wake_timer_state::test_wake_timer_state();

    // The jiffy grid and the tick grid of the timer, and the point its
    // interrupt's exit arms the clock for (tests/tick_rearm.rs).
    #[cfg(feature = "x86_64")]
    tick_rearm::test_tick_rearm();

    test_group_start("timer-wheel");
    timer_wheel::test_timer_wheel();

    // Timer-wheel map drives (kernel/src/tests/timer_wheel_drives.rs):
    // add/snapshot/delete/exactly-once over the wheel's own bookkeeping.
    timer_wheel_drives::test_timer_wheel_drives();

    test_group_start("syscall_network");
    syscall_network::test_syscall_network();

    test_group_start("syscall_sched");
    // aarch64: the group's very first op (sys_sched_yield → schedule())
    // drives the arch context switch, which wedges inside __switch_to
    // (arch/aarch64/context.rs — first exercise of that path on this
    // port; with the unit-test timer off nothing unwedges it). Skip the
    // group until the port lane lands a working context switch; the
    // riscv64/x86_64 runs keep the full pins.
    #[cfg(feature = "aarch64")]
    test_skip(
        "syscall_sched",
        "aarch64: sched_yield wedges in __switch_to (context switch pending)",
    );
    #[cfg(not(feature = "aarch64"))]
    syscall_sched::test_syscall_sched();

    test_group_start("syscall_signal");
    syscall_signal::test_syscall_signal();

    test_group_start("syscall_misc");
    syscall_misc::test_syscall_misc();

    // Dispatch sweep (kernel/src/tests/syscall_dispatch_probe.rs): the
    // REAL entry (syscall_handler over a stack-built PtRegs) across
    // identity/errno syscalls with invalid arguments + unknown numbers —
    // the PtRegs decode, table lookup and ENOSYS fall-through no test
    // ever walked.
    #[cfg(feature = "riscv64")]
    syscall_dispatch_probe::test_syscall_dispatch_probe();

    // Pipe-buffer ring + signal pending-queue mechanics
    // (kernel/src/tests/pipe_signal_edges.rs).
    pipe_signal_edges::test_pipe_signal_edges();

    // Page-cache residency lifecycle + CFS entity math
    // (kernel/src/tests/page_cache_sched.rs).
    page_cache_sched::test_page_cache_sched();

    // The write-back dirty-bit rules (kernel/src/tests/page_cache_writeback.rs).
    page_cache_writeback::test_page_cache_writeback();

    // The validation of lock-free extent-tree walks
    // (kernel/src/tests/extent_tree_read.rs).
    extent_tree_read::test_extent_tree_read();

    // ===== VFS create-mode rules (creat09) =====
    test_group_start("sgid_mode");
    sgid_mode::test_sgid_mode();

    // ===== Dark-file sweep (io_uring/module/trace/perf/debug/net-checksum/
    // condvar/panic-policy) — kernel/src/tests/kernel_misc.rs.
    kernel_misc::test_kernel_misc();

    // The kernel log's line format (tests/printk_format.rs): the prefix
    // before every line, the line split of a record, the parameter values.
    printk_format::test_printk_format();

    // The persistent log's flush staging (tests/printk_flush.rs): the
    // records a flush copies out of the ring and their rendering.
    printk_flush::test_printk_flush();

    // The iterative dentry parent-drop teardown (tests/dentry_drop.rs).
    dentry_drop::test_dentry_drop();

    // The ext4 on-disk structure parsers (tests/ext4_parse.rs): the
    // group descriptor decode for both on-disk layouts.
    ext4_parse::test_ext4_parse();

    // Futex machinery drives (tests/futex_mach_drives.rs): the pure
    // decode/timeout/error-arm surface of sync/futex.rs.
    futex_mach_drives::test_futex_mach_drives();

    // Dispatch sweep part 2 (tests/dispatch_probe2.rs): process/sched/misc
    // wrapper validation arms through the real entry.
    #[cfg(feature = "riscv64")]
    dispatch_probe2::test_dispatch_probe2();

    // jbd2 recovery parse drives (tests/jbd2_parse_drives.rs): the tag
    // machinery and circular-block walk on synthetic journal blocks.
    jbd2_parse_drives::test_jbd2_parse_drives();

    // ext4 directory inode time stamp (tests/ext4_dir_times.rs): the
    // slot verifies again after the stamp on a metadata_csum filesystem.
    ext4_dir_times::test_ext4_dir_times();

    // ext4 extent-tree walk below the root (tests/ext4_extent_walk.rs):
    // a leaf's physical block is the answer, not the next node to read.
    ext4_extent_walk::test_ext4_extent_walk();

    // unix datagram sendto to an abstract address (tests/unix_abstract_dgram.rs):
    // the reply path to an autobound sender.
    unix_abstract_dgram::test_unix_abstract_dgram();

    // writev(2) gather append (tests/gather_append.rs): the length
    // commit that makes a gathered datagram visible to the send path.
    gather_append::test_gather_append();
    gather_append::test_gather_append_record();

    // stub devices (tests/stub_devices.rs): /dev/bbox and the other
    // node-only stubs report no poll readiness.
    stub_devices::test_stub_devices();

    // an O_PATH descriptor of a device node without a driver
    // (tests/opath_device.rs): the open succeeds, an ordinary one is ENXIO.
    opath_device::test_opath_device();

    // a ptrace peek request (tests/ptrace_peek.rs): the result is 0 and the
    // word is in the tracer's buffer, -1 and -2 included.
    ptrace_peek::test_ptrace_peek();
    // The debug registers of a traced task (tests/ptrace_debugreg.rs): what
    // a write takes and what a read answers.
    #[cfg(feature = "x86_64")]
    ptrace_debugreg::test_ptrace_debugreg();
    // A memfd is an unlinked file of the internal tmpfs instance and its
    // seals are the shmem seals (tests/memfd_shmem.rs): what each seal
    // stops, and what it leaves alone.
    memfd_shmem::test_memfd_shmem();
    memfd_reopen::test_memfd_reopen();
    file_image::test_file_image();
    page_block::test_page_block();
    dio_gate::test_dio_gate();
    if_name_by_index::test_if_name_by_index();
    direct_io_layout::test_direct_io_layout();
    // The size of the next message on an AF_UNIX socket and the
    // credentials of an accepted connection (tests/unix_msg_size.rs):
    // systemd-udevd's control channel depends on all three answers.
    unix_msg_size::test_unix_msg_size();
    // Every AF_NETLINK socket answers to a port id of its own
    // (tests/netlink_portid.rs): the daemon's hand-off to an idle worker.
    netlink_portid::test_netlink_portid();
    // The uid and gid maps of a user namespace through
    // /proc/[pid]/{uid_map,gid_map,setgroups} (tests/userns_map.rs): the
    // service manager's PrivateUsers= setup.
    userns_map::test_userns_map();

    // a datagram socket's peer close (tests/unix_dgram_peer_close.rs):
    // no EOF on the surviving end, ECONNREFUSED for a send to the peer
    // that is gone and ENOTCONN after it; a connect() to another peer
    // discards what the socket had not read.
    unix_dgram_peer_close::test_unix_dgram_peer_close();

    // VMA vm_ops open/close accounting and the DRM GEM mapping-reference
    // protocol built on it (tests/vma_vmops.rs, INV-VMA-5).
    vma_vmops::test_vma_vmops();
    vma_vmops::test_drm_gem_mapping_refs();
    vma_vmops::test_drm_gem_mapping_survives_surgery();

    // Compaction's remap step rebuilds a leaf only over the migration
    // marker (tests/mm_compaction_remap.rs).
    mm_compaction_remap::test_compaction_remap_marker_guard();

    // The user SIGSEGV forensics releases the report lock on every exit
    // (tests/segv_forensics_lock.rs).
    #[cfg(target_arch = "x86_64")]
    segv_forensics_lock::test_segv_forensics_lock_released();

    report_lock::test_report_lock_holder_not_preemptible();
    unhandled_signal::test_unhandled_signal_rule();

    // Dispatch sweep part 3 (tests/dispatch_probe3.rs): file.rs wrapper
    // validation arms through the real entry.
    #[cfg(feature = "riscv64")]
    dispatch_probe3::test_dispatch_probe3();

    // Dispatch sweep part 4 (tests/dispatch_probe4.rs): misc wait-family
    // validation arms (poll/ppoll/pselect6, epoll, signalfd, eventfd,
    // inotify, timerfd).
    #[cfg(feature = "riscv64")]
    dispatch_probe4::test_dispatch_probe4();

    // Dispatch sweep part 5 (tests/dispatch_probe5.rs): socket-family +
    // keyring validation arms.
    #[cfg(feature = "riscv64")]
    dispatch_probe5::test_dispatch_probe5();

    // ===== 13. Boundary (destructive, MUST be last) =====
    test_group_start("boundary");
    boundary::test_boundary();

    // dlspin suite-end verdict (debug-dlspin lane, D-31): the synthetic
    // deadlock launched at the sync_locks slot has been overlapping
    // the suite; collect its outcome now.
    #[cfg(feature = "debug-dlspin")]
    dlspin::test_dlspin_verdict();

    // Print test summary
    print_test_summary();
}

/// Print test summary
#[cfg(feature = "unit-test")]
pub fn print_test_summary() {
    let passed = TEST_PASSED.load(Ordering::SeqCst);
    let failed = TEST_FAILED.load(Ordering::SeqCst);
    let total = passed + failed;

    test_println!("\n\u{1b}[36m========================================\u{1b}[0m");
    test_println!("\u{1b}[36m             TEST SUMMARY\u{1b}[0m");
    test_println!("\u{1b}[36m========================================\u{1b}[0m");

    if failed == 0 {
        test_println!("\u{1b}[32m  All tests passed!\u{1b}[0m");
    } else {
        test_println!("\u{1b}[31m  Some tests failed!\u{1b}[0m");
    }

    test_println!();
    test_println!("  Total:   {} tests", total);
    test_println!("  \u{1b}[32mPassed:  {}\u{1b}[0m", passed);
    if failed > 0 {
        test_println!("  \u{1b}[31mFailed:  {}\u{1b}[0m", failed);
    } else {
        test_println!("  Failed:  0");
    }

    // Print failed test list
    if failed > 0 {
        let failed_count = FAILED_COUNT.load(Ordering::SeqCst).min(MAX_FAILED_TESTS);
        let failed_tests = FAILED_TESTS.lock();
        test_println!();
        test_println!("\u{1b}[31m  Failed tests:\u{1b}[0m");
        for i in 0..failed_count {
            test_println!("    \u{1b}[31m{}\u{1b}[0m - {}", failed_tests[i].name(), failed_tests[i].reason());
        }
        if failed > MAX_FAILED_TESTS {
            test_println!("    ... and {} more", failed - MAX_FAILED_TESTS);
        }
    }

    test_println!("\u{1b}[36m========================================\u{1b}[0m");

    // If there are failed tests, print obvious failure marker
    if failed > 0 {
        test_println!("\u{1b}[31m!!! TESTS FAILED !!!\u{1b}[0m");
    } else {
        test_println!("\u{1b}[32m*** ALL TESTS PASSED ***\u{1b}[0m");
    }

    // Whole-kernel coverage dump (cov-dump feature, see kernel/src/cov.rs):
    // the .profraw is emitted as hex between [cov-begin]/[cov-end] marker
    // lines on this console stream; the host-side report extracts it from
    // the boot log. Runs once, after all test work.
    #[cfg(feature = "cov-dump")]
    {
        match crate::cov::dump_to_console() {
            Ok(n) => test_println!("[cov] profile emitted ({} bytes)", n),
            Err(e) => test_println!("[cov] profile dump failed: errno {}", e),
        }
    }
}

/// Get failed test count
#[cfg(feature = "unit-test")]
pub fn get_failed_count() -> usize {
    TEST_FAILED.load(Ordering::SeqCst)
}
