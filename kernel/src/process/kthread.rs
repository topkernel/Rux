//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Kernel thread subsystem
//!
//! Provides `kernel_thread()` and simplified `kthread` API for creating
//! kernel-mode threads. Used by ksoftirqd and other kernel services.

#![forbid(unsafe_code)]
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use crate::sync::spinlock::Spinlock;

use crate::process::task::{self, Task};
use crate::sched;

// ============================================================================
// Kthread info storage
// ============================================================================

/// Per-thread kthread state, stored in a static map keyed by PID
struct KthreadInfo {
    /// Whether kthread_stop() has been called
    should_stop: AtomicBool,
    /// Return value from the thread function
    result: AtomicI32,
    /// Thread name (shown as "Name:"/comm in /proc like Linux kthreads)
    name: &'static str,
}

/// Static map: PID → KthreadInfo
static KTHREAD_MAP: Spinlock<BTreeMap<u32, KthreadInfo>> = Spinlock::new(BTreeMap::new());

// ============================================================================
// Kernel thread creation
// ============================================================================

/// Create a kernel thread (without making it runnable).
///
/// Allocates a new task and sets it up as a kernel thread with
/// `ret_from_fork_kernel_asm` as entry point, but does NOT enqueue it:
/// the task stays TASK_NEW and invisible to every scheduler pick. Use
/// this when the caller must finish setup (e.g. `kthread_bind`) before
/// the thread becomes runnable — enqueue with [`kthread_enqueue`].
///
/// `kthread_run_on_cpu` is the packaged create+bind+enqueue form.
///
/// # Arguments
/// - `fn_ptr`: Thread function (`extern "C" fn(*mut core::ffi::c_void) -> i32`)
/// - `arg`: Argument passed to the thread function
/// - `name`: Human-readable name (stored in KthreadInfo for debugging)
///
/// # Returns
/// Reference to the new Task, or None on failure.
///
/// # Safety
/// Must be called from process context (after scheduler init). Checked
/// through the reference's might_sleep discipline (a nonzero preempt
/// count splats `MIGHT-SLEEP-ATOMIC site=kthread_create`).
pub fn kernel_thread_create(
    fn_ptr: extern "C" fn(*mut core::ffi::c_void) -> i32,
    arg: *mut core::ffi::c_void,
    name: &'static str,
) -> Option<&'static mut Task> {
    // The reference's kthread_create is process-context only (GFP_KERNEL
    // allocations and wait_for_completion under might_sleep; only
    // kthreadd ever runs the creation). Rux builds the task inline, on the
    // CALLER's stack, so the same rule is enforced the same way: a
    // nonzero preempt count here is the atomic-context spawn the
    // reference forbids. 2026-12-02: a lazy censusd spawn from the
    // periodic task dump, reached in idle context, built the task on an
    // idle stack (the idle-jump family).
    crate::interrupt::preempt::might_sleep_check("kthread_create");
    // 1. Allocate a task slot (includes kernel stack allocation)
    let task_ptr = sched::alloc_task_slot()?;
    // alloc_task_slot returns a valid, properly aligned slot with an
    // associated kernel stack (INV-PROC-BORROW-1's pre-enqueue arm).
    let task = crate::process::edges::borrow_task_mut(task_ptr);

    // 2. Mark as kernel thread
    task.set_ti_flag(task::task_flags::TaskFlags::PF_KTHREAD.bits());

    // 3. Compute pt_regs address before mutable borrow (pt_regs takes &self)
    let pt_regs_ptr = task.pt_regs();
    let pid = task.pid();

    // 4. Zero out pt_regs (clean slate for ret_from_exception)
    // SAFETY: pt_regs_ptr points to the saved-register area at the top of the
    // kernel stack allocated by alloc_task_slot; size matches PtRegs layout.
    //
    // write_bytes' third argument is the ELEMENT count, not the byte
    // count: the old form passed size_of::<PtRegs>() ELEMENTS through a
    // *mut PtRegs — 168*168 = 28,224 bytes on x86_64 (288*288 = 82,944
    // on riscv64, 320*320 = 102,400 on aarch64) — zeroing ~27-100 KB
    // PAST the frame, off the top of the kthread's stack slot into
    // unrelated memory. Every kthread creation stamped zeros over
    // whatever followed the stack block; when the layout put a live
    // buffer-cache page there, whole inode-table blocks read back
    // zeroed (the block-280 /usr/include/linux ENOTDIR family that
    // forced the lock-free dentry-walk revert — walk+SMP2 landed the
    // klogd stack directly under the kmsg inode block's buffer; A/B on
    // an otherwise identical binary with this length patched
    // 0x6e40 -> 0xa8 went 6/6 corrupt to 6/6 clean). Cast to *mut u8 so
    // the count reads as bytes.
    crate::process::edges::zero_bytes(
        pt_regs_ptr as *mut u8,
        core::mem::size_of::<crate::arch::pt_regs::PtRegs>(),
    );

    // 4b. Mark the frame supervisor-mode so the return path stays in
    //     kernel mode (kernel threads never enter user mode)
    // pt_regs_ptr was just zeroed above and points to valid memory on
    // the kernel stack (INV-PROC-FRAME-1's write arm).
    crate::process::edges::frame_mut(pt_regs_ptr).mark_kernel_frame();

    // 5. Set up thread context for ret_from_fork_kernel_asm
    //    - thread.ra = entry point
    //    - thread.sp = pt_regs at stack top
    //    - thread.s[0] = fn_ptr (restored to s0, read by asm)
    //    - thread.s[1] = arg    (restored to s1, read by asm)
    extern "C" {
        /// riscv64 kernel-thread trampoline (reads fn/arg from s0/s1).
        #[cfg(feature = "riscv64")]
        fn ret_from_fork_kernel_asm();
        /// x86_64 kernel-thread trampoline: schedule_tail, then calls
        /// fn(arg) via ret_from_fork_kernel_helper (fn/arg arrive in the
        /// switch-restored r12/r13).  Must NOT be ret_from_fork — that
        /// path returns through trap_exit's iretq, which for a kernel
        /// thread pops the zeroed supervisor pt_regs and executes RIP=0
        /// (the boot-time triple fault).
        #[cfg(feature = "x86_64")]
        fn ret_from_fork_kernel();
        /// aarch64 kernel-thread trampoline: schedule_tail, then the
        /// helper runs fn(arg) (fn/arg arrive in the switch-restored
        /// x19/x20 from thread.s[0]/s[1]) and do_exit.
        #[cfg(feature = "aarch64")]
        fn ret_from_fork_kernel_asm();
    }
    {
        let thread = task.thread_mut();
        #[cfg(feature = "riscv64")]
        {
            thread.ra = ret_from_fork_kernel_asm as u64;
            thread.sp = pt_regs_ptr as u64;
            thread.s[0] = fn_ptr as u64;
            thread.s[1] = arg as u64;
        }
        #[cfg(feature = "x86_64")]
        {
            // Contract pinned by trap.S ret_from_fork_kernel: after
            // __switch_to restores the callee-saved set, R12 = fn,
            // R13 = fn_arg, RSP = the scratch pt_regs at thread.sp; the
            // trampoline calls schedule_tail then the helper (which
            // runs fn and do_exit).  Landing on ret_from_fork instead
            // would trap_exit the ZEROED scratch frame — RIP 0, SP 0
            // (tripped by the first kthread an SMP secondary picked up).
            thread.callee.ret_addr = ret_from_fork_kernel as u64;
            thread.sp = pt_regs_ptr as u64;
            thread.callee.r12 = fn_ptr as u64;
            thread.callee.r13 = arg as u64;
        }
        #[cfg(feature = "aarch64")]
        {
            // Contract pinned by trap.S ret_from_fork_kernel_asm: after
            // __switch_to restores the callee-saved set, x19 = fn,
            // x20 = fn_arg, sp = the scratch pt_regs at thread.sp; the
            // trampoline calls schedule_tail then the helper (which
            // runs fn and do_exit). Landing on ret_from_fork instead
            // would eret the ZEROED supervisor scratch frame — pc 0
            // (same trap the x86_64 twin documented).
            thread.ra = ret_from_fork_kernel_asm as u64;
            thread.sp = pt_regs_ptr as u64;
            thread.s[0] = fn_ptr as u64;
            thread.s[1] = arg as u64;
        }
    }

    // 6. Task state: stays TASK_NEW (written by new_task_at) until the
    //    class insert flips it to RUNNING atomically with the linkage
    //    (R52 — the old explicit set_state(RUNNING) here re-opened the
    //    half-built-task-is-wakeable window between this line and the
    //    enqueue below).

    // 7. Store KthreadInfo
    {
        // comm mirrors the kthread name (Linux kthreads carry their name in
        // task_struct->comm) — the DFX task dumps and /proc then agree with
        // the KTHREAD_MAP name instead of printing empty comm= lines.
        let mut name_buf = [0u8; 16];
        let len = core::cmp::min(name.len(), 15);
        name_buf[..len].copy_from_slice(&name.as_bytes()[..len]);
        task.set_comm(&name_buf);
        let mut map = KTHREAD_MAP.lock();
        map.insert(pid, KthreadInfo {
            should_stop: AtomicBool::new(false),
            result: AtomicI32::new(0),
            name: name,
        });
    }

    // SAFETY: task_ptr still points to the valid Task allocated above;
    // the task is NOT enqueued — callers finish setup (e.g. bind), then
    // make it runnable via kthread_enqueue.
    Some(crate::process::edges::borrow_task_mut(task_ptr))
}

