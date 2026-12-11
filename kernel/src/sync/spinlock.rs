//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Spinlock with preempt / IRQ / BH variants.
//!
//! API:
//!   lock()          — preempt disable + lock
//!   lock_irq()      — disable interrupts + preempt disable + lock
//!   lock_irqsave()  — save interrupt state + disable + preempt disable + lock
//!   lock_bh()       — disable bottom-half (softirq) + lock
//!
//! Backend: TTAS (test-and-test-and-set) via compare_exchange.
//! Ticket lock causes interactive-input deadlock on QEMU
//! (likely QEMU's amoadd.w emulation bug), so TTAS is used for now.
//!
//! # Safety Invariants — Lock Ordering & Deadlock Prevention
//!
//! Lock nesting must always follow this outermost-to-innermost order.
//! Violating this order risks deadlock.
//!
//! ```text
//! Level 0 (outermost): IRQ disable (irq_save / irq)
//!   └── Level 1: preempt_disable
//!         ├── Level 2a: GRQ lock (sched/sched.rs)
//!         │     └── Level 3a: per-zone lock (mm/zone.rs)
//!         │     └── Level 3b: futex hash bucket lock (sync/futex.rs)
//!         │           └── Level 4: waiter slot lock
//!         ├── Level 2b: process tree lock (process/task.rs)
//!         ├── Level 2c: inode lock (fs/)
//!         └── Level 2d: dentry cache lock (fs/)
//! ```
//!
//! - **INV-LOCK-1**: `preempt_disable` must precede any spinlock acquire.
//!
//! - **INV-LOCK-2**: `irq_save` (or `irq`) must precede `preempt_disable`
//!   when both are needed.
//!
//! - **INV-LOCK-3**: Release order is the reverse: unlock → preempt_enable →
//!   irq_restore.
//!
//! - **INV-LOCK-4**: No lock acquisition cycles across levels (deadlock freedom).
//!   In particular, a Level-3 lock must never be acquired while holding a
//!   different Level-2 lock.
//!
//! - **INV-LOCK-5**: GRQ lock and futex hash bucket lock nesting direction is
//!   consistent: GRQ may nest inside futex bucket, but never the reverse.
//!
//! - **INV-LOCK-6** (virtio-blk ABBA fix): a wait-queue lock
//!   (`WaitQueueHead`'s internal `Spinlock<Vec<WaitQueueEntry>>`) must NEVER
//!   be acquired while holding a virtio driver lock (`VIRTIO_PCI_BLK_LOCK`,
//!   the MMIO device's `virtqueue` lock, `VIRTIO_*_PENDING`). Wait-queue
//!   wakeups run `sched::wake_up_process` (GRQ lock) per waiter while
//!   holding the wait-queue lock, so nesting it under a virtio lock builds
//!   the BLK→waitqueue convoy that froze GNOME final6 (deadlock watchdog:
//!   one CPU stuck on the virtio BSS lock, another on a heap wait-queue
//!   lock, timer IRQs stopped). Drivers must COLLECT completed work under
//!   their locks and deliver wakes OUTSIDE them (timer.rs R12-3 pattern);
//!   see drivers/virtio/mod.rs and `assert_no_virtio_lock`.
#![forbid(unsafe_code)]

// (INV-SPIN-1: the spinlock family — guards deref through the
// held-lock lifetime; the panic/deadlock-warn rows are PANIC-TIME
// BEST-EFFORT: they re-read the lock word and owner fields to print
// diagnostics while the machine is already failing — correctness is
// the pre-panic discipline, these reads tolerate garbage.)
use crate::sync::edges::rawspin_ref;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};
use core::sync::atomic::{AtomicU64, AtomicUsize};

// ==================== Acquire evidence (HEAL-GATE, 122nd) — DELETED ====================
// The per-CPU acquire-evidence stamps ({task, jiffies} published once per
// SPIN_PREEMPT_PERIOD from lock()'s contended loop) and their reader
// acquire_evidence_fresh() served ONE consumer: the tick-side PREEMPT-HEAL
// adjudication. The per-CPU migration (R85 legs) deleted the adjudicator and
// the stamps had zero readers left (heal-residue sweep, dbg-fill 2026-12-01):
// the family is gone, including the per-64K-spin write on the contended
// path. The R85 stale-claim/on-cpu recovery in sched/fair.rs is the
// surviving (correctness) machinery and does not consult this slot.
// ====================

// ==================== RawSpinlock (TTAS) ====================

// caller_return_address moved to crate::sync::edges (unsafe.rs) —
// mainline consolidation; the register-read contract lives with it.

/// Set by the panic handler before smp_send_stop: spinners see it and
/// park themselves (panic_smp_self_stop) instead of burning their cpu on
/// a lock whose holder is parked in the panic halt (the strand panic
/// halts cpu0 holding the GRQ; every other cpu spins on the GRQ word
/// forever — the observed full-machine freeze after the OH strand
/// panic).
pub static PANIC_IN_PROGRESS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub struct RawSpinlock {
    /// THE single authority for the lock's state: `0` = free,
    /// `cpu + 1` = held by `cpu` (grq-source-fix, 2026-11-19).
    ///
    /// The reference discipline (qspinlock's locked byte + tail cpu, and
    /// debug spinlocks' owner check) is that ONE word answers BOTH
    /// "is it held" and "by whom": the acquire is a single cmpxchg that
    /// publishes lock+owner together, and the release is a single
    /// ordered Release store of 0 that clears them together. An
    /// auxiliary "held" tracker written as a SECOND step (the round-6
    /// GRQ_HELD per-cpu bool) made the release interruptible between
    /// "tracker now says free" and "word still says held" — a fault in
    /// that window strands a word no tracker claims (the gl3 orphaned-
    /// word wedge: seven waiters, no holder, forever). With the owner
    /// IN the word there is no second authority that can disagree:
    /// any interruption before the release store leaves the word
    /// self-describing (owner = the interrupted cpu), and after it
    /// leaves nothing stranded. Ownership queries (`holder_cpu`,
    /// `held_by`) are DERIVED from this word and can never be stale
    /// relative to it.
    locked: AtomicU32,
    /// Deadlock diagnostics: holder's hart id + 1 (0 = free).  Written
    /// AFTER acquiring / cleared BEFORE releasing, so a concurrent reader
    /// may briefly see a stale value — fine for the watchdog print, which
    /// only needs "who held it when everything wedged".
    #[cfg(feature = "dfx-lock-owner")]
    pub(crate) owner: AtomicUsize,
    /// oh-crash 91st (leak hunt): LAST-acquire forensics — pid + call
    /// site + jiffies of the most recent acquire. NOT cleared on unlock
    /// (they name the acquirer even after a leaked/dropped unlock), at
    /// one relaxed store each on the acquire path.
    #[cfg(feature = "dfx-lock-owner")]
    acq_pid: AtomicU32,
    #[cfg(feature = "dfx-lock-owner")]
    acq_site: AtomicUsize,
    #[cfg(feature = "dfx-lock-owner")]
    acq_jiffies: AtomicU64,
}

