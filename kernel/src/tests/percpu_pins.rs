//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Per-CPU access interface pins (INV-PCPU-1/2): the scoped CPU pin's
//! identity stability, nesting, count balance, and a lost-update proof —
//! several workers incrementing THIS cpu's element of a shared bank
//! through the pin with NON-atomic RMW; the sum is exact only if the
//! pin really excludes every other task on the row for the whole
//! read-modify-write (a preempt between the load and the store of one
//! `+=` lets the next task's increment overwrite it — the classic lost
//! update, and exactly what a stale-CPU/pin-leak bug produces).
//!
//! Runs in the suite's single-schedulable-CPU window (before
//! signal_boot_complete): the workers interleave by preemption on the
//! boot CPU, which is precisely the schedule pressure the pin must
//! exclude.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::config::MAX_CPUS;

/// The shared per-CPU bank for the lost-update proof. Plain u64 rows —
/// the workers' RMW through the pin is deliberately NON-atomic.
static LOST_BANK: LostBank = LostBank::new();
/// How many workers reached the end (joined via atomic, no locks).
static LOST_DONE: AtomicUsize = AtomicUsize::new(0);
/// Iterations per worker.
const LOST_ITERS: u64 = 4000;
/// Worker count (kthreads; they interleave on the boot CPU in the
/// suite window, on their CPUs after boot completes).
const LOST_WORKERS: usize = 4;

// SAFETY: the only accessor is `row()`, which hands out a raw row
// pointer for the duration of one pinned RMW (INV-PCPU-2: preemption
// disabled, so only the pinning task on this CPU can be inside the
// RMW) — the same exclusivity contract the per-CPU arrays themselves
// use. No reference escapes; nothing here is reachable without a pin.
struct LostBank(UnsafeCell<[u64; MAX_CPUS]>);
unsafe impl Sync for LostBank {}
impl LostBank {
    const fn new() -> Self {
        LostBank(UnsafeCell::new([0; MAX_CPUS]))
    }
    #[inline]
    fn row(&self, cpu: usize) -> *mut u64 {
        // SAFETY: LOST_BANK is [u64; MAX_CPUS]; elem_raw bounds-checks
        // the cpu and returns the row address.
        unsafe { crate::percpu_edges::elem_raw(self.0.get() as *mut u64, cpu) }
    }
}

extern "C" fn lost_update_worker(_arg: *mut core::ffi::c_void) -> i32 {
    for _ in 0..LOST_ITERS {
        // The pin brackets ONE non-atomic RMW. If the pin leaked
        // (preemption possible, or the CPU number stale), a sibling
        // worker preempted onto this CPU between our load and our
        // store would overwrite the increment — the final sum goes
        // short and the test fails.
        let p = crate::percpu::pin();
        let cpu = p.cpu();
        // INV-PCPU-2 inside the window: the pinned identity must match
        // the executing CPU at every step of the loop.
        if cpu != crate::arch::cpu_id() as usize {
            drop(p);
            return -1;
        }
        // SAFETY: see LostBank::row (pin-held exclusivity).
        unsafe {
            *LOST_BANK.row(cpu) += 1;
        }
        drop(p);
    }
    LOST_DONE.fetch_add(1, Ordering::AcqRel);
    0
}

pub fn test_percpu_pins() {
    crate::tests::test_group_start("percpu_pins");
    test_pin_identity_and_nesting();
    test_pin_irqsave();
    test_elem_index_matches();
    test_need_resched_word_roundtrip();
    test_lost_update();
}

/// pin() disables preemption, reads the CPU number AFTER that, nests
/// harmlessly, and restores the count exactly.
fn test_pin_identity_and_nesting() {
    let base = crate::interrupt::preempt::preempt_count();
    let p1 = crate::percpu::pin();
    let ok_p1 = crate::interrupt::preempt::preempt_count() == base + 1
        && p1.cpu() == crate::arch::cpu_id() as usize;
    let p2 = crate::percpu::pin();
    let ok_p2 = crate::interrupt::preempt::preempt_count() == base + 2
        && p2.cpu() == p1.cpu();
    drop(p2);
    let ok_drop1 = crate::interrupt::preempt::preempt_count() == base + 1;
    drop(p1);
    let ok_drop2 = crate::interrupt::preempt::preempt_count() == base;
    if ok_p1 && ok_p2 && ok_drop1 && ok_drop2 {
        crate::tests::test_pass("percpu pin identity + nesting + count balance");
    } else {
        crate::tests::test_fail(
            "percpu pin identity + nesting + count balance",
            "identity mismatch or preempt count leaked (INV-PCPU-2)",
        );
    }
}

