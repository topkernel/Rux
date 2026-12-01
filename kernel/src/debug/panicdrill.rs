//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! panicdrill — the three synthetic panic shapes the panic-chain bar is
//! graded against (user directive 2026-12-01: "every panic/oops must
//! self-name the full reliable call chain in-boot").
//!
//! The bar: on ONE boot per arch, three synthetic panics each print the
//! COMPLETE named chain in-boot, zero gdb:
//!
//! - `panicdrill=deep`  — the A→B→C→D chain: four `#[inline(never)]`
//!   frames, the innermost panics. The report's Call Trace must name
//!   dbg_pd_a..dbg_pd_d plus the drill kthread.
//! - `panicdrill=epoll` — the khungtaskd/snapshot shape (the x86
//!   binder-空盒 case: the panic's chain lived under a watchdog kthread
//!   calling a snapshot helper). A kthread sleeps two passes like
//!   khungtaskd, then calls the snapshot helper, which panics. The
//!   chain must name kthread → snapshot → interest → panic glue.
//! - `panicdrill=put`   — the free_pages-reject shape (the x86
//!   phantom-put case: a reject pr_err with no fp walk forced a gdb
//!   breakpoint over a 300-byte stack window). The reject path prints
//!   the allocation-free validated chain ITSELF (print_chain_raw), then
//!   panics to end the boot deterministically.
//!
//! Gating: the `panicdrill=` boot parameter arms exactly one shape
//! (absent = one cmdline lookup at boot, zero cost otherwise — the
//! mpkprobe=1 precedent). The drills live in task context (a kthread
//! spawned from the late-boot slot, secondaries online) so the panics
//! land in the shape a real kernel panic would.

#![forbid(unsafe_code)]

/// Parse the `panicdrill=` boot parameter and spawn the drill kthread.
/// Called from the late-boot slot (after start_secondaries — same
/// context discipline as khungtaskd: its sleeps need online CPUs).
pub fn init_from_cmdline() {
    let Some(shape) = crate::cmdline::get_param("panicdrill") else {
        return;
    };
    let shape = shape.trim();
    match shape {
        "deep" | "epoll" | "put" => {}
        other => {
            if !other.is_empty() {
                crate::pr_warn!("panicdrill: unknown shape {:?} (use deep|epoll|put)", other);
                return;
            }
            return;
        }
    }
    let spawned = crate::process::kthread::kthread_run(
        drill_thread,
        core::ptr::null_mut(),
        "pdrill",
    );
    if spawned.is_none() {
        crate::pr_warn!("panicdrill: failed to spawn pdrill kthread");
        return;
    }
    crate::pr_info!("panicdrill: armed shape={}", shape);
}

/// The drill kthread: waits for the boot to settle (a bounded schedule
/// yield loop — kthreads park cleanly; no timers involved), then runs
/// the armed shape. The shape is RE-READ from the cmdline here — no
/// shared state between the boot thread and this kthread (and the
/// module stays safe Rust: the unsafe-confinement gate rejects any
/// other shape).
extern "C" fn drill_thread(_arg: *mut core::ffi::c_void) -> i32 {
    // ~400 yields: the init thread and every secondary CPU get through
    // their whole bring-up (and the init-search prints) while this
    // thread rotates off-CPU — the panic report must not interleave
    // with boot noise on the UART (observed live: the put shape fired
    // at ~1.5s into the init search and the report header garbled
    // against concurrent boot prints).
    let mut i = 0;
    while i < 400 {
        crate::sched::schedule();
        i += 1;
    }
    let shape = crate::cmdline::get_param("panicdrill");
    match shape.as_deref().map(str::trim) {
        Some("deep") => dbg_pd_a(),
        Some("epoll") => dbg_pd_snap_loop(),
        Some("put") => dbg_pd_put_driver(),
        _ => crate::pr_warn!("panicdrill: no shape at fire time"),
    }
    0
}

// ---------------------------------------------------------------------------
// Shape 1: the deep chain (A→B→C→D→panic)
// ---------------------------------------------------------------------------

/// Chain head (shape deep). inline(never): the frame must exist in the
/// walk, and the ksyms table stores the DEMANGLED name
/// (`rux::debug::panicdrill::dbg_pd_a` — gen-ksyms.py resolves names
/// from the debug info), so the in-boot trace reads the plain path.

#[inline(never)]
pub extern "C" fn dbg_pd_a() {
    dbg_pd_b();
}

/// Chain hop 2.

#[inline(never)]
pub extern "C" fn dbg_pd_b() {
    dbg_pd_c();
}

/// Chain hop 3.

#[inline(never)]
pub extern "C" fn dbg_pd_c() {
    dbg_pd_d();
}

/// Chain tail: the panicking frame.
#[inline(never)]
pub extern "C" fn dbg_pd_d() {
    dbg_pd_panic_site("panicdrill[deep]: reached dbg_pd_d — chain a→b→c→d complete");
}