impl RawSpinlock {
    /// R11 (deadlock-layer unblinding): the raw lock word for the
    /// deadlock dumps — 0 = free, 1 = held, ANYTHING ELSE = the word
    /// itself was scribbled (the acquire spin waits on this exact word,
    /// so garbage here wedges every waiter with no holder anywhere).
    /// One relaxed load; cold diagnostic paths only.
    pub fn locked_word(&self) -> u32 {
        self.locked.load(Ordering::Relaxed)
    }

    #[inline]
    pub const fn new() -> Self {
        Self {
            locked: AtomicU32::new(0),
            #[cfg(feature = "dfx-lock-owner")]
            owner: AtomicUsize::new(0),
            #[cfg(feature = "dfx-lock-owner")]
            acq_pid: AtomicU32::new(0),
            #[cfg(feature = "dfx-lock-owner")]
            acq_site: AtomicUsize::new(0),
            #[cfg(feature = "dfx-lock-owner")]
            acq_jiffies: AtomicU64::new(0),
        }
    }

    /// Record the holder (dfx-lock-owner feature only).
    #[inline]
    #[cfg(feature = "dfx-lock-owner")]
    fn record_owner(&self, ra: usize) {
        // cpu_id() is u64 on x86_64 / usize elsewhere — cast to the
        // owner slot's usize.
        self.owner.store((crate::arch::smp::cpu_id() + 1) as usize, Ordering::Relaxed);
        // Leak forensics (see field docs): last acquirer's pid + site.
        self.acq_pid.store(crate::process::current_pid(), Ordering::Relaxed);
        self.acq_site.store(ra, Ordering::Relaxed);
        self.acq_jiffies
            .store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
    }

    /// Clear the holder (dfx-lock-owner feature only).
    #[inline]
    #[cfg(feature = "dfx-lock-owner")]
    fn clear_owner(&self) {
        self.owner.store(0, Ordering::Relaxed);
    }

    // ---- owner-in-word: the single-authority protocol (grq-source-fix) --
    //
    // Word encoding: 0 = free, `cpu + 1` = held by `cpu`. Every protocol
    // operation publishes lock state and ownership in ONE atomic:
    //   acquire  = cmpxchg(0 -> cpu+1)   (lock + owner, together)
    //   release  = store(0, Release)     (unlock + owner-clear, together)
    // The TTAS spin (`load() != 0`) and `is_locked()` are unchanged for
    // any nonzero encoding. There is no state in which the word is set
    // but unattributable: the orphaned-word class (word set, every
    // per-cpu tracker clear — the gl3 wedge) is unreachable by
    // construction because the tracker no longer exists as a separate
    // authority to disagree with it.

    /// The held word value for THIS cpu (`cpu + 1`; 1..=MAX_CPUS).
    #[inline]
    fn held_word() -> u32 {
        (crate::arch::smp::cpu_id() as u32) + 1
    }

    /// Which cpu holds this lock right now, DERIVED from the lock word
    /// (the single authority — never stale relative to it).
    ///
    /// The debug_assert is the ORPHAN-STATE DETECTOR (grq-source-fix):
    /// a set word whose value names no valid cpu can now only be
    /// produced by a wild store into the word itself, not by any
    /// interrupt/retry interleaving of the acquire/release protocol.
    /// It compiles out of release builds (hot-path rules); its silence
    /// across the boot batteries is the proof the state is unreachable.
    #[inline]
    pub fn holder_cpu(&self) -> Option<usize> {
        let w = self.locked.load(Ordering::Relaxed);
        debug_assert!(
            w == 0 || (w as usize) <= crate::config::MAX_CPUS,
            "spinlock word corrupted (no valid owner): {}",
            w
        );
        if w == 0 || (w as usize) > crate::config::MAX_CPUS {
            return None;
        }
        Some(w as usize - 1)
    }

    /// Positive knowledge that `cpu` holds this lock right now —
    /// derived from the lock word (single load, single authority).
    /// For same-cpu queries (the printk deferral gate, the terminal
    /// release) the word was written by this cpu's own acquire, so a
    /// Relaxed load observes it coherently; only this cpu's own release
    /// store can change the answer under us.
    #[inline]
    pub fn held_by(&self, cpu: usize) -> bool {
        self.locked.load(Ordering::Relaxed) == (cpu as u32).wrapping_add(1)
    }

    #[inline]
    #[cfg(not(feature = "dfx-lock-owner"))]
    fn record_owner(&self, _ra: usize) {}

    #[inline]
    #[cfg(not(feature = "dfx-lock-owner"))]
    fn clear_owner(&self) {}

    /// Spinlock deadlock threshold (iterations before warning).
    /// On SMP with QEMU emulation, brief contention is normal — PLIC IRQ
    /// claim/release, GRQ lock, etc. can take 10-100ms of spin time.
    /// 100M iterations ≈ 100-500ms depending on load/CAS latency.
    #[cfg(not(feature = "unit-test"))]
    const DEADLOCK_WARN_ITERS: u32 = 100_000_000;
    /// Unit-test builds scale the threshold down 10x: the dlspin ktest
    /// drives a REAL wedge through the REAL warn path, and under
    /// single-thread TCG 100M iterations measured ~160 s standalone
    /// (dlspin-proof4, 2026-11-29) and 450+ s under full-suite serial
    /// load — past the suite wrapper's own budget. The warn/bundle
    /// mechanism is identical; only the spin-count scale changes.
    #[cfg(feature = "unit-test")]
    const DEADLOCK_WARN_ITERS: u32 = 10_000_000;

    /// RUNQ-STRAND fix (121st): preempt-exit sampling period, in spin
    /// iterations. Power of two so the check is a mask. At ~1-30ns per
    /// TTAS iteration (native/KVM) this probes need_resched every
    /// ~0.07-2ms — inside one tick period, so a preemptible spinner
    /// yields within a single 10ms slice. The check itself is one
    /// branch on a mask plus (rarely) a few loads; the uncontended
    /// fast path never executes any of this.
    const SPIN_PREEMPT_PERIOD: u32 = 65_536;