/// Enqueue a kthread created by [`kernel_thread_create`].
///
/// Makes the task visible to the scheduler (TASK_NEW -> RUNNING happens
/// atomically with the class insert inside enqueue_task). On a refused
/// insert the half-built kthread is unwound exactly like an in-line
/// enqueue refusal (R52 tripwire) and None is returned.
pub fn kthread_enqueue(task: &'static mut Task) -> Option<&'static mut Task> {
    let pid = task.pid();
    let task_ptr = task as *mut Task;
    // R52: CHECK the insert — a refused enqueue must unwind the kthread
    // (hash/pid/slot + the KTHREAD_MAP entry), never leave a
    // constructed-but-unschedulable task behind (fork.rs has the twin).
    if !sched::enqueue_task(task) {
        crate::pr_warn!(
            "kthread: enqueue refused for pid={} — unwinding (R52 tripwire)",
            pid
        );
        {
            let mut map = KTHREAD_MAP.lock();
            map.remove(&pid);
        }
        // task_ptr was returned by alloc_task_slot and never enqueued;
        // unwind mirrors the fork.rs failure paths (hash first, then the
        // stack — R7-B3/R33-pre discipline).
        {
            crate::process::pid_hash::pid_hash_remove(pid);
            crate::process::edges::borrow_task_mut(task_ptr).free_kernel_stack();
            crate::process::pid::free_pid(pid);
            crate::sched::free_task_slot(task_ptr);
        }
        return None;
    }
    // SAFETY: task_ptr still points to the valid Task; the enqueue consumed
    // the mutable borrow but the allocation persists.
    Some(crate::process::edges::borrow_task_mut(task_ptr))
}

/// Create a kernel thread and enqueue it (the historical single-call form).
///
/// Equivalent to [`kernel_thread_create`] followed by [`kthread_enqueue`];
/// the task becomes pickable the moment this returns.
pub fn kernel_thread(
    fn_ptr: extern "C" fn(*mut core::ffi::c_void) -> i32,
    arg: *mut core::ffi::c_void,
    _flags: u32,
    name: &'static str,
) -> Option<&'static mut Task> {
    kernel_thread_create(fn_ptr, arg, name).and_then(kthread_enqueue)
}

