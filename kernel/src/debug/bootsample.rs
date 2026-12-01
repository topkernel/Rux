//! bootsample — kernel-side boot-window tick sampler (oh-dbg lane,
//! 2026-11-28).
//!
//! Zero-userspace-dependence sampling for the OpenHarmony boot hotmap:
//! the kernel records its own tick samples and dumps them itself, so
//! neither OH init cooperation nor a userspace consumer is needed, and
//! the OH watchdog's sysrq-c truncation cannot destroy the dump (the
//! window ends and the file is fsynced before typical watchdog times).
//!
//! Config: `debug_bootsample_window_secs` (Kernel.toml [features]; the
//! perfsample=<seconds> boot flag is gone — user directive 2026-12-01,
//! debug arming lives in the config domain). Seconds = the record
//! window counted from arm time (early boot); 0 = compiled but idle
//! (the default — a debug boot never auto-writes /data/perf.data).
//!
//! Mechanics: `perf::note_tick_fp` runs at every timer tick with the
//! interrupted (pc, fp, mode, tid, tgid) in hand. While recording, the
//! softirq charge path appends one PERF_RECORD_SAMPLE-shaped record per
//! charge into a per-CPU byte buffer (own lock per CPU — a tick context
//! append never contends). At the deadline the dump kthread serializes
//! the buffers and writes them with `ext4_kernel_write_at` (the
//! write(2) core, page-cache coherent — the klogd lesson) to
//! `/data/perf.data`, as a RAW ring-record stream: the format
//! scripts/perf_report.py parses with no container (each record
//! `[u32 type=9][u16 misc][u16 size][body]`, body = IP, TID, CALLCHAIN
//! with a PERF_CONTEXT_* lead word).
//!
//! Sample cadence follows KERNEL_HZ (the tick source). Build the
//! sampler kernel with kernel_hz raised (Kernel.toml, 300 verified) —
//! the production 100 Hz kernel stays untouched. Expected volume:
//! 300 Hz x 8 CPUs x 104 B x 30 s ~ 7 MB.
//!
//! (After this file lands, the OH-service injection route of the same
//! lane — perf_sample userspace probe via system/vendor image cfg
//! injection — is RETIRED: six boot-verified dead ends, OH init
//! service-start semantics never fired the probe. The rig stays
//! archived in run/hotmap/ as the documented legacy item.)
#![forbid(unsafe_code)]

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Sample window seconds (config debug_bootsample_window_secs).
/// 0 = disabled.
static WINDOW_SECS: AtomicU32 = AtomicU32::new(0);
/// 0 = idle, 1 = recording, 2 = dumping, 3 = done.
static STATE: AtomicU32 = AtomicU32::new(0);
/// Deadline in jiffies (set at arm).
static DEADLINE_JIFFIES: AtomicU64 = AtomicU64::new(0);
/// Records captured (diagnostic).
static RECORDS: AtomicUsize = AtomicUsize::new(0);
/// Samples dropped for capacity (diagnostic).
static DROPPED: AtomicUsize = AtomicUsize::new(0);
/// Dump finished (file written or given up).
static DUMPED: AtomicBool = AtomicBool::new(false);
/// Bytes dumped.
static DUMP_BYTES: AtomicU64 = AtomicU64::new(0);

/// Per-CPU record buffer cap (bytes). 300 Hz x 30 s x ~104 B ~ 936 KB.
const CPU_BUF_CAP: usize = 1_500_000;
/// Callchain frames per sample.
const FRAMES: usize = 8;
/// PERF_RECORD_SAMPLE.
const REC_SAMPLE: u32 = 9;
/// PERF_CONTEXT_KERNEL / _USER lead words (uapi top-band markers).
const CTX_KERNEL: u64 = 0xFFFF_FFFF_FFFF_FF80;
const CTX_USER: u64 = 0xFFFF_FFFF_FFFF_FF00;

pub(crate) fn recording() -> bool {
    STATE.load(Ordering::Acquire) == 1
}