    /// RUNQ-STRAND fix (121st): may this spinner call schedule()?
    ///
    /// Every in-kernel acquire of a raw spinlock is preempt-coupled
    /// (Spinlock guards, GrqGuard, KeyedIrqGuard all add PREEMPT_OFFSET
    /// around the raw claim), so `preempt_count() == 0` proves the
    /// waiter holds NO spinlock at any nesting level and sits in no
    /// interrupt/softirq nesting. The two producers of a count==0
    /// spinner are (a) the tick-side PREEMPT-HEAL zeroing the count of
    /// a task legitimately inside a slow acquire (a false heal — the
    /// 121st census: accesstoken_ser/wallpaper_servi/netmanager spun
    /// at RawSpinlock::lock+0x52 for 500+s with pc=0 and need_resched=1
    /// after heals, each permanently monopolizing its CPU), and (b) a
    /// future uncoupled raw caller. For both, rescheduling from the
    /// WAIT loop is safe: nothing is acquired yet (the TTAS retry is
    /// idempotent across a context switch), and the guards exclude the
    /// deleted preemptible-wait's lost-park hazard (state must still be
    /// RUNNING — a wait path that prepared INTERRUPTIBLE before a
    /// guarded op must not sleep inside the acquire) and irq-off
    /// contexts. This is the reference's preempt_schedule_irq contract
    /// (a preemptible kernel loop must honor need_resched), placed at
    /// the only point where the full guard set is checkable.
    // RT-plan R1 completion note: this check's preempt_count()==0 term now
    // also covers raw locks acquired by THIS thread (raw lock/unlock bump
    // the count) — a nested holder stops yielding until it releases, the
    // reference's raw_spin_lock semantic.
    fn spin_may_preempt() -> bool {
        crate::sched::need_resched()
            && crate::interrupt::preempt::preempt_count() == 0
            && crate::arch::cpu::get_interrupts_state()
            && crate::sched::current()
                .map(|t| {
                    t.state().bits() == crate::process::task::TaskState::RUNNING
                })
                .unwrap_or(false)
    }

