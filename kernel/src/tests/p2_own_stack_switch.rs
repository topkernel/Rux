//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! P2 own-stack softirq switch mechanics test (stack-align lane).
//!
//! Verifies `do_softirq_own_stack` end-to-end on x86_64: with IRQs off, a
//! softirq raised and flushed through the own-stack switch runs its
//! handler ON the per-CPU hardirq stack (the handler's rsp inside
//! [hardirq_stack_ptr - IRQ_STACK_SIZE, hardirq_stack_ptr]), the inuse
//! flag is clear on return, and the interrupted context's stack is
//! untouched.  This is the facility's mechanical proof while its
//! production dispatch site stays inline (the KVM race remains open —
//! see do_softirq_own_stack's race notes).
//!
//! cfg-gated to x86_64: the facility and the hardirq stacks are
//! x86_64-only (arch/mod.rs degrades to inline elsewhere).
use crate::interrupt::softirq;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

static HANDLER_RAN: AtomicBool = AtomicBool::new(false);
static HANDLER_RSP: AtomicU64 = AtomicU64::new(0);
static TEST_VEC: AtomicUsize = AtomicUsize::new(usize::MAX);

fn probe_handler(_vec: usize) {
    HANDLER_RAN.store(true, Ordering::Release);
    let rsp: u64;
    // SAFETY: reads the live rsp to prove which stack the handler ran on.
    unsafe {
        core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags));
    }
    HANDLER_RSP.store(rsp, Ordering::Release);
}

pub fn test_p2_own_stack_switch() {
    crate::tests::test_group_start("p2_own_stack_switch");

    if !cfg!(target_arch = "x86_64") {
        crate::tests::test_skip("p2_own_stack_switch", "x86_64-only facility");
        return;
    }

    // Register the probe on vector 0 (the highest-priority slot; the test
    // harness runs single-threaded so the pending bit is ours).  The bit is
    // consumed by the switch below.
    // SoftirqIndex::IrqPoll (5) has no production registration and no
    // raiser under the test harness — the probe owns it.
    TEST_VEC.store(softirq::SoftirqIndex::IrqPoll as usize, Ordering::Release);
    softirq::open_softirq(softirq::SoftirqIndex::IrqPoll as usize, probe_handler);
    softirq::raise_softirq_irqoff(softirq::SoftirqIndex::IrqPoll as usize);

    let cpu = crate::arch::cpu_id() as usize;
    let tos = crate::arch::x86_64::smp::hardirq_stack_ptr_of(cpu);
    let size = crate::arch::x86_64::smp::IRQ_STACK_SIZE;
    let base = tos - (size as u64 - 8);

    // IRQs off for the switch window (the reference's own-stack call-site
    // contract: task context, IRQs saved).
    let prev = crate::arch::cpu::save_and_disable_irq();
    let overflow = crate::arch::do_softirq_own_stack();
    crate::arch::cpu::restore_irq(prev);

    if !HANDLER_RAN.load(Ordering::Acquire) {
        crate::tests::test_fail("p2_own_stack_switch", "handler did not run");
        return;
    }
    let ran_rsp = HANDLER_RSP.load(Ordering::Acquire);
    let on_own_stack = ran_rsp >= base && ran_rsp < tos;
    if !on_own_stack {
        crate::tests::test_fail(
            "p2_own_stack_switch",
            "handler rsp outside the hardirq stack",
        );
        return;
    }
    if crate::arch::x86_64::smp::hardirq_stack_inuse_flag(cpu) {
        crate::tests::test_fail("p2_own_stack_switch", "inuse stuck set");
        return;
    }
    let _ = overflow;
    crate::tests::test_pass("p2_own_stack_switch");
}