/// Create a CPU-bound kernel thread: create (not runnable) -> bind ->
/// enqueue. Binding BEFORE the first enqueue is the only race-free
/// shape once secondaries are online: they take timer interrupts from
/// the moment secondary_cpu_entry() runs, so a task that is linked
/// into the runqueue and then dequeued / re-bound / re-enqueued races
/// their picks — the smp8 ksoftirqd bring-up corruption (R74
/// SLOTLESS-TP storm, R83 ti_kernel_sp smears, idle-slot splits).
/// Linux parity: kthread_create + kthread_bind + wake_up_process.
pub fn kthread_run_on_cpu(
    fn_ptr: extern "C" fn(*mut core::ffi::c_void) -> i32,
    arg: *mut core::ffi::c_void,
    name: &'static str,
    cpu: usize,
) -> Option<&'static mut Task> {
    let task = kernel_thread_create(fn_ptr, arg, name)?;
    kthread_bind(task, cpu);
    kthread_enqueue(task)
}

/// Create and immediately wake a kernel thread.
///
/// Convenience wrapper around `kernel_thread()`.
#[inline]
pub fn kthread_run(
    fn_ptr: extern "C" fn(*mut core::ffi::c_void) -> i32,
    arg: *mut core::ffi::c_void,
    name: &'static str,
) -> Option<&'static mut Task> {
    kernel_thread(fn_ptr, arg, 0, name)
}