    #[inline(never)]
    pub fn lock(&self) {
        // Capture caller's return address before spinning
        let caller_ra = crate::sync::edges::caller_return_address();
        let mut spins: u32 = 0;
        // TTAS (test-and-test-and-set, C7): one CAS to acquire; while
        // contended, spin on a plain Relaxed load until the word reads
        // free, then retry the CAS. Relaxed is sufficient for the spin
        // load: it only decides WHEN to retry — the acquiring CAS pairs
        // with the holder's Release store in unlock() and provides all
        // necessary synchronization. The old tight CAS loop kept issuing
        // an atomic RMW on every iteration, hammering the cacheline (and
        // the QEMU TCG atomic slow path) for the whole hold duration.
        loop {
            // INV-PCPU-1 (form 1): the cmpxchg publishes lock + owner
            // (held_word = this cpu's mark) together, but the CPU number
            // inside held_word is a SECOND instruction after the read
            // that produced it. With preemption still enabled a tick in
            // that window could migrate the task, and the word would
            // name a CPU the holder had already left — the
            // HOLDER-MIGRATED panic unlock() detects (before that
            // detector existed, a silent foreign unlock of someone
            // else's section). Disable preemption across the read and
            // the successful CAS: on success the disable IS the RT-plan
            // R1 section bracket (the post-acquire bump below is
            // skipped — unlock's sub pairs with exactly one add), on
            // failure it is released so the spin/yield path below runs
            // preemptible exactly as before.
            crate::interrupt::preempt::preempt_disable();
            // Single cmpxchg publishes lock + owner together (see
            // `held_word`): the winner is self-describing in the word.
            if self
                .locked
                .compare_exchange(0, Self::held_word(), Ordering::Acquire, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
            crate::interrupt::preempt::preempt_enable();
            while self.locked.load(Ordering::Relaxed) != 0 {
                // Reference panic_smp_self_stop (kernel/panic.c): once
                // some cpu panicked, spinners stop THEMSELVES instead of
                // burning their cpu on a lock whose holder is parked in
                // the panic halt (the strand panic halts cpu0 holding the
                // GRQ; every other cpu spins on the GRQ word forever).
                if PANIC_IN_PROGRESS.load(Ordering::Acquire) {
                    crate::arch::cpu::disable_irq();
                    loop {
                        crate::arch::cpu::wfi();
                    }
                }
                spins = spins.wrapping_add(1);
                // RUNQ-STRAND fix: a provably-preemptible waiter must not
                // monopolize its CPU until the holder releases — yield
                // once per period when the tick asked us to. schedule()
                // clears need_resched at its entry, so the loop cannot
                // re-fire recursively out of the scheduler's own locks.
                if spins & (Self::SPIN_PREEMPT_PERIOD - 1) == 0 {
                    if Self::spin_may_preempt() {
                        crate::sched::schedule();
                        spins = 0;
                        continue; // re-observe the lock word in the loop head
                    }
                }
                if spins == Self::DEADLOCK_WARN_ITERS {
                    Self::deadlock_warn(self as *const Self, caller_ra);
                    // Once-per-(lock,site) per boot (the dedup lives in
                    // deadlock_warn): a truly stuck lock re-fires every
                    // ~100M spins — hundreds of fires on the 32 s
                    // monopolist spins would flood the serial.
                    spins = 0; // continue spinning (might resolve)
                }
                core::hint::spin_loop();
            }
        }
        // Diagnostics: record the holder AFTER the acquire (a spinner's
        // watchdog may read a stale 0 in the tiny window — acceptable).
        self.record_owner(caller_ra);
        // RT-plan R1 completion (docs/development/rt-kernel-plan.md): the
        // holder is non-preemptible for the critical section — the
        // reference's raw_spin_lock semantics (CONFIG_PREEMPT). This makes
        // INV-LOCK-1 ("preempt_disable must precede any spinlock acquire")
        // automatic for every raw user, closing the sc70 family (the
        // irq-exit kernel-preempt hook preempting inside a raw-lock section
        // whose data is mid-mutation) that resurfaced as the intermittent
        // early-boot freeze when the hook went default-ON over the new
        // entity-embedded CFS timeline. The count is None-safe (early boot)
        // and nests (hardirq/softirq/grq chains each add their own).
        //
        // INV-PCPU-1 note: that bump is ALREADY TAKEN — the winning CAS
        // attempt above disables preemption before reading the CPU
        // number and leaves it disabled on success (see the loop head);
        // unlock's single sub pairs with it. Adding a second PREEMPT
        // offset here would strand +1 on every lock after the first.
    }

    /// Print deadlock warning via SBI (works even with interrupts disabled).
    fn deadlock_warn(lock_addr: *const Self, caller_ra: usize) {
        // Raw UART output — printk might need locks we're spinning on.
        // uart_putc_raw, NOT putchar_no_lock: the latter is compiled out
        // of release builds, so this warn printed NOTHING on every
        // production-config boot (the round-2 monopolist spun 32 s in
        // kill() with zero DEADLOCK lines for exactly this reason).
        // Once per (lock, site) per boot — see the call site.
        {
            static SEEN: [core::sync::atomic::AtomicUsize; 64] =
                [const { core::sync::atomic::AtomicUsize::new(0) }; 64];
            let key = (lock_addr as usize >> 4) ^ (caller_ra << 8);
            let slot = &SEEN[key % 64];
            if slot.load(Ordering::Relaxed) == key {
                return;
            }
            slot.store(key, Ordering::Relaxed);
        }
        let cpu = crate::arch::smp::cpu_id();
        let msg = b"DEADLOCK: spinlock stuck cpu=";
        for &b in msg {
            crate::console::uart_putc_raw(b);
        }
        // Print CPU id as decimal digit
        if cpu < 10 {
            crate::console::uart_putc_raw(b'0' + cpu as u8);
        }
        // Print lock address in hex
        let msg2 = b" lock=0x";
        for &b in msg2 {
            crate::console::uart_putc_raw(b);
        }
        let addr = lock_addr as usize;
        let mut shift = (core::mem::size_of::<usize>() * 8) as i32;
        while shift > 0 {
            shift -= 4;
            let nibble = (addr >> (shift as usize)) & 0xF;
            let c = if nibble < 10 { b'0' + nibble as u8 } else { b'a' + (nibble - 10) as u8 };
            crate::console::uart_putc_raw(c);
        }

        // Print caller return address (ra) for debugging
        let msg3 = b" ra=0x";
        for &b in msg3 {
            crate::console::uart_putc_raw(b);
        }
        let mut shift = (core::mem::size_of::<usize>() * 8) as i32;
        while shift > 0 {
            shift -= 4;
            let nibble = (caller_ra >> shift) & 0xF;
            let c = if nibble < 10 { b'0' + nibble as u8 } else { b'a' + (nibble - 10) as u8 };
            crate::console::uart_putc_raw(c);
        }

        // R11 (deadlock-layer unblinding, the seventh blind printer): the
        // lock WORD value, always. The holder-identity block below is
        // dfx-lock-owner-gated, so on standard builds every stuck lock
        // printed with NO holder datum at all — and the one value that
        // discriminates "a real holder the tracker missed" (word == 1)
        // from "the word itself was scribbled" (word ∉ {0,1}) was never
        // printed. One relaxed load, cold path, raw uart.
        let msg_lw = b" locked=0x";
        for &b in msg_lw {
            crate::console::uart_putc_raw(b);
        }
        let lw = crate::sync::spinlock::rawspin_locked_word(lock_addr);
        let mut shift_lw: i32 = 8;
        while shift_lw > 0 {
            shift_lw -= 4;
            let nibble = ((lw >> shift_lw) & 0xF) as u8;
            let c = if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 };
            crate::console::uart_putc_raw(c);
        }

        // Reference trigger_single_cpu_backtrace discipline (RCU stall /
        // hung task): the holder CPU is IN the lock word (owner = cpu+1,
        // grq-source-fix encoding — every RawSpinlock carries it).  Give
        // the holder an NMI so IT prints its own interrupted registers
        // and frame chain; a maskable IPI cannot reach a holder spinning
        // with IF=0, and scraping its stack from here only reads residue
        // from earlier stack epochs.  Rate-limited once per 30 s: the
        // spin watchdog re-fires this warn about once a second while a
        // wedge lasts (662 reports in one OH boot), and the flood was
        // what pushed the holder's own backtrace into the UART drop
        // window.  Process-tree-lock wedge, round uisearch/round3:
        // holder cpu2 unnamed while sys_wait4 / deferred_exit_pid /
        // thread_group_join / kill_other_threads stacked 662 reports.
        #[cfg(feature = "x86_64")]
        {
            static LAST_HOLDER_BT_JIF: core::sync::atomic::AtomicU64 =
                core::sync::atomic::AtomicU64::new(0);
            let now_j = crate::drivers::timer::get_jiffies();
            let prev_j = LAST_HOLDER_BT_JIF.load(Ordering::Acquire);
            if lw != 0
                && (lw as usize) <= crate::config::MAX_CPUS
                && now_j.wrapping_sub(prev_j) >= 30 * crate::config::KERNEL_HZ as u64
                && LAST_HOLDER_BT_JIF
                    .compare_exchange(prev_j, now_j, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                crate::debug::nmi_backtrace::trigger_single_cpu_backtrace(lw as usize - 1);
            }
        }

        // Holder identity: owner = hart+1 (0 = free / mid-handoff).
        // oh-crash 91st extension (the meltdown holder hunt): the owner
        // CPU's current task (pid/comm), the heap allocation CONTAINING
        // the lock (small-object span + first words for offline
        // symbolization of any ops/vtable pointers), and one REMOTE-BT
        // of the holder per unique lock address per boot — the IPI
        // handler on the holder captures its live interrupted stack.
        // grq-lock-1st: the GRQ crime scene. A GRQ holder runs with IRQs
        // OFF, so the REMOTE-BT capture below (an IPI) can never answer
        // on a GRQ wedge — that is why every GRQ wedge so far ended with
        // the holder UNNAMED. The GRQ site stamp is published BY the
        // holder, so this dump reads it without any interrupt.
        crate::sched::sched::grq_dump_holder("deadlock");

        #[cfg(feature = "dfx-lock-owner")]
        {
            let msg4 = b" holder=";
            for &b in msg4 {
                crate::console::uart_putc_raw(b);
            }
            // lock_addr is a valid RawSpinlock pointer (from lock());
            // the deref crosses the audited INV-SY-5 edge.
            let holder = crate::sync::spinlock::rawspin_owner(lock_addr);
            let mut holder_cpu: Option<usize> = None;
            if holder == 0 {
                let msg5 = b"switching";
                for &b in msg5 {
                    crate::console::uart_putc_raw(b);
                }
            } else {
                let h = holder - 1;
                holder_cpu = Some(h);
                if h < 10 {
                    crate::console::uart_putc_raw(b'0' + h as u8);
                }
                // Holder CPU's current task: pid + comm (best-effort —
                // an irqsave holder cannot migrate, so this is the task
                // that acquired; plain lock() holders may have been
                // preempted, in which case the remote-BT below shows
                // what the CPU runs NOW and the pid names the victim).
                // SAFETY: cpu_state(h).current is the scheduler's own
                // published pointer; read-only access.
                let cur = crate::sched::sched::cpu_state(h).current;
                if !cur.is_null() {
                    // Read-only access to a live Task: crosses the
                    // audited INV-SCE-2 edge.
                    let pid = crate::sched::edges::task_shared(cur).pid();
                    let msg_pid = b" task=";
                    for &b in msg_pid {
                        crate::console::uart_putc_raw(b);
                    }
                    Self::putdec(pid as u64);
                    // comm is a fixed [u8;16], no allocation: crosses
                    // the audited INV-SCE-2 edge.
                    let comm = crate::sched::edges::task_shared(cur).comm();
                    crate::console::uart_putc_raw(b'(');
                    let mut any = false;
                    for &b in comm.iter() {
                        if b == 0 {
                            break;
                        }
                        if (0x20..0x7f).contains(&b) {
                            crate::console::uart_putc_raw(b);
                            any = true;
                        }
                    }
                    if !any {
                        crate::console::uart_putc_raw(b'?');
                    }
                    crate::console::uart_putc_raw(b')');
                }
            }

        crate::console::uart_putc_raw(b'\n');

        // Leak forensics (dfx-lock-owner): the LAST acquirer's pid,
        // call site and acquire age — these persist past a cleared
        // owner word, so a leaked lock names who took it and when
        // even when the owner stamp is mid-handoff. Plus the raw
        // locked word (1 = genuinely held; anything else is a torn
        // or corrupted state worth seeing).
        #[cfg(feature = "dfx-lock-owner")]
        {
            // SAFETY: lock_addr is a valid RawSpinlock pointer (from lock()).
            let l = crate::sync::edges::rawspin_ref(lock_addr);
            let apid = l.acq_pid.load(Ordering::Relaxed);
            let asite = l.acq_site.load(Ordering::Relaxed);
            let ajif = l.acq_jiffies.load(Ordering::Relaxed);
            let wv = l.locked.load(Ordering::Relaxed);
            let now = crate::drivers::timer::get_jiffies();
            let msg = b"LOCK-ACQ: word=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(wv as u64);
            let msg = b" pid=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(apid as u64);
            let msg = b" site=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(asite as u64);
            let msg = b" age=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(now.wrapping_sub(ajif));
            let msg = b"j\n";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
        }

        // Containing heap object (works with or without a known holder):
        // slab span + the first 6 words of the object. Any word landing
        // in kernel text (0xffffffff8...) symbolizes offline against
        // gen-ksyms output — that names the lock's OWNER STRUCT (ops
        // table / vtable / function pointer members).
        if let Some((base, sz)) = crate::mm::small_alloc::object_span(lock_addr as usize) {
            let msg = b"LOCK-OBJ: small kmalloc-";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(sz as u64);
            let msg = b" base=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(base as u64);
            let msg = b" words=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            for i in 0..6 {
                // SAFETY: diagnostic read of the object's first words;
                // the span was validated by object_span (inside a live
                // slab page, in-bounds of the object's slot).
                let w = crate::sync::edges::read_unaligned_u64(base + i * 8);
                Self::puthex(w);
                if i < 5 {
                    crate::console::uart_putc_raw(b',');
                }
            }
            crate::console::uart_putc_raw(b'\n');
        } else if let Some((base, sz, ci)) = crate::mm::slab::slab_region_span(lock_addr as usize) {
            // heapaudit: the STATIC SLAB region (every <=4KiB Rust
            // allocation) — previously invisible to both span probes
            // (the "no live allocator span" scribble-hunt face).
            let msg = b"LOCK-OBJ: slab c";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(ci as u64);
            let msg = b"-";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(sz as u64);
            let msg = b" base=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(base as u64);
            let msg = b" words=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            for i in 0..6 {
                // SAFETY: diagnostic read of the object's first words;
                // the span was computed from the page header geometry.
                let w = crate::sync::edges::read_unaligned_u64(base + i * 8);
                Self::puthex(w);
                if i < 5 {
                    crate::console::uart_putc_raw(b',');
                }
            }
            crate::console::uart_putc_raw(b'\n');
        } else if let Some((base, order, free)) =
            crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.buddy_block_span(lock_addr as usize)
        {
            // oh-crash 98th: DIRECT BUDDY blocks (>1KB kmalloc — Task
            // structs, large fs/ipc objects). Same offline-symbolization
            // trick on the first words; `free!=0` (a lock inside a FREE
            // block) is itself evidence of a freed-with-lock-reference
            // object, printed as words=FREE.
            let msg = b"LOCK-OBJ: buddy order-";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(order as u64);
            let msg = b" base=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(base as u64);
            let msg = b" free=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(free as u64);
            let msg = b" words=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            for i in 0..6 {
                // SAFETY: diagnostic read of the block's first words;
                // buddy_block_span validated the address against the
                // heap window and the block's base alignment.
                let w = crate::sync::edges::read_unaligned_u64(base + i * 8);
                Self::puthex(w);
                if i < 5 {
                    crate::console::uart_putc_raw(b',');
                }
            }
            crate::console::uart_putc_raw(b'\n');
        }

        // One REMOTE-BT per unique lock address per boot: the IPI
        // handler on the holder CPU captures the live interrupted
        // stack. (x86_64 only — the riscv64/aarch64 twins have no
        // IRQ_WORK remote capture yet.)
        #[cfg(feature = "x86_64")]
        {
            static LAST_BT_LOCK: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            let la = lock_addr as usize;
            let prev = LAST_BT_LOCK.load(Ordering::Acquire);
            if prev != la
                && LAST_BT_LOCK
                    .compare_exchange(prev, la, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                if let Some(h) = holder_cpu {
                    // reference RCU-stall discipline: trigger_single_cpu_backtrace
                    crate::debug::nmi_backtrace::trigger_single_cpu_backtrace(h);
                }
            }
        }
        }
        #[cfg(not(feature = "dfx-lock-owner"))]
        {
            crate::console::uart_putc_raw(b'\n');

            // The heap-object span dump is cheap and holder-independent:
            // keep it on default builds too (the meltdown hunts run
            // stock feature sets as controls).
            if let Some((base, sz)) = crate::mm::small_alloc::object_span(lock_addr as usize) {
                let msg = b"LOCK-OBJ: small kmalloc-";
                for &b in msg {
                    crate::console::uart_putc_raw(b);
                }
                Self::putdec(sz as u64);
                let msg = b" base=0x";
                for &b in msg {
                    crate::console::uart_putc_raw(b);
                }
                Self::puthex(base as u64);
            crate::console::uart_putc_raw(b'\n');
        } else if let Some((base, sz, ci)) = crate::mm::slab::slab_region_span(lock_addr as usize) {
            // heapaudit: the STATIC SLAB region — previously invisible to
            // both span probes (the "no live allocator span" face).
            let msg = b"LOCK-OBJ: slab c";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(ci as u64);
            let msg = b"-";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(sz as u64);
            let msg = b" base=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(base as u64);
            crate::console::uart_putc_raw(b'\n');
        } else if let Some((base, order, free)) =
            crate::mm::buddy_allocator::GLOBAL_ALLOCATOR.buddy_block_span(lock_addr as usize)
        {
            let msg = b"LOCK-OBJ: buddy order-";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(order as u64);
            let msg = b" base=0x";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::puthex(base as u64);
            let msg = b" free=";
            for &b in msg {
                crate::console::uart_putc_raw(b);
            }
            Self::putdec(free as u64);
            crate::console::uart_putc_raw(b'\n');
        }
        }

        // rux:watchdog (retired dfx=watchdog) (dfx-migrate: rux:taskdump kind=WATCHDOG):
        // follow the warning with a full task-state snapshot
        // (silent-wedge diagnosis — CPUs idle + sleepers never woken).
        // UNCONDITIONAL: the deadlock fires seconds into a boot, before
        // any console can arm the event — the reference's hung_task
        // detector runs show_state the same way, without a gate.
        crate::trace::trace_taskdump(2, 0);
        crate::debug::taskdump::dump_all_tasks("deadlock-watchdog");

        // debug-dlspin (D-31): the once-per-lock-address LAST-GASP
        // BUNDLE — inline-symbolized call sites (the stock warn prints
        // raw hex), the cross-CPU peek at the frozen holder (pid/comm/
        // state/remote preempt + bounded symbolized kernel-stack scan —
        // the only observer that sees an IF=0-frozen holder, whose own
        // tick and the REMOTE-BT IPI servicing above are both dead),
        // the all-CPU stack twin, pstore staging and the enable_debug_dlspin_panic
        // escalation. Cold path (100M spin boundary), lock-free and
        // allocation-free; the module's registry caps it at one bundle
        // per wedged lock per boot.
        #[cfg(feature = "debug-dlspin")]
        crate::debug::dlspin::last_gasp(cpu as usize, lock_addr as usize, caller_ra);
    }

    /// Lockless hex print (deadlock diagnostics — putchar path only).
    fn puthex(v: u64) {
        let mut shift: i32 = 64;
        while shift > 0 {
            shift -= 4;
            let nibble = ((v >> shift) & 0xF) as u8;
            let c = if nibble < 10 { b'0' + nibble } else { b'a' + nibble - 10 };
            crate::console::putchar_no_lock(c);
        }
    }

    /// Lockless decimal print (deadlock diagnostics).
    fn putdec(mut v: u64) {
        let mut buf = [0u8; 20];
        let mut i = 0;
        loop {
            buf[i] = b'0' + (v % 10) as u8;
            i += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while i > 0 {
            i -= 1;
            crate::console::putchar_no_lock(buf[i]);
        }
    }

    #[inline]
    pub fn try_lock(&self) -> bool {
        // INV-PCPU-1 (form 1): same shape as lock()'s winning attempt —
        // the CPU number for held_word is read with preemption already
        // disabled, so a tick cannot migrate the task between the read
        // and the publishing CAS. On success the disable IS the RT-plan
        // R1 bracket (no second add — unlock subs exactly once); on
        // failure the count is restored.
        crate::interrupt::preempt::preempt_disable();
        let ok = self
            .locked
            .compare_exchange(0, Self::held_word(), Ordering::Acquire, Ordering::Acquire)
            .is_ok();
        if ok {
            self.record_owner(crate::sync::edges::caller_return_address());
            // RT-plan R1 completion: held from the winning attempt above.
        } else {
            crate::interrupt::preempt::preempt_enable();
        }
        ok
    }

    #[inline]
    pub fn unlock(&self) {
        // The ownership DETECTOR (debug builds only — the reference's
        // CONFIG_DEBUG_SPINLOCK `spin_bug` shape): the releaser must be
        // the holder the word names. A double unlock, a foreign unlock,
        // or a corrupted word all land here instead of silently
        // corrupting someone else's section.
        // Releaser identity (2026-12-05, the cross-cpu release captures):
        // the foreign unlock name must include WHO is unlocking — the
        // unlock call site is the productive half of the bug report (the
        // word names the holder's cpu; this names the mismatched unlock
        // site, so the code review starts at the right function).
        let rel_ra = crate::sync::edges::caller_return_address();
        let word_now = self.locked.load(Ordering::Relaxed);
        if word_now != Self::held_word() {
            // word == some OTHER cpu's held mark on this release = the
            // holder's cpu at ACQUIRE time differs from the releasing
            // cpu: the holder MIGRATED between the cmpxchg and the
            // store. Within lock_irqsave that should be impossible
            // (IRQs off + PREEMPT_OFFSET held); a migration here names
            // the bracket-leak producer (the same family as the idle
            // PREEMPT-residue RCU stalls). word == 0 = a genuine
            // double release or an unlock of an unheld lock.
            let shape = if word_now == 0 {
                "UNHELD-UNLOCK (double release)"
            } else {
                "HOLDER-MIGRATED (bracket leak — the preempt bracket did not hold through the section)"
            };
            panic!(
                "spinlock released by non-holder: {} lock={:#x} word={:#x} cpu={} unlock_site={:#x} pc={} (pc==0 at a held-lock release = the preempt bracket was consumed elsewhere — underflow producer)",
                shape,
                (&self.locked as *const _ as usize),
                word_now,
                crate::arch::cpu_id(),
                rel_ra,
                crate::interrupt::preempt::preempt_count()
            );
        }
        // RT-plan R1 completion: pair of the acquire-side bump (see lock).
        // Sub BEFORE the store: the glib-mutex ORDER FIX discipline (preempt
        // sub precedes the unlock store) — the grq-10ns capture convicted
        // the reverse order.
        crate::interrupt::preempt::preempt_count_sub(
            crate::interrupt::preempt::PREEMPT_OFFSET,
        );
        self.clear_owner();
        // THE release: one ordered store clears lock + owner together
        // (owner-in-word, grq-source-fix). Nothing can observe a
        // post-release state that still names this cpu, and nothing
        // this side of the store can strand the word.
        self.locked.store(0, Ordering::Release);
    }

    /// Terminal-path force release (oh-launch round 6, gw1; reworked
    /// grq-source-fix): a CPU that abandons a section forever (a task
    /// dying mid-section — the paging-oops class faulting under the
    /// lock; a park in the KERNPANIC halt loop) never runs its paired
    /// unlock, and the word would stay held while every later acquirer
    /// spins (the permanent GRQ wedge: four CPUs at lock+1359).
    ///
    /// The caller must have PROVEN this CPU holds the lock — the proof
    /// is the lock word itself (`held_by(cpu)`: the single authority
    /// naming the caller as the owner), never a second tracker and
    /// never speculation: force-releasing a lock another CPU holds
    /// corrupts that section. This is exit-releases-what-it-holds
    /// semantics (the reference's exit releases the dying task's
    /// locks), with ownership provable from one load. No
    /// preempt_count_sub: the terminal path resets the whole count
    /// anyway.
    pub fn force_unlock_terminal(&self) {
        self.clear_owner();
        self.locked.store(0, Ordering::Release);
    }

    #[inline]
    pub fn is_locked(&self) -> bool {
        self.locked.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub fn reset(&mut self) {
        self.clear_owner();
        self.locked.store(0, Ordering::Release);
    }
}

// ==================== Spinlock<T> ====================

impl Spinlock<i32> {
    /// Offset of the data word inside this Spinlock layout (the compiler
    /// reorders raw/data — diagnostic watchpoints must use this, never
    /// fixed arithmetic).
    pub fn data_offset() -> usize {
        core::mem::offset_of!(Spinlock<i32>, data)
    }
}

pub struct Spinlock<T: ?Sized> {
    raw: RawSpinlock,
    data: UnsafeCell<T>,
}

// Send/Sync commitments moved to the subsystem's one audited unsafe
// file (crate::sync::edges, unsafe.rs) — mainline consolidation. The
// SAFETY argument (guard-only &mut access; the lock mediates all
// access) is recorded with the impls there.

impl<T> Spinlock<T> {
    #[inline]
    pub const fn new(data: T) -> Self {
        Self { raw: RawSpinlock::new(), data: UnsafeCell::new(data) }
    }

    /// Preempt disable + lock.
    /// Guard drop: unlock + preempt enable.
    /// track_caller: (historical) the acquire-site shadow recorded the
    /// LOCK CALLER's site (preempt-hunt), not this helper's line.
    ///
    /// Reference discipline (sync-realign, 2026-11): a spinlock NEVER
    /// sleeps. The acquire is preempt_disable + pure bounded spinning
    /// (spin until acquired — the DEADLOCK_WARN threshold only prints,
    /// it never gives up); no task-state change and no schedule()
    /// anywhere in this path. This is sound ONLY because every lock
    /// that may be held across blocking I/O is a SleepMutex
    /// (kernel/src/sync/mutex.rs), never a Spinlock: a preempt-disabled
    /// spinner can starve the holder's wake IPI, so a Spinlock section
    /// must stay short by construction. The former "preemptible
    /// bounded wait" that yielded via schedule() here (preempt-hunt,
    /// then the lost-park-patched handoff) was a divergence from the
    /// reference design and is deleted — the lost-park hazard class
    /// (a caller inside a wait path's prepared window parked inside a
    /// spinlock acquire) is structurally impossible now.
    ///
    /// RUNQ-STRAND fix (121st) precision on that discipline: the raw
    /// TTAS loop below CAN call schedule(), but only through
    /// `spin_may_preempt()` — which requires preempt_count()==0 and is
    /// therefore unreachable for THIS acquire (our own preempt_disable
    /// guarantees count >= 1 for every Spinlock-guarded caller). The
    /// exit exists solely for a waiter whose count was zeroed under it
    /// (tick-side PREEMPT-HEAL false positive) or a future uncoupled
    /// raw caller; see `spin_may_preempt` for the full guard set.
    #[inline]
    #[track_caller]
    /// Recursive-locking detector aid (the reference lockdep's
    /// "possible recursive locking" shape): true when THIS cpu already
    /// holds the raw word. Cold path — diagnostic use sites only.
    pub(crate) fn held_by_current_cpu(&self) -> bool {
        crate::sync::spinlock::rawspin_locked_word(&self.raw)
            == (crate::arch::smp::cpu_id() as u32 + 1)
    }

    pub fn lock(&self) -> SpinlockGuard<'_, T> {
        preempt_disable();
        self.raw.lock();
        SpinlockGuard { lock: self }
    }

    /// Disable interrupts + preempt disable + lock.
    /// Guard drop: unlock + preempt enable + restore interrupts.
    #[inline]
    #[track_caller]
    pub fn lock_irq(&self) -> SpinlockIrqGuard<'_, T> {
        let flags = irq_save();
        preempt_disable_at(core::panic::Location::caller());
        self.raw.lock();
        SpinlockIrqGuard { lock: self, flags }
    }

    /// Save interrupt state + disable + preempt disable + lock.
    /// Guard drop: unlock + preempt enable + restore interrupt state.
    #[inline]
    #[track_caller]
    pub fn lock_irqsave(&self) -> SpinlockIrqGuard<'_, T> {
        let flags = irq_save();
        preempt_disable_at(core::panic::Location::caller());
        self.raw.lock();
        SpinlockIrqGuard { lock: self, flags }
    }

    /// Disable bottom-half (softirq) + lock.
    /// bh_disable() increments preempt_count by SOFTIRQ_OFFSET,
    /// which also disables preemption.
    /// Guard drop: unlock + bh_enable (decrements preempt_count).
    #[inline]
    pub fn lock_bh(&self) -> SpinlockBhGuard<'_, T> {
        bh_disable();
        self.raw.lock();
        SpinlockBhGuard { lock: self }
    }

    #[inline]
    #[track_caller]
    pub fn try_lock(&self) -> Option<SpinlockGuard<'_, T>> {
        preempt_disable_at(core::panic::Location::caller());
        if self.raw.try_lock() {
            Some(SpinlockGuard { lock: self })
        } else {
            preempt_enable();
            None
        }
    }

    #[inline]
    #[track_caller]
    pub fn try_lock_irqsave(&self) -> Option<SpinlockIrqGuard<'_, T>> {
        let flags = irq_save();
        preempt_disable_at(core::panic::Location::caller());
        if self.raw.try_lock() {
            Some(SpinlockIrqGuard { lock: self, flags })
        } else {
            preempt_enable();
            irq_restore(flags);
            None
        }
    }

    #[inline]
    pub fn is_locked(&self) -> bool { self.raw.is_locked() }

    /// Get a shared reference to the inner data without locking.
    ///
    /// # Contract (was # Safety)
    /// Caller must ensure no concurrent mutable access (e.g., data is
    /// write-once during boot and only read thereafter); the deref
    /// crosses the audited INV-SY-4 cell edge.
    #[inline]
    pub fn get_ref(&self) -> &T {
        crate::sync::edges::cell_ref(&self.data)
    }

    /// Get a mutable reference to the inner data without locking.
    ///
    /// # Contract (was # Safety)
    /// Caller must ensure exclusive access (e.g., no concurrent readers
    /// or writers); crosses the audited INV-SY-4 cell edge.
    #[inline]
    pub fn get_mut_unchecked(&self) -> &mut T {
        crate::sync::edges::cell_mut(&self.data)
    }

    /// Consume the lock and return the inner data.
    ///
    /// # Contract (was # Safety)
    /// Caller must ensure no other thread holds a reference to the lock or data.
    #[inline]
    pub fn into_inner(self) -> T { self.data.into_inner() }
}