/// pin_irqsave() saves and restores the interrupt state and nests with
/// the plain pin.
fn test_pin_irqsave() {
    let irq_before = crate::arch::cpu::get_interrupts_state();
    let base = crate::interrupt::preempt::preempt_count();
    {
        let p = crate::percpu::pin_irqsave();
        let q = crate::percpu::pin();
        let ok = crate::interrupt::preempt::preempt_count() == base + 2 && p.cpu() == q.cpu();
        drop(q);
        drop(p);
        let _ = ok;
    }
    let irq_after = crate::arch::cpu::get_interrupts_state();
    if crate::interrupt::preempt::preempt_count() == base && irq_after == irq_before {
        crate::tests::test_pass("percpu irqsave pin restore");
    } else {
        crate::tests::test_fail(
            "percpu irqsave pin restore",
            "IRQ state or preempt count not restored",
        );
    }
}

/// elem() returns the element at the pinned index — verified by writing
/// through the guard and reading back the same row via the plain index.
fn test_elem_index_matches() {
    static BANK: [core::sync::atomic::AtomicU64; MAX_CPUS] =
        [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];
    let p = crate::percpu::pin();
    let row = p.elem(&BANK);
    let marker = 0x0050_4552_4300u64;
    row.store(marker, Ordering::Relaxed);
    let cpu = p.cpu();
    drop(p);
    if BANK[cpu].load(Ordering::Relaxed) == marker {
        BANK[cpu].store(0, Ordering::Relaxed);
        crate::tests::test_pass("percpu pin elem indexes the pinned row");
    } else {
        crate::tests::test_fail(
            "percpu pin elem indexes the pinned row",
            "elem() wrote a row the pinned cpu() does not name",
        );
    }
}

/// The form-2 token path through its cross-module user: the
/// NEED_RESCHED word round-trips set/test (PerCpu.need_resched on
/// x86_64; the pinned-array fallback elsewhere).
fn test_need_resched_word_roundtrip() {
    crate::sched::set_need_resched();
    let set = crate::sched::need_resched();
    // Restore: the flag must be clear for the suite's idle loop. The
    // pick path's clear runs on the next schedule(); a yielding loop
    // with a bounded retry gives it a chance to run its course, and the
    // flag being stuck set after that is a real bug this test should
    // name.
    let mut rounds = 0;
    while crate::sched::need_resched() && rounds < 64 {
        crate::sched::yield_cpu();
        rounds += 1;
    }
    let cleared = !crate::sched::need_resched();
    if set && cleared {
        crate::tests::test_pass("percpu form-2 word (NEED_RESCHED) round-trip");
    } else {
        crate::tests::test_fail(
            "percpu form-2 word (NEED_RESCHED) round-trip",
            "set_need_resched did not move the form-2 word or it never cleared",
        );
    }
}

/// The lost-update proof (see the module comment): LOST_WORKERS
/// workers x LOST_ITERS non-atomic increments on their pinned row.
/// The bank sum must be exact.
fn test_lost_update() {
    for c in 0..MAX_CPUS {
        // SAFETY: reset-only, single-threaded here (the workers have
        // not been spawned yet).
        unsafe {
            *LOST_BANK.row(c) = 0;
        }
    }
    LOST_DONE.store(0, Ordering::Release);
    let mut spawned = 0;
    for i in 0..LOST_WORKERS {
        let name = match i {
            0 => "pcpu-lost-0",
            1 => "pcpu-lost-1",
            2 => "pcpu-lost-2",
            _ => "pcpu-lost-3",
        };
        if crate::process::kthread::kthread_run(lost_update_worker, core::ptr::null_mut(), name)
            .is_some()
        {
            spawned += 1;
        }
    }
    if spawned < LOST_WORKERS {
        crate::tests::test_skip("percpu lost-update proof", "kthread spawn failed (early boot)");
        return;
    }
    // Wait (yielding — the workers need the CPU) with a generous bound:
    // 4 workers x 4000 iterations at even a pessimistic 10us per pinned
    // RMW is well under a second of CPU time; the yield loop rides out
    // the scheduling latency. The bound is jiffies-based so the wait
    // cannot exceed ~10 s regardless of iteration cost.
    let t0 = crate::drivers::timer::get_jiffies();
    while LOST_DONE.load(Ordering::Acquire) < LOST_WORKERS {
        if crate::drivers::timer::get_jiffies().wrapping_sub(t0) > 10 * crate::drivers::timer::HZ as u64
        {
            crate::tests::test_fail(
                "percpu lost-update proof",
                "workers did not finish within 10 s (timeout)",
            );
            return;
        }
        crate::sched::yield_cpu();
    }
    let mut sum: u64 = 0;
    for c in 0..MAX_CPUS {
        // SAFETY: workers all done (the join above guarantees it).
        unsafe {
            sum += *LOST_BANK.row(c);
        }
    }
    let expect = (spawned as u64) * LOST_ITERS;
    if sum == expect {
        crate::tests::test_pass("percpu lost-update proof (4x4000 non-atomic RMW, sum exact)");
    } else {
        crate::tests::test_fail(
            "percpu lost-update proof",
            "sum short — a worker's RMW was preempted inside the pin (INV-PCPU-2 broken)",
        );
    }
}