// ============================================================================
// Kthread control
// ============================================================================

/// Check if the current kernel thread should stop.
///
/// Call this in your kernel thread's main loop.
/// Returns `true` if `kthread_stop()` has been called.
pub fn kthread_should_stop() -> bool {
    let pid = crate::process::current_pid();
    let map = KTHREAD_MAP.lock();
    match map.get(&pid) {
        Some(info) => info.should_stop.load(Ordering::Acquire),
        None => false,
    }
}

/// A kernel thread's name (procfs comm: /proc/[pid]/status "Name:",
/// /proc/[pid]/comm and field 2 of /proc/[pid]/stat).
pub fn kthread_name(pid: u32) -> Option<&'static str> {
    let map = KTHREAD_MAP.lock();
    map.get(&pid).map(|info| info.name)
}

/// Signal a kernel thread to stop and wait for it to exit.
///
/// Sets the should_stop flag and wakes the thread.
/// Returns the thread's exit code.
///
/// # Note
/// In the current BKL environment, this must be called carefully
/// to avoid deadlock. The caller should ensure BKL is released
/// before calling if the target thread might hold it.
pub fn kthread_stop(task: &mut Task) -> i32 {
    let pid = task.pid();

    // Set should_stop flag
    {
        let map = KTHREAD_MAP.lock();
        if let Some(info) = map.get(&pid) {
            info.should_stop.store(true, Ordering::Release);
        }
    }

    // Wake the thread if sleeping
    let task_ptr: *mut Task = task as *mut Task;
    Task::wake_up(task_ptr);

    crate::pr_info!("kthread: stop requested for pid={}", pid);

    // Wait for the thread to reach a terminal state (ZOMBIE or DEAD).
    // Yield CPU each iteration to avoid busy-spinning.
    while !task.state().is_dead() {
        crate::sched::yield_cpu();
    }

    // Clean up KthreadInfo
    {
        let mut map = KTHREAD_MAP.lock();
        map.remove(&pid);
    }

    task.exit_code()
}

/// Bind a kernel thread to a specific CPU.
///
/// Must be called before the thread is first scheduled (i.e., right after
/// `kernel_thread()` returns, before it runs).
pub fn kthread_bind(task: &mut Task, cpu: usize) {
    let mask = if cpu < 32 { 1u32 << cpu } else { 0u32 };
    task.set_cpus_allowed(mask);
    task.set_ti_cpu(cpu as i32);
}