// ==================== SpinlockGuard (plain) ====================

pub struct SpinlockGuard<'a, T: ?Sized> {
    lock: &'a Spinlock<T>,
}


impl<T: ?Sized> Deref for SpinlockGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: Guard holds the lock — no concurrent &mut access possible.
        crate::sync::edges::cell_ref(&self.lock.data)
    }
}

impl<T: ?Sized> DerefMut for SpinlockGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Guard holds the lock exclusively — no other access possible.
        crate::sync::edges::cell_mut(&self.lock.data)
    }
}

impl<T: ?Sized> Drop for SpinlockGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.raw.unlock();
        // Leak-hunt: pass the lock instance so the underflow report can
        // name WHICH Spinlock double-dropped (static locks symbolize
        // against the ELF; heap locks identify the owning object).
            crate::interrupt::preempt::preempt_count_sub2_at(
                crate::interrupt::preempt::PREEMPT_OFFSET,
                core::panic::Location::caller(),
                // RawSpinlock is Spinlock's first field, so its address
                // IS the Spinlock instance's address (T may be ?Sized,
                // making &Spinlock<T> a fat reference — go through the
                // thin raw field pointer).
                &self.lock.raw as *const RawSpinlock as usize,
            );
    }
}

// ==================== SpinlockIrqGuard (irqsave) ====================