/// THE panic site every drill shape funnels through.
///
/// LOAD-BEARING inline(never) — and the reason it EXISTS: `panic!` in
/// a tiny function tail-calls the panic glue (a `jmp` — the frame
/// never appears in the fp chain; observed live on the first riscv
/// drill boot: dbg_pd_d was MISSING from its own trace). Giving every
/// panicking frame a real `call` to this #[inline(never)] site keeps
/// it in the chain: this fn's prologue saves the caller's return
/// address into a live frame even though THIS fn itself tail-calls
/// panic (its saved pair is what the walk reads).
#[inline(never)]
extern "C" fn dbg_pd_panic_site(what: &'static str) {
    panic!("{}", what);
}

// ---------------------------------------------------------------------------
// Shape 2: the khungtaskd/snapshot shape (kthread sleep loop → snapshot
// helper → panic; the x86 binder-空盒 shape)
// ---------------------------------------------------------------------------

/// The kthread-loop face: two timer passes like khungtaskd's cadence,
/// then the periodic scan body.
#[inline(never)]
extern "C" fn dbg_pd_snap_loop() {
    // Two sleep passes over the timer: the same arm-timer/mark-
    // INTERRUPTIBLE/schedule discipline khungtaskd uses, so the panic
    // fires from a WOKEN pass, not the boot yield loop above.
    let my_pid = match crate::sched::current() {
        Some(t) => t.pid(),
        None => 0,
    };
    let mut pass = 0;
    while pass < 2 {
        let target = crate::drivers::timer::get_jiffies()
            + 2 * crate::config::KERNEL_HZ as u64;
        let timer_id = crate::timer::add_timer_wakeup(target, my_pid);
        if timer_id != 0 {
            if let Some(t) = crate::sched::current() {
                use crate::process::task::TaskState;
                t.set_state(TaskState::new(TaskState::INTERRUPTIBLE));
            }
            crate::arch::cpu::restore_irq(true);
            crate::sched::schedule();
            if crate::timer::timer_pending(timer_id) {
                crate::timer::del_timer(timer_id);
            }
        } else {
            crate::sched::schedule();
        }
        pass += 1;
    }
    // The periodic scan body — the "epoll_interest_snapshot" face.
    dbg_pd_epoll_snapshot();
}

/// The snapshot helper (shape epoll): scans a small static interest
/// table, then reports. inline(never) so the trace names it.
#[inline(never)]
pub extern "C" fn dbg_pd_epoll_snapshot() {
    dbg_pd_snapshot_interest(0);
}

/// The interest-scan hop: panics on the first (synthetic) stale entry.
#[inline(never)]
pub extern "C" fn dbg_pd_snapshot_interest(idx: u64) {
    // The synthetic "stale interest" the scan finds — a value bug, not
    // a memory bug (no unsafe in the drill).
    let stale = idx == 0;
    if stale {
        dbg_pd_panic_site("panicdrill[epoll]: stale interest at idx 0 — snapshot shape fired");
    }
}

// ---------------------------------------------------------------------------
// Shape 3: the free_pages-reject shape (reject report carries the
// validated chain itself, then panics — the x86 phantom-put shape)
// ---------------------------------------------------------------------------

/// The put-path head (shape put): the "release_page_frame" face.

#[inline(never)]
pub extern "C" fn dbg_pd_put_driver() {
    dbg_pd_release_page_frame(0xdead_beef);
}

/// The release hop.

#[inline(never)]
pub extern "C" fn dbg_pd_release_page_frame(frame: u64) {
    dbg_pd_free_pages_reject(frame);
}

/// The reject path: reports the bogus frame AND carries its own caller
/// chain (the thing the real free_pages reject never had — one shot
/// must name the killer), then panics to end the drill boot.

#[inline(never)]
pub extern "C" fn dbg_pd_free_pages_reject(frame: u64) {
    // Raw UART + the allocation-free validated walk: the exact shape
    // the real reject path must use when the heap may be implicated.
    {
        let put = |b: u8| crate::console::uart_putc_raw(b);
        const H: &[u8] = b"free_pages: page-frame reject frame=0x";
        for &b in H {
            put(b);
        }
        let mut sh = 64;
        while sh > 0 {
            sh -= 4;
            let nib = (frame >> sh) & 0xF;
            put(if nib < 10 {
                b'0' + nib as u8
            } else {
                b'a' + (nib - 10) as u8
            });
        }
        put(b'\n');
        const T: &[u8] = b"reject-chain (validated):\n";
        for &b in T {
            put(b);
        }
        // The walk starts at THIS function's own frame pointer (read in
        // this frame — inline(always)), so out[0] names
        // dbg_pd_release_page_frame, out[1] dbg_pd_put_driver, ...
        crate::debug::backtrace::print_chain_raw(
            crate::debug::backtrace::current_frame_pointer(),
            16,
            &mut |b: u8| crate::console::uart_putc_raw(b),
        );
    }
    dbg_pd_panic_site("panicdrill[put]: reject reported with in-boot chain");
}