/// Called from `perf::softirq_tick` (softirq context, alloc allowed
/// there) once per tick charge while recording. `fp` is the stashed
/// frame pointer of the interrupted context; `walk` dispatches the
/// frame-pointer callchain (perf's walkers, made pub(crate)).
pub(crate) fn on_charge(
    pc: u64,
    fp: u64,
    mode: u8,
    tid: u32,
    tgid: u32,
    walk: &dyn Fn(u64, &mut [u64; crate::perf::MAX_CALLCHAIN]) -> usize,
) {
    let c = crate::arch::cpu_id() as usize;
    if c >= crate::config::MAX_CPUS {
        return;
    }
    // Kernel-mode samples: chain = kernel frames. User-mode: user
    // frames. misc bit0 = kernel cpumode (the report tool's filter).
    // Walk the full perf chain depth, keep the first FRAMES frames.
    let mut full = [0u64; crate::perf::MAX_CALLCHAIN];
    let n_full = walk(fp, &mut full);
    let is_kernel = mode == crate::perf::MODE_KERNEL;
    let _ = tgid;
    let n = n_full.min(FRAMES);
    let frames = &full[..n];

    let body = 8 /*ip*/ + 8 /*tid+pad*/ + 8 /*nr*/ + 8 /*ctx*/ + 8 * n;
    let size = (8 + body) as u16; // header included

    let mut rec: Vec<u8> = Vec::with_capacity(body + 8);
    rec.extend_from_slice(&REC_SAMPLE.to_le_bytes());
    rec.extend_from_slice(&(if is_kernel { 1u16 } else { 0u16 }).to_le_bytes());
    rec.extend_from_slice(&size.to_le_bytes());
    rec.extend_from_slice(&pc.to_le_bytes());
    rec.extend_from_slice(&tid.to_le_bytes());
    rec.extend_from_slice(&[0u8; 4]); // tid pad to u64
    rec.extend_from_slice(&(n as u64).to_le_bytes());
    rec.extend_from_slice(&(if is_kernel { CTX_KERNEL } else { CTX_USER }).to_le_bytes());
    for f in frames {
        rec.extend_from_slice(&f.to_le_bytes());
    }

    {
        let mut buf = CPU_BUF[c].lock();
        if let Some(v) = buf.as_mut() {
            if v.len() + rec.len() <= CPU_BUF_CAP {
                v.extend_from_slice(&rec);
                RECORDS.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

/// Arm from the config (called once from the boot composition, before
/// the window should start counting). The window is the
/// debug_bootsample_window_secs config value; 0 leaves the sampler
/// compiled but idle.
pub fn init() {
    let secs = if crate::config::DEBUG_BOOTSAMPLE_WINDOW_SECS > u32::MAX as usize {
        0
    } else {
        crate::config::DEBUG_BOOTSAMPLE_WINDOW_SECS as u32
    };
    if secs == 0 {
        return;
    }
    WINDOW_SECS.store(secs, Ordering::Relaxed);
    for slot in CPU_BUF.iter() {
        *slot.lock() = Some(Vec::with_capacity(CPU_BUF_CAP / 4));
    }
    let deadline =
        crate::drivers::timer::get_jiffies() + secs as u64 * crate::config::KERNEL_HZ as u64;
    DEADLINE_JIFFIES.store(deadline, Ordering::Relaxed);
    STATE.store(1, Ordering::Release);
    // Keep the tick dependent while recording (the perf tick-dep gate
    // reads perf::ARMED; with no userspace event the counter would
    // otherwise stay 0 and nohz could stop the ticks we sample with).
    for _ in 0..crate::config::MAX_CPUS {
        crate::perf::boot_arm_bump();
    }
    let _ = crate::process::kthread::kernel_thread(
        dump_thread_fn,
        core::ptr::null_mut(),
        0,
        "bootsample",
    );
    crate::println!("bootsample: armed window={}s dump=/data/perf.data", secs);
}

/// Dump kthread: sleep to the deadline (the klogd one-shot-timer wake
/// discipline), then serialize to /data/perf.data and power off.
extern "C" fn dump_thread_fn(_arg: *mut core::ffi::c_void) -> i32 {
    use crate::process::task::TaskState;
    let deadline = DEADLINE_JIFFIES.load(Ordering::Acquire);
    loop {
        if crate::process::kthread::kthread_should_stop() {
            return 0;
        }
        if crate::drivers::timer::get_jiffies() >= deadline {
            break;
        }
        let target = deadline;
        let timer_id =
            crate::timer::add_timer_wakeup(target, crate::process::current_pid());
        crate::sched::current().map(|t| t.set_state(TaskState::new(TaskState::INTERRUPTIBLE)));
        if crate::drivers::timer::get_jiffies() >= target {
            crate::sched::current().map(|t| t.set_state(TaskState::new(TaskState::RUNNING)));
        } else {
            crate::arch::cpu::restore_irq(true);
            crate::sched::schedule();
            if crate::timer::timer_pending(timer_id) {
                crate::timer::del_timer(timer_id);
            }
        }
    }
    STATE.store(2, Ordering::Release);
    // disarm: ticks stop charging
    for _ in 0..crate::config::MAX_CPUS {
        crate::perf::boot_arm_drop();
    }

    let mut blob = Vec::new();
    for slot in CPU_BUF.iter() {
        let buf = slot.lock();
        if let Some(v) = buf.as_ref() {
            blob.extend_from_slice(v);
        }
    }
    let records = RECORDS.load(Ordering::Relaxed);

    // /data is mounted by OH init's pre-init job a couple seconds into
    // the boot; the window end is past that on every observed boot —
    // retry anyway (bounded) in case a slow boot lands the window end
    // before the mount.
    let mut wrote = 0usize;
    for _ in 0..60 {
        if dump_write(&blob) {
            wrote = blob.len();
            break;
        }
        // one second, the klogd sleep discipline
        let target = crate::drivers::timer::get_jiffies() + crate::config::KERNEL_HZ as u64;
        let timer_id = crate::timer::add_timer_wakeup(target, crate::process::current_pid());
        crate::sched::current().map(|t| t.set_state(TaskState::new(TaskState::INTERRUPTIBLE)));
        if crate::drivers::timer::get_jiffies() >= target {
            crate::sched::current().map(|t| t.set_state(TaskState::new(TaskState::RUNNING)));
        } else {
            crate::arch::cpu::restore_irq(true);
            crate::sched::schedule();
            if crate::timer::timer_pending(timer_id) {
                crate::timer::del_timer(timer_id);
            }
        }
    }
    DUMP_BYTES.store(wrote as u64, Ordering::Relaxed);
    DUMPED.store(true, Ordering::Release);
    crate::println!(
        "BOOTSAMPLE DONE records={} bytes={} dropped={}",
        records,
        wrote,
        DROPPED.load(Ordering::Relaxed)
    );
    // Sampler boots are one-shot: power down so the host driver can
    // collect /data/perf.data (the S5 edge exits QEMU cleanly).
    crate::process::reboot::init_exited_fallback_cascade();
    0
}

fn dump_write(blob: &[u8]) -> bool {
    let Some(fs_ptr) = crate::fs::ext4::get_ext4_fs() else {
        crate::println!("BOOTSAMPLE diag: no global ext4 fs");
        return false;
    };
    if fs_ptr.is_null() {
        return false;
    }
    let fs = crate::fs::edges::static_ref_unchecked(fs_ptr as *mut crate::fs::ext4::Ext4FileSystem);
    crate::println!(
        "BOOTSAMPLE diag: fs instance = {:#x} blob={}B",
        fs_ptr as usize,
        blob.len()
    );
    // Path identity probe: the guest's /data is the data image's ROOT,
    // so the in-fs path is /perf.data; the legacy /data/perf.data shape
    // is probed too so the first diagnostic boot settles the question.
    for path in ["/perf.data", "/data/perf.data"] {
        match fs.lookup_path(path) {
            Ok((ino, inode)) => crate::println!(
                "BOOTSAMPLE diag: lookup {} -> ino={} size={}",
                path,
                ino,
                inode.get_size()
            ),
            Err(e) => crate::println!("BOOTSAMPLE diag: lookup {} -> err={}", path, e),
        }
    }
    // Chunked write with explicit yields between chunks: a multi-MB
    // ext4 write holds the CPU for whole RCU grace periods and the
    // fdreap sleepy grace stalls around it (observed as RCU-GP-BOUND
    // storms for seconds after the wake). Each chunk boundary is an
    // explicit quiescent point — the kthread switches out, the grace
    // period completes, the write keeps flowing. Preferred in-fs path
    // first, legacy fallback second.
    for path in ["/perf.data", "/data/perf.data"] {
        let ino = match fs.lookup_path(path) {
            Ok((ino, _inode)) => ino,
            Err(_) => match crate::fs::ext4::create_file(path, 0o644) {
                Ok(vfs_inode) => {
                    crate::println!("BOOTSAMPLE diag: created {}", path);
                    vfs_inode.ino as u32
                }
                Err(e) => {
                    crate::println!("BOOTSAMPLE diag: create {} -> err={}", path, e);
                    continue;
                }
            },
        };
        const CHUNK: usize = 64 * 1024;
        let mut off = 0usize;
        let mut written = 0usize;
        let mut failed = false;
        while off < blob.len() {
            let end = (off + CHUNK).min(blob.len());
            let n = crate::fs::ext4::file::ext4_kernel_write_at(
                fs,
                ino,
                off as u64,
                &blob[off..end],
            );
            if n <= 0 {
                crate::println!("BOOTSAMPLE diag: write {} chunk at {} failed", path, off);
                failed = true;
                break;
            }
            written += n as usize;
            off += n as usize;
            crate::sched::yield_cpu();
        }
        crate::println!("BOOTSAMPLE diag: write {} -> {} B", path, written);
        if written > 0 && !failed {
            // Durability: the module doc promises "fsynced before typical
            // watchdog times" but nothing synced — the S5 edge exits QEMU
            // without flushing the page cache, and the raw image kept the
            // directory entry with zero data blocks (the host-side
            // perf_report.py saw an empty dump). Sync(2) core, same
            // contract sys_sync runs.
            let _ = crate::fs::vfs::sync_dirty_filesystems();
            return true;
        }
    }
    false
}

const DUMP_PATH: &str = "/data/perf.data";

/// Per-CPU record buffers (own lock per CPU — a tick-context append
/// never contends with another CPU).
static CPU_BUF: [crate::sync::spinlock::Spinlock<Option<Vec<u8>>>; crate::config::MAX_CPUS] =
    [const { crate::sync::spinlock::Spinlock::new(None) }; crate::config::MAX_CPUS];