pub struct SpinlockIrqGuard<'a, T: ?Sized> {
    lock: &'a Spinlock<T>,
    flags: bool,
}

// D-11 typed-lock-key (round-5): a live irqsave guard proves the holder
// owns this lock's critical section — OnceSlot::get_mut_locked accepts
// it as the exclusivity witness (the audited assertion lives at the
// slot site, which names THIS lock as the mutation governor).
impl<T: ?Sized> crate::safety::slot::ExclusivityProof for SpinlockIrqGuard<'_, T> {}


impl<T: ?Sized> Deref for SpinlockIrqGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: Guard holds the lock — no concurrent &mut access possible.
        crate::sync::edges::cell_ref(&self.lock.data)
    }
}

impl<T: ?Sized> DerefMut for SpinlockIrqGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Guard holds the lock exclusively — no other access possible.
        crate::sync::edges::cell_mut(&self.lock.data)
    }
}

impl<T: ?Sized> Drop for SpinlockIrqGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        // ORDER FIX (glib-mutex lane, 2026-11-14): preempt sub BEFORE the
        // raw unlock. The old order exposed a [unlock..sub] window in
        // which the lock was free while the dropping task still carried
        // its +1 — any observer adjudicating "parked task with a live
        // count" (the WAKE-HEAL class) could zero an in-flight guard.
        // preempt_enable is a bare sub (no resched) and IF stays 0 until
        // irq_restore below, so the reorder cannot enable preemption
        // under the lock.
        preempt_enable();
        self.lock.raw.unlock();
        irq_restore(self.flags);
    }
}

impl<T: ?Sized> SpinlockIrqGuard<'_, T> {
    /// Release only the spinlock (preempt_enable + unlock), returning
    /// the saved IRQ flags. The caller must later call `irq_restore(flags)`
    /// to restore interrupt state.
    ///
    /// This is used by the scheduler: we must drop the rq lock before
    /// context_switch but keep interrupts disabled until after
    /// context_switch returns (following Linux's pattern where
    /// finish_task_switch releases the lock).
    ///
    /// ORDER FIX (glib-mutex lane): preempt sub before unlock — see the
    /// Drop impl above; the GRQ twin's capture (garepro26 WAKE-HEAL /
    /// PREEMPT-UNDERFLOW pair) convicted this window.
    #[inline]
    pub fn unlock_irqretain(self) -> bool {
        let flags = self.flags;
        preempt_enable();
        self.lock.raw.unlock();
        core::mem::forget(self); // prevent Drop from running
        flags
    }
}

// ==================== SpinlockBhGuard (bottom-half) ====================

pub struct SpinlockBhGuard<'a, T: ?Sized> {
    lock: &'a Spinlock<T>,
}


impl<T: ?Sized> Deref for SpinlockBhGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        // SAFETY: Guard holds the lock — no concurrent &mut access possible.
        crate::sync::edges::cell_ref(&self.lock.data)
    }
}

impl<T: ?Sized> DerefMut for SpinlockBhGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Guard holds the lock exclusively — no other access possible.
        crate::sync::edges::cell_mut(&self.lock.data)
    }
}

impl<T: ?Sized> Drop for SpinlockBhGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.raw.unlock();
        bh_enable();
    }
}

// ==================== Inline helpers ====================

#[inline]
#[track_caller]
fn preempt_disable() {
    crate::interrupt::preempt::preempt_count_add_at(
        crate::interrupt::preempt::PREEMPT_OFFSET,
        core::panic::Location::caller(),
    );
}

/// As `preempt_disable`, booking the CALLER-of-the-lock's location (the
/// #[track_caller] lock helpers forward their own caller down so the
/// acquire-site shadow named the real acquire site).
#[inline]
fn preempt_disable_at(loc: &'static core::panic::Location<'static>) {
    crate::interrupt::preempt::preempt_count_add_at(
        crate::interrupt::preempt::PREEMPT_OFFSET,
        loc,
    );
}

#[inline]
#[track_caller]
fn preempt_enable() {
    crate::interrupt::preempt::preempt_count_sub_at(
        crate::interrupt::preempt::PREEMPT_OFFSET,
        core::panic::Location::caller(),
    );
}

#[inline]
#[track_caller]
fn irq_save() -> bool {
    // track_caller: syscost's REST histogram sees the outermost lock
    // user instead of this line (no-op unless syscost is armed).
    crate::arch::cpu::save_and_disable_irq()
}

#[inline]
#[track_caller]
fn irq_restore(flags: bool) {
    crate::arch::cpu::restore_irq(flags);
}

#[inline]
#[track_caller]
fn bh_disable() {
    crate::interrupt::preempt::preempt_count_add(
        crate::interrupt::preempt::SOFTIRQ_OFFSET,
    );
}

#[inline]
#[track_caller]
fn bh_enable() {
    crate::interrupt::preempt::preempt_count_sub_at(
        crate::interrupt::preempt::SOFTIRQ_OFFSET,
        core::panic::Location::caller(),
    );
}

// ==================== Free functions (C-style API) ====================

#[inline(always)]
pub fn raw_spin_lock(l: &RawSpinlock) { l.lock(); }
#[inline(always)]
pub fn raw_spin_unlock(l: &RawSpinlock) { l.unlock(); }
#[inline(always)]
pub fn raw_spin_is_locked(l: &RawSpinlock) -> bool { l.is_locked() }
#[inline(always)]
pub fn raw_spin_trylock(l: &mut RawSpinlock) -> bool { l.try_lock() }

// Repatriated from the audited sync edges file (unsafe-home2): fully safe
// diagnostic/read helpers (INV-SY-5 wedged-lock reads, the printable
// user-string snapshot, INV-SY-7's lock-held cb-list rewire). Bodies
// verbatim; they keep calling the floor's audited rawspin_ref /
// read_bytes_via_task edges unchanged.

/// The lock WORD value of a wedged lock (INV-SY-5, the R11 unblinding).
#[inline]
pub fn rawspin_locked_word(lock_addr: *const crate::sync::spinlock::RawSpinlock) -> u32 {
    rawspin_ref(lock_addr).locked_word()
}


/// The owner stamp of a wedged lock (INV-SY-5, the holder hunt).
#[cfg(feature = "dfx-lock-owner")]
#[inline]
pub fn rawspin_owner(lock_addr: *const crate::sync::spinlock::RawSpinlock) -> usize {
    rawspin_ref(lock_addr).owner.load(core::sync::atomic::Ordering::Relaxed)
}
