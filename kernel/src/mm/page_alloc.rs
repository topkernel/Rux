//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Physical Page Buddy Allocator
//!
//! This module implements a unified buddy system for physical page allocation.
//! It provides APIs like __get_free_pages() and free_pages().

#![forbid(unsafe_code)]

extern crate alloc;

use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use super::PAGE_SIZE;
use super::zone::{Zone, ZoneType, GfpFlags, MAX_ORDER, pfn_to_phys, phys_to_pfn, WMARK_LOW};
use super::page_desc::{Page, pfn_to_page, pfn_to_page_mut};
use super::pglist::{first_online_node_mut, node_data_mut, init_node_data};

// ==================== Page Allocation API ====================

/// Allocation statistics for debugging
static ZONE_ALLOCS: AtomicUsize = AtomicUsize::new(0);
static LEGACY_ALLOCS: AtomicUsize = AtomicUsize::new(0);

/// Direct-reclaim recursion guard (equivalent of Linux PF_MEMALLOC):
/// set while a task is inside vmscan's reclaim loop, so allocations made
/// BY reclaim (swap I/O paths) fail fast instead of recursing into
/// another try_to_free_pages round.
///
/// Leg-52 item 0 (fleet s19/s24-r30, stress-lane A/B verdict): the value
/// is the HOLDER'S PID (0 = free), not a bare 0/1 flag. The old flag had
/// exits only at the reclaim block's own returns (below); a task KILLED
/// while inside the block (the pagefault-OOM path can select the
/// sleeping holder itself, or any fatal SIGKILL lands mid-writeback
/// wait) funnels into do_exit without unwinding them, leaving the gate
/// stuck at 1 — every later allocation then takes the no-drain skip
/// path (the fake-OOM family; every fleet forensic block read
/// in_direct_reclaim=1, including each boot's first dump). do_exit now
/// clears the gate BY IDENTITY (reclaim_gate_exit_release), so the leak
/// is closed deterministically instead of hoping the block's exits ran.
static IN_DIRECT_RECLAIM: AtomicUsize = AtomicUsize::new(0);

/// How many times the exit path has cleared a gate the dying task still
/// held (each occurrence was a would-be permanent leak on the old
/// flag). Printed in the OOM-FORENSIC block; non-zero on a repro run is
/// the verification handle that the fix fires where the old kernel
/// wedged.
static RECLAIM_GATE_EXIT_RELEASES: AtomicUsize = AtomicUsize::new(0);

/// Leg-52 item 0: called from do_exit with the dying task's pid. Clears
/// the direct-reclaim gate IFF this task is still the recorded holder —
/// a gate already released (or held by another task) is untouched, so
/// the hook is a no-op on every normal exit (one failed CAS).
pub fn reclaim_gate_exit_release(pid: u32) {
    let holder = if pid == 0 { usize::MAX } else { pid as usize };
    if IN_DIRECT_RECLAIM
        .compare_exchange(holder, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let n = RECLAIM_GATE_EXIT_RELEASES.fetch_add(1, Ordering::Relaxed) + 1;
        // Bounded by actual mid-block deaths (rare by construction), so
        // each one is worth a serial line on the repro runs.
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_info!(
            "RECLAIM-GATE: pid {} died holding IN_DIRECT_RECLAIM; cleared ({} releases total)",
            pid,
            n
        );
        GATE_PHASE.store(GATE_PHASE_FREE, Ordering::Relaxed);
    }
}

// ==================== SP-5 gate census =============//
// stress-port round 3 (memory-fix1): the gate can be held for minutes
// while the zone refills around the holder (workers died and freed
// 122k pages; in_direct_reclaim stayed = holder pid across 4+ OOM
// dumps; vmscan freed 268->278 pages in ~40 s). The old evidence could
// not name WHERE the holder's time went. These stamps answer that:
// the holder's context notes its reclaim phase (one atomic store per
// phase transition), and the 1 Hz timer heartbeat prints a census line
// when the gate has been held >= GATE_STRAND_J — i.e. only on strands.
// Standard boots never hold the gate 2 s and print nothing; the
// always-on cost is one atomic load per heartbeat.
//
// Waiter side: tasks spinning in the bounded 64-attempt gate-wait loop
// are counted live; the ones that burned all 64 attempts WITHOUT the
// gate (their allocation then fails even though the zone may refill a
// moment later) are counted cumulatively, and a nested allocation made
// BY the holder itself (current == gate value — reclaim I/O paths
// re-entering alloc_pages while holding the gate) is counted as a
// self-fight: the holder CAS-looping against itself.
pub const GATE_PHASE_FREE: usize = 0;
pub const GATE_PHASE_ENTERED: usize = 1;
pub const GATE_PHASE_ROUND: usize = 2;
pub const GATE_PHASE_SHRINK: usize = 3;
pub const GATE_PHASE_ANON: usize = 4;
pub const GATE_PHASE_SWAPW: usize = 5;
pub const GATE_PHASE_DEEP: usize = 6;
pub const GATE_PHASE_RETRY: usize = 7;

/// Jiffies stamp of the successful gate CAS (reset per hold).
static GATE_TAKEN_J: AtomicU64 = AtomicU64::new(0);
/// Current holder phase (one of GATE_PHASE_*).
static GATE_PHASE: AtomicUsize = AtomicUsize::new(GATE_PHASE_FREE);
/// Jiffies stamp of the last phase transition.
static GATE_PHASE_J: AtomicU64 = AtomicU64::new(0);
/// try_to_free_pages rounds completed by the current holder.
static GATE_ROUNDS: AtomicU64 = AtomicU64::new(0);
/// Pages freed by the current holder's reclaim (rounds + deep drain).
static GATE_FREED: AtomicU64 = AtomicU64::new(0);
/// Deep-drain passes executed by the current holder.
static GATE_DEEP: AtomicU64 = AtomicU64::new(0);
/// Tasks currently inside the 64-attempt gate-wait loop.
static GATE_WAITERS: AtomicUsize = AtomicUsize::new(0);
/// Cumulative: waiters that exhausted all 64 attempts without the gate.
static GATE_EXHAUSTED: AtomicU64 = AtomicU64::new(0);
/// Cumulative: gate-wait loop iterations where the spinning task was
/// ITSELF the holder (nested alloc self-fight).
static GATE_SELF: AtomicU64 = AtomicU64::new(0);
/// Last exhaustion witness (pid + jiffies).
static GATE_LAST_EXH_PID: AtomicU64 = AtomicU64::new(0);
static GATE_LAST_EXH_J: AtomicU64 = AtomicU64::new(0);
/// Cumulative successful gate acquisitions (SP-5 round 4: distinguishes
/// one long hold from release+reacquire churn — the round-4 sweep boot 1
/// showed the SP-5 face at the OOM dumps with ZERO 1 Hz census lines,
/// which is either heartbeat starvation or short-hold churn).
static GATE_ACQS: AtomicU64 = AtomicU64::new(0);
/// Cumulative holds whose age at release crossed the strand bar (2 s).
static GATE_LONGHOLDS: AtomicU64 = AtomicU64::new(0);
/// Cumulative pages freed by ANY reclaim (kswapd rounds + direct-reclaim
/// holder rounds + the deep pre-OOM drain) — the SP-5 waiter-side
/// progress witness. The reference kernel's __alloc_pages_slowpath
/// retries the allocation while system-wide reclaim is making progress
/// (should_reclaim_retry consulting pgsteal deltas; no_progress only
/// accumulates across progress-free passes) — an allocation must not
/// FAIL just because a different task is mid-reclaim. Bumped from
/// balance_pgdat (covers both kswapd and the gate holder).
pub static RECLAIM_PROGRESS: AtomicU64 = AtomicU64::new(0);

/// Release the gate from the holder's allocation path. Every
/// alloc_pages_inner release site funnels through here so the SP-5
/// audit is uniform: a hold that aged past the strand bar prints one
/// GATE-LONGHOLD line AT RELEASE (process context — immune to timer
/// softirq starvation, unlike the 1 Hz census).
#[inline]
fn gate_release(holder: usize) {
    let now = crate::drivers::timer::get_jiffies();
    let age = now.saturating_sub(GATE_TAKEN_J.load(Ordering::Relaxed));
    if age >= 200 {
        GATE_LONGHOLDS.fetch_add(1, Ordering::Relaxed);
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_info!(
            "GATE-LONGHOLD holder={} age={}j phase={} phase_age={}j rounds={} freed={} deep={} acqs={} waiters={} exhausted={} selffight={}",
            holder,
            age,
            GATE_PHASE.load(Ordering::Relaxed),
            now.saturating_sub(GATE_PHASE_J.load(Ordering::Relaxed)),
            GATE_ROUNDS.load(Ordering::Relaxed),
            GATE_FREED.load(Ordering::Relaxed),
            GATE_DEEP.load(Ordering::Relaxed),
            GATE_ACQS.load(Ordering::Relaxed),
            GATE_WAITERS.load(Ordering::Relaxed),
            GATE_EXHAUSTED.load(Ordering::Relaxed),
            GATE_SELF.load(Ordering::Relaxed)
        );
    }
    IN_DIRECT_RECLAIM.store(0, Ordering::Release);
    GATE_PHASE.store(GATE_PHASE_FREE, Ordering::Relaxed);
}

#[inline]
fn gate_holder_is_me() -> bool {
    let holder = IN_DIRECT_RECLAIM.load(Ordering::Relaxed);
    if holder == 0 {
        return false;
    }
    let pid = crate::process::current_pid();
    let me = if pid == 0 { usize::MAX } else { pid as usize };
    holder == me
}

/// Phase stamp — called from reclaim code paths; only the gate holder's
/// context writes (kswapd shares the vmscan entry points but never
/// holds the gate, and its stamps would otherwise overwrite the
/// holder's).
#[inline]
pub fn gate_note_phase(p: usize) {
    if gate_holder_is_me() {
        GATE_PHASE.store(p, Ordering::Relaxed);
        GATE_PHASE_J.store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
    }
}

/// Round/progress stamp: a completed reclaim round that freed >0 pages.
/// Kept separate from gate_note_phase so the phase after a round
/// (RETRY, stamped by the caller) is not overwritten.
#[inline]
pub fn gate_note_round_done(freed: u64) {
    if gate_holder_is_me() {
        GATE_ROUNDS.fetch_add(1, Ordering::Relaxed);
        GATE_FREED.fetch_add(freed, Ordering::Relaxed);
    }
}

/// Deep-drain pass stamp: called once per drain_file_cache_before_oom
/// pass; also accumulates what the drain freed.
#[inline]
pub fn gate_note_deep_pass(freed: u64) {
    if gate_holder_is_me() {
        GATE_DEEP.fetch_add(1, Ordering::Relaxed);
        if freed > 0 {
            GATE_FREED.fetch_add(freed, Ordering::Relaxed);
        }
    }
}

/// SP-5 census: called from the 1 Hz timer heartbeat. Prints one line
/// when the gate has been held >= GATE_STRAND_J (2 s), naming the
/// holder, its phase + phase age, progress counters, the holder task's
/// scheduler state/CPU (cross-CPU safe read via the pid hash), and the
/// waiter-side counters. Rate-limited by construction (1 Hz call).
pub fn reclaim_gate_census() {
    let holder = IN_DIRECT_RECLAIM.load(Ordering::Relaxed);
    if holder == 0 || holder == usize::MAX {
        return;
    }
    let now = crate::drivers::timer::get_jiffies();
    let taken = GATE_TAKEN_J.load(Ordering::Relaxed);
    // Taken==0 can mean "never" only when the gate is also free; a
    // holder implies a successful CAS wrote a nonzero stamp (jiffies
    // starts at 0 only pre-timer, where no reclaim runs).
    let age = now.saturating_sub(taken);
    const GATE_STRAND_J: u64 = 200;
    if age < GATE_STRAND_J {
        return;
    }
    let phase = GATE_PHASE.load(Ordering::Relaxed);
    let phase_age = now.saturating_sub(GATE_PHASE_J.load(Ordering::Relaxed));
    // Best-effort holder task read (cross-CPU; the task may be exiting
    // concurrently — same discipline as the parkwalk census).
    let (tstate, tcpu) = {
        let t = crate::sched::find_task_by_pid(holder as u32);
        if t.is_null() {
            (0xFFFFFFFFu32, 0xFFFFu32)
        } else {
            // INV-PROC-BORROW-1 census arm (racy best-effort read).
            let t = crate::process::edges::borrow_task(t);
            (t.state().bits(), t.ti_cpu() as u32)
        }
    };
    let zone_free = super::pglist::first_node()
        .and_then(|n| n.zone(super::zone::ZoneType::ZoneNormal))
        .map(|z| z.nr_free())
        .unwrap_or(0);
    // falloc-wedge census addendum: the holder's last tick-interrupted RIP
    // (TICK_ENTRY_RIP is per-CPU, sampled every tick) — names where a
    // stranded holder is actually spinning, sampled once per second of
    // strand instead of guessing from the phase enum.
    let holder_rip = if tcpu != 0xFFFF {
        crate::interrupt::preempt::TICK_ENTRY_RIP[tcpu as usize].load(Ordering::Relaxed)
    } else {
        0
    };
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::pr_info!(
        "GATE-CENSUS holder={} age={}j phase={} phase_age={}j rounds={} freed={} deep={} task_state={:#x} tcpu={} zone_free={} waiters={} exhausted={} selffight={} last_exh_pid={} last_exh_age={}j holder_rip={:#x}",
        holder,
        age,
        phase,
        phase_age,
        GATE_ROUNDS.load(Ordering::Relaxed),
        GATE_FREED.load(Ordering::Relaxed),
        GATE_DEEP.load(Ordering::Relaxed),
        tstate,
        tcpu,
        zone_free,
        GATE_WAITERS.load(Ordering::Relaxed),
        GATE_EXHAUSTED.load(Ordering::Relaxed),
        GATE_SELF.load(Ordering::Relaxed),
        GATE_LAST_EXH_PID.load(Ordering::Relaxed),
        now.saturating_sub(GATE_LAST_EXH_J.load(Ordering::Relaxed)),
        holder_rip,
    );
}

/// Translate Rux's private GfpFlags namespace onto the reference gfp
/// mask values (the kmem:mm_page_alloc gfp_flags column carries the
/// reference mask — its print-fmt flag table names those values, not
/// Rux's internal bits).
fn gfp_reference_mask(g: GfpFlags) -> u64 {
    let mut m = 0u64;
    if g.0 & GfpFlags::GFP_KERNEL.0 != 0 {
        m |= 0xcc0;
    }
    if g.0 & GfpFlags::GFP_USER.0 != 0 {
        m |= 0x100cc0;
    }
    if g.0 & GfpFlags::GFP_ATOMIC.0 != 0 {
        m |= 0x820;
    }
    if g.0 & GfpFlags::GFP_DMA.0 != 0 {
        m |= 0x1;
    }
    if g.0 & GfpFlags::GFP_DMA32.0 != 0 {
        m |= 0x4;
    }
    if g.0 & GfpFlags::__GFP_ZERO.0 != 0 {
        m |= 0x100;
    }
    if g.0 & GfpFlags::__GFP_HIGHMEM.0 != 0 {
        m |= 0x2;
    }
    if g.0 & GfpFlags::__GFP_MOVABLE.0 != 0 {
        m |= 0x8;
    }
    m
}

/// The reference's gfp_migratetype(): __GFP_MOVABLE (Rux carries no
/// __GFP_RECLAIMABLE) selects MIGRATE_MOVABLE, everything else is
/// MIGRATE_UNMOVABLE.
fn gfp_migratetype(g: GfpFlags) -> i32 {
    if g.0 & GfpFlags::__GFP_MOVABLE.0 != 0 {
        2
    } else {
        0
    }
}

/// Allocate 2^order contiguous physical pages
///
/// DFX memwatch wrapper: captures the caller chain (frame-pointer walk,
/// valid at -O0) and feeds the page-level site table in debug::memwatch —
/// net growth per call-site is the physical-page leak signature.
pub fn alloc_pages(gfp_flags: GfpFlags, order: usize) -> usize {
    let phys = if !crate::debug::memwatch::armed() {
        alloc_pages_inner(gfp_flags, order)
    } else {
        let mw_s0: u64 = crate::debug::backtrace::current_frame_pointer();
        let phys = alloc_pages_inner(gfp_flags, order);
        if phys != 0 {
            let mut mw_frames: [u64; crate::debug::memwatch::SITE_FRAMES] =
                [0; crate::debug::memwatch::SITE_FRAMES];
            super::edges::walk_fp_chain(mw_s0, &mut mw_frames);
            crate::debug::memwatch::note_page_alloc(phys, order, &mw_frames);
        }
        phys
    };
    // Perf ring premature-free detector (hp88a hunt, TASK 87.11): one
    // relaxed load while no perf ring exists; while one does, verify
    // handed-out frames against the live ring set — a hit means a ring
    // frame was returned to the allocator while its event still lists
    // it (the sampler would write into the new owner).
    if phys != 0 && crate::perf::ring_frames_live() {
        crate::perf::ring_frame_check(phys, order);
    }
    // kmem:mm_page_alloc — the reference's __alloc_pages return record
    // (fired once per allocation, pfn -1 on failure exactly like the
    // reference's page==NULL path).
    if crate::trace::EVENT_MM_PAGE_ALLOC.armed() {
        crate::trace::trace_mm_page_alloc(
            if phys != 0 {
                phys_to_pfn(phys) as u64
            } else {
                u64::MAX
            },
            order as u32,
            gfp_reference_mask(gfp_flags),
            gfp_migratetype(gfp_flags),
        );
    }
    phys
}

/// Allocate 2^order contiguous physical pages
///
/// # Arguments
/// - `gfp_flags`: GFP flags controlling allocation behavior
/// - `order`: Order of allocation (2^order pages)
///
/// # Returns
/// - Physical address of the first page, or 0 if allocation fails
fn alloc_pages_inner(gfp_flags: GfpFlags, order: usize) -> usize {
    if order > MAX_ORDER {
        return 0;
    }

    // Try to allocate from the Zone system first
    // SAFETY: early boot or under allocator lock — exclusive node access.
    if let Some(node) = super::pglist::first_node_mut() {
        let zone_type = gfp_flags.zone_type();
        if let Some(zone) = node.zone_mut(zone_type) {
            if zone.is_initialized() {
                // Per-CPU pageset fast path (perf review 2026-10-31):
                // order-0 allocations — the page-fault / COW / page-cache
                // bulk class — are served from this CPU's pcp row with no
                // zone-lock acquisition; the lock is paid once per
                // PCP_BATCH refill. ZoneNormal only: the pcp rows cache
                // frames from that zone, and GFP-forced alternate zones
                // keep their exact historical semantics.
                if order == 0 && zone_type == ZoneType::ZoneNormal {
                    if let Some(pfn) = super::pcp::alloc_order0(zone) {
                        ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                        return pfn_to_phys(pfn);
                    }
                    // pcp miss with an exhausted row falls through to
                    // zone.alloc_pages below (which refills the row next
                    // time); a zone failure reaches the slow path as before.
                }
                if let Some(pfn) = zone.alloc_pages(order) {
                    ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                    // Page descriptors (refcount/mapcount/flags/order) were
                    // initialized by zone.alloc_pages INSIDE the zone lock —
                    // doing it here used to leave a lock-free window where
                    // the pages still looked free (review MM-H2).
                    return pfn_to_phys(pfn);
                }
                // Zone allocator failed — wake kswapd if below low watermark
                if !zone.watermark_ok(order, WMARK_LOW) {
                    super::kswapd::wakeup_kswapd(order as i32);
                }
                // Leg-15 pace: one tick per slowpath entry (zone fastpath
                // failed), syscost-gated counter only.
                crate::debug::syscost::note_slow();

                // Synchronous direct reclaim (Linux __alloc_pages_slowpath):
                // waking kswapd alone loses the race — the faulting task
                // returns OOM before the daemon has reclaimed anything.
                // GFP_KERNEL-style callers reclaim pages themselves (clean
                // page cache first, then anonymous pages to swap) and retry.
                // Skipped for GFP_ATOMIC (IRQ contexts must not block on I/O)
                // and while already inside reclaim (PF_MEMALLOC equivalent).
                if gfp_flags.0 & GfpFlags::GFP_ATOMIC.0 == 0 {
                    // GATE CONTENTION (the at-cap crawl): the gate used to be
                    // take-it-or-skip — when another task was mid-reclaim,
                    // THIS allocation skipped reclaim entirely and could
                    // return 0 while the reclaimer was freeing a 32-page
                    // batch (page-cache inserts bailed mid-batch, faults
                    // OOM-killed loaders; faultlat3 at-cap: 10-20 s single-
                    // page stalls). Wait for the gate instead: retry the
                    // fastpath (the reclaimer's freed pages may already
                    // cover us) and yield the CPU between attempts so the
                    // reclaimer and kswapd actually run. Bounded — a stuck
                    // holder falls through to the old skip path.
                    let mut gate_attempts = 0u32;
                    let mut held_gate = false;
                    // Item 0: stamp the holder's pid into the gate (0 is
                    // "free", so a pre-sched context claims usize::MAX) —
                    // do_exit clears a gate its dying task still holds.
                    let holder = {
                        let pid = crate::process::current_pid();
                        if pid == 0 { usize::MAX } else { pid as usize }
                    };
                    // PF_MEMALLOC parity (reference): an allocation made
                    // BY the current gate holder (reclaim's I/O paths
                    // re-entering alloc_pages mid-round) gets
                    // ALLOC_NO_WATERMARKS-style access instead of
                    // queueing — it must never wait on its own gate.
                    // Serve it from the zone fastpath; on failure fall
                    // through WITHOUT the wait loop (the holder's own
                    // round continues; a retry after release may serve
                    // it). Counted as the self-fight face by the census.
                    let nested_holder_alloc = holder != usize::MAX
                        && IN_DIRECT_RECLAIM.load(Ordering::Relaxed) == holder;
                    if nested_holder_alloc {
                        GATE_SELF.fetch_add(1, Ordering::Relaxed);
                        if let Some(pfn) = zone.alloc_pages(order) {
                            ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                            return pfn_to_phys(pfn);
                        }
                    } else {
                    GATE_WAITERS.fetch_add(1, Ordering::Relaxed);
                    // SP-5 fix (reference parity): track system-wide
                    // reclaim progress while waiting. The reference's
                    // allocation stalls RETRY as long as reclaim is
                    // freeing pages anywhere (should_reclaim_retry +
                    // pgsteal deltas); only progress-free passes
                    // accumulate toward giving up. A fixed 64-attempt
                    // cap converted a holder's slow-but-working swap
                    // reclaim into allocation FAILURE for every waiter
                    // — the fake-OOM kill chain (sweep boots 1-3:
                    // exhausted=4..8 vs acqs=2, holder crawling in
                    // SWAPW while the zone refilled around it).
                    let mut prog_last = RECLAIM_PROGRESS.load(Ordering::Relaxed);
                    let mut fatal_bail = false;
                    while gate_attempts < 64 {
                        // Reference fatal_signal_pending discipline: a
                        // dying allocator stops waiting (its fault
                        // owner is the kill path, not this loop).
                        if crate::sched::current_is_dying() {
                            fatal_bail = true;
                            break;
                        }
                        if IN_DIRECT_RECLAIM
                            .compare_exchange(0, holder, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            held_gate = true;
                            break;
                        }
                        // SP-5: an allocation made BY the current holder
                        // (reclaim's own I/O paths re-entering alloc_pages)
                        // fights its own gate here — count it; the census
                        // quantifies the self-fight face.
                        if IN_DIRECT_RECLAIM.load(Ordering::Relaxed) == holder
                            && holder != usize::MAX
                        {
                            GATE_SELF.fetch_add(1, Ordering::Relaxed);
                        }
                        if let Some(pfn) = zone.alloc_pages(order) {
                            ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                            GATE_WAITERS.fetch_sub(1, Ordering::Relaxed);
                            return pfn_to_phys(pfn);
                        }
                        // Progress reset: pages were freed by the holder
                        // or kswapd since the last check — keep waiting
                        // (the reference retries the allocation on
                        // exactly this evidence).
                        let prog = RECLAIM_PROGRESS.load(Ordering::Relaxed);
                        if prog != prog_last {
                            prog_last = prog;
                            gate_attempts = 0;
                        }
                        crate::sched::yield_cpu();
                        gate_attempts += 1;
                    }
                    GATE_WAITERS.fetch_sub(1, Ordering::Relaxed);
                    if !held_gate && gate_attempts >= 64 && !fatal_bail {
                        // SP-5: this allocation is about to FAIL because it
                        // never got the gate — the zone may refill moments
                        // later (the round-3 #3/#4 forensics: alloc failed
                        // while the holder's victims were being torn down).
                        GATE_EXHAUSTED.fetch_add(1, Ordering::Relaxed);
                        if holder != usize::MAX {
                            GATE_LAST_EXH_PID.store(holder as u64, Ordering::Relaxed);
                            GATE_LAST_EXH_J
                                .store(crate::drivers::timer::get_jiffies(), Ordering::Relaxed);
                        }
                    }
                    } // !nested_holder_alloc
                    if held_gate {
                        // SP-5 census: reset the per-hold progress stamps,
                        // then follow the holder's phases.
                        GATE_ACQS.fetch_add(1, Ordering::Relaxed);
                        GATE_TAKEN_J.store(
                            crate::drivers::timer::get_jiffies(),
                            Ordering::Relaxed,
                        );
                        GATE_ROUNDS.store(0, Ordering::Relaxed);
                        GATE_FREED.store(0, Ordering::Relaxed);
                        GATE_DEEP.store(0, Ordering::Relaxed);
                        gate_note_phase(GATE_PHASE_ENTERED);
                        for _ in 0..8 {
                            // Reference fatal_signal_pending: a dying
                            // holder stops reclaiming — its pages return
                            // at exit and the gate must not be carried
                            // through swap I/O it will never use.
                            if crate::sched::current_is_dying() {
                                break;
                            }
                            let freed = super::vmscan::try_to_free_pages(order as i32);
                            gate_note_phase(GATE_PHASE_RETRY);
                            if let Some(pfn) = zone.alloc_pages(order) {
                                ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                                gate_release(holder);
                                return pfn_to_phys(pfn);
                            }
                            if freed == 0 {
                                break; // no progress — do not spin
                            }
                        }
                        // DEEP FINAL ROUND (stress-fleet s17, leg 49B;
                        // design in perf-report.md 8.10.19): the 8
                        // steady-state rounds above drained at most
                        // ~8x32 = 256 pages — measured against kills
                        // that fired while 175-204 MB of clean file
                        // cache sat on the LRUs, two orders of magnitude
                        // short (the bounds are steady-state pace
                        // measures; nothing deliberately limits the
                        // pre-OOM effort). Before giving up: ONE deep
                        // drain sized to the actual shortfall, with the
                        // bulk active-list demotion that makes the
                        // never-scanned active pool reachable. Still
                        // inside the IN_DIRECT_RECLAIM gate (the drain
                        // uses shrink_reclaim, the direct-reclaim
                        // variant with dirty writeback). Standard boots
                        // never reach here (the rounds above satisfy
                        // them); the drain's counters read zero on the
                        // Tier-1 census.
                        let wmark_low = zone.watermark(super::zone::WMARK_LOW);
                        let shortfall = wmark_low
                            .saturating_add(1usize << order)
                            .saturating_sub(zone.nr_free());
                        let deep_target = shortfall.clamp(32, 8192);
                        // fatal_signal_pending parity (see the rounds
                        // loop): a dying holder skips the deep drain too.
                        if crate::sched::current_is_dying() {
                            gate_release(holder);
                        } else {
                        gate_note_phase(GATE_PHASE_DEEP);
                        let deep_freed =
                            super::vmscan::drain_file_cache_before_oom(deep_target);
                        gate_note_phase(GATE_PHASE_RETRY);
                        if deep_freed > 0 {
                            if let Some(pfn) = zone.alloc_pages(order) {
                                ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                                gate_release(holder);
                                return pfn_to_phys(pfn);
                            }
                        }
                        gate_release(holder);
                        }
                    }
                }

                // High-order allocation failed: try compaction to reduce fragmentation
                if order > 0 {
                    // Convert to raw pointer before passing to compact_zone.
                    // Use raw pointer for the subsequent alloc_pages call too,
                    // avoiding the aliasing UB of re-creating &mut from a raw
                    // pointer while the original &mut binding is still live.
                    let zone_ptr: *mut Zone = zone;
                    // zone_ptr is a valid pointer to an initialized zone
                    // (compact_zone is now a safe fn over the same pointer).
                    let cr = super::compact::compact_zone(zone_ptr, order);
                    if matches!(cr, super::compact::CompactResult::Success) {
                        // compact_zone does not destroy the zone; the
                        // pointer remains valid for the lifetime of the
                        // node (INV-SYSC-2 reachability arm).
                        let pfn =
                            crate::syscall::edges::boxed_mut(zone_ptr).alloc_pages(order);
                        if let Some(pfn) = pfn {
                            ZONE_ALLOCS.fetch_add(1, Ordering::Relaxed);
                            // Descriptors initialized under the zone lock.
                            return pfn_to_phys(pfn);
                        }
                    }
                }

                // FORENSIC (fake-OOM family): the allocator is about to fail
                // this allocation while the zone may still CLAIM free pages.
                // Dump the state once so the serial log shows whether the
                // free lists are genuinely empty or just unreachable.
                if order == 0 && zone.nr_free() > 0 {
                    oom_forensic_dump("alloc_pages(order=0) failed with free_cnt>0");
                }

                return 0;
            }
        }
    }

    // Zone system not initialized yet, use memblock
    // This should only happen during early boot before zone is set up
    LEGACY_ALLOCS.fetch_add(1, Ordering::Relaxed);
    // Flag any post-zone-init memblock page handout: memblock's bump
    // cursor overlaps the zone's seeded free lists, so a handout here
    // past zone init is a double-allocation in the making.
    if super::memblock::memblock_available_memory() > 0 {
        static LEG_WARN: core::sync::atomic::AtomicUsize =
            core::sync::atomic::AtomicUsize::new(0);
        if LEG_WARN.fetch_add(1, Ordering::Relaxed) < 5 {
            // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
            crate::pr_err!("page_alloc: legacy memblock alloc order={} after zone init", order);
        }
    }
    super::memblock::memblock_phys_alloc().unwrap_or(0)
}

/// Allocate a single page
pub fn alloc_page(gfp_flags: GfpFlags) -> usize {
    alloc_pages(gfp_flags, 0)
}

/// FORENSIC (fake-OOM family): one-shot allocator-state dump, printed when
/// the page allocator fails a demand-fault allocation (the kernel then kills
/// the faulting task with SIGKILL — "pagefault: Out of memory").
///
/// Distinguishes the failure classes that are indistinguishable from the
/// OOM message alone:
///  - genuine exhaustion: free counters AND walkable lists both ~0
///  - broken free lists: counters claim free pages, chain walk finds none
///    (a linked page's next_free was clobbered — everything past the break
///    is unreachable while still refcount==0)
///  - orphaned frames: descriptors say refcount==0 but the page is not on
///    any free list (freed through a path that never linked it, or unlinked
///    without relinking)
///  - inverse corruption: page is ON a free list but carries refcount>0
///    (a live frame wired into the buddy — will be handed out twice)
///
/// Rate-limited to the first 4 calls per boot (alloc failure storms would
/// otherwise flood the UART).
pub fn oom_forensic_dump(site: &str) {
    static DUMPS: AtomicUsize = AtomicUsize::new(0);
    if DUMPS.fetch_add(1, Ordering::Relaxed) >= 4 {
        return;
    }

    // Full accounting ledger first (debug/ledger.rs): where every managed
    // page went at this moment — the census + counter reconciliation that
    // attributes the "out of memory" to a category (or to drift).
    super::super::debug::ledger::dump(&alloc::format!("oom: {}", site));

    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!("==== OOM-FORENSIC #{} @ {} ====", DUMPS.load(Ordering::Relaxed), site);
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: in_direct_reclaim={} (holder pid; 0=free) gate_exit_releases={}",
        IN_DIRECT_RECLAIM.load(Ordering::Relaxed),
        RECLAIM_GATE_EXIT_RELEASES.load(Ordering::Relaxed)
    );
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: gate phase={} rounds={} freed={} deep={} waiters={} exhausted={} selffight={} taken_age={}j acqs={} longholds={} now_j={} taken_j={} prog={}",
        GATE_PHASE.load(Ordering::Relaxed),
        GATE_ROUNDS.load(Ordering::Relaxed),
        GATE_FREED.load(Ordering::Relaxed),
        GATE_DEEP.load(Ordering::Relaxed),
        GATE_WAITERS.load(Ordering::Relaxed),
        GATE_EXHAUSTED.load(Ordering::Relaxed),
        GATE_SELF.load(Ordering::Relaxed),
        crate::drivers::timer::get_jiffies()
            .saturating_sub(GATE_TAKEN_J.load(Ordering::Relaxed)),
        GATE_ACQS.load(Ordering::Relaxed),
        GATE_LONGHOLDS.load(Ordering::Relaxed),
        crate::drivers::timer::get_jiffies(),
        GATE_TAKEN_J.load(Ordering::Relaxed),
        RECLAIM_PROGRESS.load(Ordering::Relaxed)
    );
    // SP-5 clock discrimination: raw timebase + tick IRQ counts —
    // separates "read_time broke backward" from "timer IRQs stopped"
    // (the two ways now_j can lag or freeze).
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: clock tb={} irq0={} irq1={}",
        crate::drivers::timer::read_time(),
        crate::timer::WW_TICK_IRQ[0].load(core::sync::atomic::Ordering::Relaxed),
        crate::timer::WW_TICK_IRQ[1].load(core::sync::atomic::Ordering::Relaxed),
    );

    // SP-5 round 5: frozen-tick four-way discrimination (LAPIC LVT/TMICT/
    // TMCCT/IRR/ISR live snapshot, self + peer-via-IPI, arm trail). The
    // dump context still executes during the cascade by construction.
    crate::timer::tick_trap_report("oom");

    // SP-5 round 4: the reclaim round's per-page cost driver.
    {
        let (n, slow, max_ns) = super::swap::swap_write_census();
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::println!(
            "OOM-FORENSIC: swapwrite n={} slow={} max_ms={}",
            n,
            slow,
            max_ns / 1_000_000
        );
    }
    // SP-7: per-page skip reasons — why anon candidates never reach the
    // swap write above.
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!("OOM-FORENSIC: {}", super::vmscan::vscan_census_line());
    // falloc-wedge census: the page-cache reclaim/evict skip faces (same
    // SP-7 shape — names the filter that holds the file LRU hostage).
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: {}",
        crate::fs::page_cache::pcache_reclaim_census_line()
    );
    // Zone state: counters vs walkable chains
    // SAFETY: diagnostic read-only node access.
    if let Some(node) = super::pglist::first_node_mut() {
        for zt in [ZoneType::ZoneNormal, ZoneType::ZoneDma32, ZoneType::ZoneDma, ZoneType::ZoneMovable] {
            if let Some(zone) = node.zone(zt) {
                if !zone.is_initialized() {
                    continue;
                }
                let report = zone.forensic_free_report();
                // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                crate::println!(
                    "OOM-FORENSIC: zone {} free_cnt={} managed={} wmark min/low/high={}/{}/{}",
                    zone.zone_type().name(),
                    zone.nr_free(),
                    zone.managed_pages(),
                    zone.watermark(super::zone::WMARK_MIN),
                    zone.watermark(super::zone::WMARK_LOW),
                    zone.watermark(super::zone::WMARK_HIGH),
                );
                let mut walk_total = 0usize;
                for order in 0..=MAX_ORDER {
                    let (declared, walked, head) = report[order];
                    walk_total += walked << order;
                    if declared != 0 || walked != 0 {
                        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                        crate::println!(
                            "OOM-FORENSIC:   order {:>2}: declared={} walked={} head_pfn={}",
                            order, declared, walked, head
                        );
                    }
                }
                // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                crate::println!(
                    "OOM-FORENSIC:   walkable pages total={} vs free_cnt={}{}",
                    walk_total,
                    zone.nr_free(),
                    if walk_total == zone.nr_free() { "" } else { "  <== MISMATCH" }
                );
            }
        }
        // LRU sizes
        let mut l0 = 0usize;
        for lru_i in 0..super::pglist::NR_LRU_LISTS {
            let sz = node.lru_sizes[lru_i].load(Ordering::Relaxed);
            if sz > 0 {
                // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                crate::println!("OOM-FORENSIC: lru[{}] size={}", lru_i, sz);
            }
            l0 += sz;
        }
        if l0 == 0 {
            // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
            crate::println!("OOM-FORENSIC: all LRU lists empty");
        }
        // session-9 (r51/r58 follow-up): clean/dirty breakdown of the
        // FILE LRUs. ~200MB of UNMAPPED file cache sits on these lists
        // at the OOM point (free_cnt=13, mapped ~= anon) while direct
        // reclaim OOMs — the split decides between "reclaim never
        // reached them" (mostly CLEAN here -> scan/index drift or
        // pinned-by-refcount) and "dirty and unwriteable" (mostly
        // DIRTY/WRITEBACK here -> writeback starved under pressure).
        // Best-effort walk WITHOUT lru_lock (OOM forensic context;
        // single-page races acceptable — counters, not invariants).
        // Bound: 300k pages (~1.2G, more than any list can hold).
        for lru_i in [super::pglist::LRU_INACTIVE_FILE, super::pglist::LRU_ACTIVE_FILE] {
            let mut pfn = node.lru_heads[lru_i].load(Ordering::Relaxed);
            let (mut n, mut dirty, mut wb, mut refd, mut unev, mut locked) =
                (0usize, 0usize, 0usize, 0usize, 0usize, 0usize);
            while pfn != 0 && n < 300_000 {
                // SAFETY: forensic read-only flag access via the
                // descriptor array; pfn came off an LRU link chain.
                // INV-MM-2 chain arm.
                let p = match super::edges::page_ref_of(pfn) {
                    Some(p) => p,
                    None => break,
                };
                if p.test_flag(super::page_desc::PageFlag::Dirty) {
                    dirty += 1;
                }
                if p.test_flag(super::page_desc::PageFlag::Writeback) {
                    wb += 1;
                }
                if p.test_flag(super::page_desc::PageFlag::Referenced) {
                    refd += 1;
                }
                if p.test_flag(super::page_desc::PageFlag::Unevictable) {
                    unev += 1;
                }
                if p.is_locked() {
                    locked += 1;
                }
                n += 1;
                let next = p.lru_next();
                if next == pfn {
                    break; // self-loop guard (torn concurrent unlink)
                }
                pfn = next;
            }
            // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
            crate::println!(
                "OOM-FORENSIC: file-lru[{}] walked={} dirty={} writeback={} referenced={} unevictable={} locked={}",
                lru_i, n, dirty, wb, refd, unev, locked
            );
        }
    }

    // Page-descriptor census
    let st = super::page_desc::page_desc_stats();
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: desc used={} free={} reserved={} anon={} mapped={}",
        st.used_pages, st.free_pages, st.reserved_pages, st.anonymous_pages, st.mapped_pages
    );

    // Swap
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: swap active={}",
        super::swap::nr_active_swap()
    );

    // Seed-detector counters (see zone.rs)
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "OOM-FORENSIC: seed_alarms={} double_free_tripwires={}",
        super::zone::SEED_ALARMS.load(Ordering::Relaxed),
        super::zone::DOUBLE_FREE_COUNT.load(Ordering::Relaxed)
    );

    // Orphan / inverse-corruption scan over the whole mem_map (bounded by
    // the descriptors vmemmap actually mapped — see page_desc_stats for the
    // MAX_PAGES-vs-RAM clamp rationale; ~0.5M iterations, acceptable on the
    // diagnostic path).
    {
        use super::page_desc::{pfn_to_page, PageFlag, MIN_PFN, MAX_PAGES};
        let nr_descs =
            MAX_PAGES.min(super::vmemmap::vmemmap_stats().nr_pages);
        let mut orphan = 0usize;
        let mut inverse = 0usize;
        let mut orphan_first: [usize; 8] = [0; 8];
        let mut inverse_first: [usize; 8] = [0; 8];
        for i in 0..nr_descs {
            // Read-only descriptor access on the diagnostic path
            // (INV-MM-2 chain arm).
            let (rc, linked, reserved) = match super::edges::page_ref_of(MIN_PFN + i) {
                Some(p) => (p.refcount(), p.test_flag(PageFlag::OnFreelist), p.is_reserved()),
                None => continue,
            };
            if rc == 0 && !linked && !reserved {
                orphan += 1;
                if orphan <= 8 {
                    orphan_first[orphan - 1] = MIN_PFN + i;
                }
            } else if rc > 0 && linked {
                inverse += 1;
                if inverse <= 8 {
                    inverse_first[inverse - 1] = MIN_PFN + i;
                }
            }
        }
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::println!(
            "OOM-FORENSIC: orphan(unlinked,ref0)={} first={:?}",
            orphan, orphan_first
        );
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::println!(
            "OOM-FORENSIC: inverse(linked,ref>0)={} first={:?}",
            inverse, inverse_first
        );

        // Raw-UART copy of the decisive numbers. printk may be wedged
        // during the very storms this dump targets (the pt1 audit lost
        // every println line of this dump while the raw MEMLEDGER-COMPACT
        // line survived): zone counter-vs-walk mismatch for ZoneNormal
        // plus the corruption indices, one raw line.
        let mut zf = 0usize;
        let mut zm = 0usize;
        let mut zw = 0usize;
        // SAFETY: diagnostic read-only node access.
        if let Some(node) = crate::mm::pglist::first_online_node() {
            if let Some(zone) = node.zone(super::zone::ZoneType::ZoneNormal) {
                if zone.is_initialized() {
                    zf = zone.nr_free();
                    zm = zone.managed_pages();
                    let report = zone.forensic_free_report();
                    for order in 0..=super::zone::MAX_ORDER {
                        zw += report[order].1 << order;
                    }
                }
            }
        }
        crate::debug::ledger::oomfx_line(
            zf as u64,
            zw as u64,
            zm as u64,
            orphan as u64,
            inverse as u64,
            super::zone::SEED_ALARMS.load(Ordering::Relaxed) as u64,
            super::zone::DOUBLE_FREE_COUNT.load(Ordering::Relaxed) as u64,
        );
    }
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!("==== OOM-FORENSIC end ====");
}

/// Allocate up to `n` single (order-0) pages under ONE zone lock.
///
/// Batched companion to `alloc_page` for the page-cache bulk-insert path:
/// one lock acquisition for n pages instead of n. PHYSICAL addresses are
/// written to `out`; the return value is how many were actually allocated
/// (callers fall back to `alloc_pages` — with its reclaim slowpath — for
/// any remainder).
pub fn alloc_page_batch(gfp_flags: GfpFlags, n: usize, out: &mut [usize]) -> usize {
    if n == 0 || out.is_empty() {
        return 0;
    }
    // SAFETY: exclusive node access — same discipline as alloc_pages_inner.
    if let Some(node) = super::pglist::first_node_mut() {
        let zone_type = gfp_flags.zone_type();
        if let Some(zone) = node.zone_mut(zone_type) {
            if zone.is_initialized() {
                let want = core::cmp::min(n, out.len());
                // BUFW-PARITY: per-CPU row first (the reference's
                // per-cpu-pageset handout shape) — frames a recent free
                // cached on this CPU are handed out with no zone round
                // trip at all; only the remainder pays the (bulk) zone
                // path. ZoneNormal only, matching the row's discipline.
                let mut got = 0usize;
                // (alloc_page_batch is order-0-only by definition.)
                if zone_type == ZoneType::ZoneNormal {
                    got = super::pcp::alloc_order0_batch(zone, want, out);
                }
                if got < want {
                    got += zone.alloc_pages_order0_batch(want - got, &mut out[got..]);
                }
                if got > 0 {
                    ZONE_ALLOCS.fetch_add(got, Ordering::Relaxed);
                }
                // pfn -> phys for API symmetry with alloc_page.
                for p in out.iter_mut().take(got) {
                    *p = pfn_to_phys(*p);
                }
                return got;
            }
        }
    }
    0
}

/// Allocate a page and zero it
pub fn get_zeroed_page(gfp_flags: GfpFlags) -> usize {
    let addr = alloc_page(gfp_flags);
    if addr != 0 {
        // SAFETY: addr is a valid physical address just allocated by alloc_page.
        // phys_to_virt converts it to the corresponding virtual address in the
        // kernel linear mapping region, which is safe to write to.
        // Writing PAGE_SIZE bytes is within the allocated page.
        let virt = crate::arch::mm::phys_to_virt(
            crate::arch::mm::PhysAddr::new(addr as u64),
        );
        // Fresh allocation, exclusively owned (INV-MM-7 page-slice arm).
        super::edges::page_slice_mut(virt.0 as usize).fill(0);
    }
    addr
}

/// Count of user leaf PTEs skipped by PTE walkers because the mapped
/// frame is foreign (boot-reserved). Readable from memwatch-style dumps;
/// nonzero after drm GEM activity is expected and healthy.
pub static FOREIGN_LEAF_SKIPS: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// True when `phys` is a boot-reserved frame (kernel image, kernel heap,
/// slab, vmemmap, dtb). A USER leaf PTE mapping such a frame points at
/// FOREIGN memory: drm GEM dumb buffers and the virtio-gpu framebuffer
/// backing are kernel-heap allocations that get mmap(2)'d into userspace
/// (see drm::create_dumb + gem_mmap_resolve). The pageDesc belongs to
/// whichever subsystem owns the frame, so every PTE walk (fork copy,
/// unmap/zap, full teardown) must SKIP these frames entirely: no
/// get_page, no rmap, no put_page, no free. The owner accounts the
/// mappings on its own — one `vm_ops` reference per VMA record
/// (INV-VMA-5) — and releases the frame through its own path when that
/// count reaches zero (GemObject::drop → heap dealloc); a walk that
/// counted these frames too would free the owner's memory.
///
/// History: before this discriminator, fork's COW copy get_page()'d the
/// foreign GEM frames and the LAST teardown's put hit 0 and called
/// free_pages on kernel-heap phys — one loud pr_err PER FRAME from a
/// free context (sc83: a 7442-line REFUSED flood sweeping ~24 MB of
/// heap phys while the walk monopolized its locks; the printk storm
/// itself wedged the box). Generalizes the older framebuffer-range
/// special cases in both arches' walkers.
#[inline]
pub fn is_foreign_user_frame(phys: usize) -> bool {
    let foreign = crate::mm::memblock::memblock().is_reserved(phys);
    if foreign {
        FOREIGN_LEAF_SKIPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    foreign
}

/// Rate-limited evidence printer for free_pages refusals/drops: the
/// first `DETAIL_BUDGET` events print in full, afterwards only one line
/// per `SUMMARY_EVERY` events. A single corrupted PTE tree can sweep
/// thousands of frames through here — per-frame printk from a free
/// context (console locks + UART at 115200) is itself a wedge vector
/// (sc83), so the flood is capped while the evidence survives.
fn report_free_refusal(detail_msg: &core::fmt::Arguments) {
    use core::sync::atomic::Ordering::Relaxed;
    const DETAIL_BUDGET: usize = 8;
    const SUMMARY_EVERY: usize = 4096;
    static COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    let n = COUNT.fetch_add(1, Relaxed);
    if n < DETAIL_BUDGET {
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_err!("{}", detail_msg);
    } else if (n + 1) % SUMMARY_EVERY == 0 {
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_err!(
            "free_pages: refused/dropped {} frames so far (per-frame prints suppressed)",
            n + 1
        );
    }
}

/// mm-side release of a PCACHE (page-cache-backed) mapping leaf whose
/// descriptor put just returned 0 (pcachewedge lane, 2026-11-15).
///
/// A non-RO PCACHE leaf's frame ALWAYS belongs to the page cache while
/// the cache entry lives: the cache holds the frame's base descriptor
/// reference (the allocator's grant at insert, never dropped by the
/// cache — its release path frees through `release_page_frame` without
/// consulting the descriptor refcount), and every mapping adds its own
/// `get_page` at install (filemap_bookkeep / fork's copy walk). A
/// descriptor put reaching 0 here therefore means the mapping's own
/// reference was already consumed somewhere else — a PHANTOM put.
///
/// Freeing would hand a frame the page cache still owns (map entry +
/// LRU link) to the zone allocator; the frame is then re-allocated
/// (observed: as a page table, PT_LEDGER-stamped) while the cache still
/// lists it, and the cache's own later release (eviction, invalidate,
/// final put) frees the LIVE new owner: the RAW-FREE-OF-LIVE-TABLE
/// double-hand behind the fammm-window corruption cascade (PTE values
/// scribbled into recycled task memory, oops-killed lock holders, the
/// fdreapd starvation wedge). Reproduced and stack-attributed in the
/// pcachewedge fammm boot: evict_one_locked → release_page_frame freeing
/// pfn 0x7e41d while the ledger still stamped it live.
///
/// Discipline (same shape as the REUSE-WHILE-MAPPED tripwire in
/// free_pages): LEAK the frame — bounded, one frame per phantom put —
/// and name it. There is no legitimate mm-side zero-put free of a
/// cache-backed leaf: the cache's release paths never run through
/// put_page.
pub fn pcache_leaf_phantom_zero_put(phys: usize, site: &str) {
    use crate::debug::driftwatch;
    use core::sync::atomic::Ordering::Relaxed;
    driftwatch::PCACHE_LEAF_PHANTOM_PUT.fetch_add(1, Relaxed);
    static REPORTS: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    let n = REPORTS.fetch_add(1, Relaxed);
    if n < 8 {
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_err!(
            "pcache-leaf phantom zero-put: frame {:#x} still cache-owned (site {}) — leaking instead of freeing",
            phys,
            site
        );
        crate::debug::backtrace::dump_stack();
    } else if (n + 1) % 4096 == 0 {
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_err!(
            "pcache-leaf phantom zero-put: {} frames leaked so far (prints suppressed)",
            n + 1
        );
    }
    // mmforensics (early-put hunt): the PRODUCER-side capture — this is
    // the moment the mapping's descriptor reference is proven missing.
    // The ref-transition ring replay in the capture names the path that
    // consumed it early. Takes no locks (PTE-lock context is fine).
    crate::debug::mmforensics::capture_frame(phys >> 12, "pcache-phantom-put");
    // Intentionally NO free: the page cache owns the frame.
    // QUARANTINE (mmforensics lane): the mapping's reference was consumed
    // early — the frame is (or is about to be) double-tracked. Mark it so
    // no free path can ever hand it to a new owner while the surviving
    // references (cache entry, stale PTEs) still name it.
    crate::arch::mm::mmu_init::PtLedger::poison_table((phys >> 12) as u64);
    crate::debug::driftwatch::MM_POISONED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Free contiguous physical pages
///
/// # Arguments
/// - `addr`: Physical address of the first page
/// - `order`: Order of the allocation
pub fn free_pages(addr: usize, order: usize) {
    use crate::debug::driftwatch as dw;
    if addr == 0 {
        dw::FREE_NULL.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return;
    }

    // kmem:mm_page_free — the free-side record at entry (the
    // reference's __free_pages_ok fires before the page meets the PCP
    // lists / the buddy; Rux's single free funnel carries every order —
    // see the event's divergence note).
    if crate::trace::EVENT_MM_PAGE_FREE.armed() {
        crate::trace::trace_mm_page_free(phys_to_pfn(addr) as u64, order as u32);
    }

    // REUSE-WHILE-MAPPED tripwire (b88 samgr heap corruption hunt): a
    // frame whose descriptor still says "mapped" must never re-enter the
    // zone — the surviving PTE would alias the next allocation and the
    // two owners scribble over each other (observed as mallocng meta
    // corruption and a zeroed binder write buffer in samgr, with NO
    // PTE-OVERWRITE at map time because the old leaf simply stayed).
    // Refuse the free (bounded leak) and name the frame; the mapping
    // keeps working, so the boot survives to reveal more.
    {
        let pd_ref = super::edges::page_ref_of(phys_to_pfn(addr));
        if pd_ref.is_some_and(|p| p.is_mapped()) {
            static MAPPED_FREES: core::sync::atomic::AtomicUsize =
                core::sync::atomic::AtomicUsize::new(0);
            dw::FREE_REFUSED_MAPPED
                .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if MAPPED_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 8 {
                // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                crate::pr_err!(
                    "free_pages: REFUSED frame {:#x} order {} still MAPPED (mapcount {}) pid {} — leaking instead of aliasing",
                    addr,
                    order,
                    pd_ref.map(|p| p.mapcount()).unwrap_or(0),
                    crate::process::current_pid()
                );
                crate::debug::backtrace::dump_stack();
            }
            // mmforensics (early-put hunt): a free of a still-mapped
            // frame is the premature-free face of the same producer
            // family — capture names the frame and its referees.
            crate::debug::mmforensics::capture_frame(phys_to_pfn(addr), "free-while-mapped");
            return;
        }
    }

    // mmforensics (early-put hunt, 2026-11-15): an mm-side free of a
    // frame the page cache still owns. Every legitimate cache-side free
    // funnels through page_cache::release_page_frame, which clears the
    // PageCache type and the eviction keys (mapping/index) BEFORE the
    // free_page call — a frame arriving HERE still PageCache-typed with
    // its mapping key live is being freed by a foreign path (observed:
    // a teardown/unmap leaf put reaching 0 on a cache-owned frame — the
    // phantom-put's free face; first boot's capture #1 ring: PUT
    // old=1->0 with NO matching get since the frame's cache insert).
    // Under rux:mmforensics (retired dfx=mmforensics): capture AT this moment (the rings still
    // hold the fresh evidence — the install sites, the transition
    // sequence) and REFUSE the free (quarantine-leak), so the frame
    // never re-enters circulation and scrambles the trail.
    if crate::trace::EVENT_MMFORENSICS.armed() {
        // Read-only descriptor access on the diagnostic path
        // (INV-MM-2).
        if let Some(p) = super::edges::page_ref_of(phys_to_pfn(addr)) {
            if p.page_type() == crate::mm::page_desc::PageType::PageCache
                && !p.mapping().is_null()
            {
                static CACHE_FREES: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                let n = CACHE_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                if n < 8 {
                    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                    crate::pr_err!(
                        "free_pages: REFUSED frame {:#x} still CACHE-OWNED (type PageCache, mapping key live, refcount {}) pid {} — phantom-put free face",
                        addr,
                        p.refcount(),
                        crate::process::current_pid()
                    );
                    crate::debug::backtrace::dump_stack();
                }
                crate::debug::mmforensics::capture_frame(
                    phys_to_pfn(addr),
                    "free-of-live-cache-entry",
                );
                crate::debug::driftwatch::MM_POISON_FREES
                    .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                return;
            }
        }
    }

    // Sentinel: a kernel VMA (or any address outside the managed physical
    // range) entering the zone poisons the freelist — the next alloc
    // returns it as a wild phys. (x86_64 diagnostic from the feature
    // branch; kept as a cheap guard.)
    //
    // Fake-OOM fix: the bound used to be a hard-coded 4 GiB ceiling, but
    // qemu virt maps guest DRAM starting at 0x8000_0000, so on -m 4G HALF
    // the RAM (0x1_0000_0000..0x1_8000_0000) is above it — every free of
    // an above-4G page was dropped and the frame leaked (oomchurn anon
    // 2600 MB on 4G: exactly 524288 WILD lines = 2 GiB leaked on one
    // munmap; rerunning the workload then fails with a page allocator
    // "out of memory" while most of the RAM is only leaked, not used).
    // The managed-range check rejects genuinely wild addresses (kernel
    // VMAs are far outside it) while accepting every page the zone can
    // hand out — the two sets must agree by construction.
    if !super::page_desc::phys_valid(addr) {
        dw::FREE_DROPPED_WILD.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // Caller diagnostic is x86-only (frame-pointer walk via att_syntax
        // asm); the riscv64 build has no equivalent and just drops it.
        // Rate-limited (see report_free_refusal): a wild sweep hits this
        // per frame.
        #[cfg(feature = "x86_64")]
        {
            let ret: u64 = super::edges::x86_caller_return_address();
            report_free_refusal(&format_args!(
                "free_pages: WILD addr={:#x} order={} caller={:#x}",
                addr, order, ret
            ));
        }
        #[cfg(not(feature = "x86_64"))]
        {
            report_free_refusal(&format_args!(
                "free_pages: WILD addr={:#x} order={}",
                addr, order
            ));
        }

        return;
    }

    // NEVER return a boot-reserved frame (kernel image, kernel heap, slab,
    // vmemmap, dtb) to the zone allocator. The kernel heap lives in a
    // memblock-reserved region and hosts every Task/file object; a forged
    // or stale PTE walking through the mm-teardown path used to be able to
    // put_page+free_pages an arbitrary physical frame — if that frame was
    // heap memory, the next zone allocation handed kernel objects to a
    // user mapping (observed: corrupted task children lists, do_wait
    // panics). Refuse loudly and keep the frame leaked instead.
    if crate::mm::memblock::memblock().is_reserved(addr) {
        dw::FREE_REFUSED_RESERVED
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // Rate-limited (see report_free_refusal): sc83 showed a 7442-line
        // flood of this exact line from one teardown walk of drm-GEM-mapped
        // kernel-heap frames; the printk storm from the free context was
        // itself a wedge vector. The walker-side is_foreign_user_frame skip
        // now prevents the GEM case from reaching here at all — this
        // refusal remains the last-line defense for genuinely forged frees.
        report_free_refusal(&format_args!(
            "free_pages: REFUSED boot-reserved frame {:#x} order {} — not returned to zone",
            addr, order
        ));
        return;
    }

    // SIGILL-stamp tripwire (gnome-sigill diagnostic): a STAMPED frame
    // (file-fill page of a user mapping) reached the allocator from a
    // path the teardown adjudicator (mmu_init::release_user_leaf) does
    // not cover.
    //   owner == dying pid : legal final put of the owner's own frame —
    //       drop the stamp and allow the free (counted, silent: printk
    //       from free contexts wedges the box).
    //   owner != dying pid : foreign free — the frame may still be mapped
    //       by a live process (its r-x text); recycling it is the SIGILL
    //       mechanism. Under rux:mmforensics (retired dfx=mmforensics) refuse the free (leak) and
    //       print the evidence; with the switch off, clear the stamp and
    //       keep the historical allocator behavior.
    // The walk-path (exit/unmap) frees are adjudicated properly in
    // release_user_leaf — owner-map scan, lifecycle replay, refusal.
    static TEXT_OWN_FREES: core::sync::atomic::AtomicUsize =
        core::sync::atomic::AtomicUsize::new(0);
    {
        let pfn = phys_to_pfn(addr);
        let stamped = if order == 0 {
            crate::mm::page_desc::text_stamp_get(pfn)
        } else {
            // block free: check the first and last member
            match crate::mm::page_desc::text_stamp_get(pfn) {
                Some(s) => Some(s),
                None => crate::mm::page_desc::text_stamp_get(
                    pfn + (1usize << order) - 1,
                ),
            }
        };
        if let Some((owner_pid, owner_va)) = stamped {
            let dying = crate::process::current_pid();
            if owner_pid == dying {
                crate::mm::page_desc::text_stamp_remove(pfn);
                // Silent by design: printing from free_pages contexts (any
                // spinlock-holding path can free pages) floods printk and
                // perturbs timing enough to soft-lockup the box. The count
                // is readable from the FOREIGN report below.
                TEXT_OWN_FREES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            } else if crate::trace::EVENT_MMFORENSICS.armed() {
                crate::mm::page_desc::text_stamp_remove(pfn);
                #[cfg(feature = "riscv64")]
                {
                    // Attribution: the dying context's page-table ROOT (to
                    // correlate with the FUT teardown ring / EARLY-ROOT-FREE
                    // witnesses) plus a symbolizable kernel backtrace via
                    // the dfx unwinder (printk-free console writer, safe
                    // under the locks this path can hold).
                    let root = crate::sched::current()
                        .and_then(|t| t.address_space().map(|mm| mm.root_ppn()))
                        .unwrap_or(0);
                    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                    crate::pr_err!(
                        "TEXTFREE-FOREIGN pfn={:#x} order={} owner_pid={} owner_va={:#x} dying_pid={} dying_root={:#x} ownfrees={} — free REFUSED (leaked)",
                        pfn, order, owner_pid, owner_va, dying, root,
                        TEXT_OWN_FREES.load(core::sync::atomic::Ordering::Relaxed)
                    );
                    crate::debug::backtrace::dump_stack();
                    dw::FREE_REFUSED_TEXT
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                }
                #[cfg(not(feature = "riscv64"))]
                {
                    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
                    crate::pr_err!(
                        "TEXTFREE-FOREIGN pfn={:#x} order={} owner_pid={} owner_va={:#x} dying_pid={} — free REFUSED (leaked)",
                        pfn, order, owner_pid, owner_va, dying
                    );
                    dw::FREE_REFUSED_TEXT
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                }
                return;
            } else {
                // Switch off: keep historical behavior, just drop the stamp.
                crate::mm::page_desc::text_stamp_remove(pfn);
            }
        }
    }

    // DFX memwatch: attribute the free back to the site that stamped this
    // block (page-level leak accounting — see debug::memwatch).
    crate::debug::memwatch::note_page_free(addr, order);

    let pfn = phys_to_pfn(addr);

    // Try to free to the Zone system first
    // SAFETY: exclusive node access — caller must ensure no concurrent mutation.
    if let Some(node) = super::pglist::first_node_mut() {
        // Try each zone type to find which one contains this PFN.
        // ZoneMovable included (review 4.7): pages allocated with
        // __GFP_MOVABLE live there and silently leaked when their free
        // fell through this list.
        for zone_type in [
            ZoneType::ZoneNormal,
            ZoneType::ZoneMovable,
            ZoneType::ZoneDma32,
            ZoneType::ZoneDma,
        ] {
            if let Some(zone) = node.zone_mut(zone_type) {
                if zone.is_initialized() {
                    let start_pfn = zone.start_pfn();
                    let end_pfn = zone.end_pfn();
                    if pfn >= start_pfn && pfn < end_pfn {
                        // Per-CPU pageset fast path (perf review
                        // 2026-10-31): eligible order-0 frames cache on
                        // this CPU with no zone-lock round trip; every
                        // tripwire above (mapped/wild/reserved/text) has
                        // already passed, and pcp::free_order0 owns the
                        // OnPcp double-free tripwire. Cache full -> the
                        // drain inside free_order0 returns frames to the
                        // buddy in bulk.
                        if order == 0
                            && zone_type == ZoneType::ZoneNormal
                            && super::pcp::free_order0(pfn, zone)
                        {
                            dw::FREE_OK.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                            return;
                        }
                        zone.free_pages(pfn, order);
                        dw::FREE_OK.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        return;
                    }
                }
            }
        }
    }

    // Page doesn't belong to any zone - this shouldn't happen in normal operation
    // Pages allocated via memblock during early boot are not tracked and don't need freeing
    dw::FREE_NO_ZONE.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

/// Free a single page
pub fn free_page(addr: usize) {
    free_pages(addr, 0);
}

// ==================== Page Helper Functions ====================

/// Get the page descriptor for a kernel VIRTUAL address (linear mapping).
///
/// Review 4.x: the old implementation treated the argument as a PHYSICAL
/// address (`addr / PAGE_SIZE`) while every caller-visible name says
/// "virt" — for any kernel-linear VA the PFN came out ~PAGE_OFFSET/PAGE_SIZE
/// too large, yielding a wild descriptor. Now the address is properly
/// translated through virt_to_phys() (identity-mapped legacy region
/// included); addresses outside both fall through to virt_to_phys's
/// warned identity behavior.
pub fn virt_to_page(addr: usize) -> *mut Page {
    pfn_to_page_mut(virt_to_pfn(addr))
}

/// Get page frame number from a kernel virtual address.
pub fn virt_to_pfn(addr: usize) -> usize {
    let phys = crate::arch::mm::virt_to_phys(
        crate::arch::mm::VirtAddr::new(addr as u64),
    );
    (phys.bits() as usize) / PAGE_SIZE
}

/// Get physical address from page descriptor
pub fn page_to_phys(page: &Page) -> usize {
    super::page_desc::page_to_pfn(page) * PAGE_SIZE
}

/// Get the kernel-linear virtual address of a page described by `page`.
pub fn page_to_virt(page: &Page) -> usize {
    let phys = page_to_phys(page);
    crate::arch::mm::phys_to_virt(
        crate::arch::mm::PhysAddr::new(phys as u64),
    )
    .bits() as usize
}

// ==================== Dead-code removal note (review 4.7) ====================
// The THIRD buddy implementation that used to live here (struct
// BuddyAllocator + static KERNEL_BUDDY + init_kernel_buddy/buddy_alloc/
// buddy_free/buddy_stats) had ZERO callers: the kernel heap uses
// mm/buddy_allocator.rs (GLOBAL_ALLOCATOR) and physical pages go through
// the zone system in this file. Three coexisting buddy implementations
// tripled the audit surface for the same invariants; this one is deleted.
// The remaining two: zone.rs (Zone::alloc_pages/free_pages) and
// buddy_allocator.rs (#[global_allocator]).
// ==================== Zone System Initialization ====================

/// Initialize the zone system with physical memory
///
/// This replaces the separate user_phys_allocator with a unified zone system.
/// All physical page allocation should go through the zone system after this.
///
/// # Arguments
/// - `phys_start`: Physical memory start address
/// - `phys_size`: SIZE OF THE PFN SPAN (max region end − phys_start),
///   including MMIO holes — matching the descriptor/vmemmap sizing. The
///   zone spans the whole discovered map; only memblock-FREE pages are
///   seeded, so holes and static regions contribute no free pages.
/// - `kernel_end`: legacy, unused (the zone no longer starts after the
///   heap/slab window — that clamp is what left ~980 MB below
///   KERNEL_HEAP_PHYS permanently unmanaged on x86_64).
pub fn init_zone_system(phys_start: usize, phys_size: usize, _kernel_end: usize) {
    // Initialize node data structure: called once during early boot
    // before any page allocation (init_node_data is now a safe fn).
    init_node_data();

    // Get mutable node
    let node = match node_data_mut(0) {
        Some(n) => n,
        None => {
            // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
            crate::println!("page_alloc: Failed to get node 0 for zone initialization");
            return;
        }
    };

    // Validate phys_size against the descriptor ceiling (fake-OOM fix:
    // the old limit here was the Kernel.toml NOMINAL size, so >2GiB
    // machines silently lost every page above the line — see the
    // MAX_PAGES comment in page_desc.rs). The runtime descriptor count is
    // published by init_vmemmap from the same discovered memory map, so
    // vmemmap bounds stay consistent with the zone span.
    let max_pages = super::page_desc::MAX_PAGES;
    let max_phys_size = max_pages * PAGE_SIZE;
    let effective_phys_size = phys_size.min(max_phys_size);
    if effective_phys_size != phys_size {
        // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
        crate::pr_err!(
            "page_alloc: phys_size {}MB exceeds MAX_PAGES limit {}MB, truncating",
            phys_size / (1024 * 1024), max_phys_size / (1024 * 1024));
    }

    // Initialize node with total memory range
    let start_pfn = phys_start / PAGE_SIZE;
    let total_pages = effective_phys_size / PAGE_SIZE;
    node.init(start_pfn, total_pages, total_pages);

    // ZONE_NORMAL spans the WHOLE discovered PFN space (fake-OOM family):
    // the old span started at `kernel_end` (heap+slab end), so on x86_64
    // every memblock-free page below it — ~980 MB between the kernel
    // image and the heap at 0x40000000 — was never seeded and stayed
    // permanently unallocatable while the OOM killer fired (census:
    // 237,521 of 524,140 descriptors rc==0, unlinked, unmanaged on one
    // 2G boot). Linux parity: the zone spans present memory; reserved
    // ranges and non-RAM holes inside the span are simply never seeded,
    // and the memblock_is_reserved / PageFlag::Reserved guards on the
    // free path refuse anything forged against them.
    let alloc_start_pfn = start_pfn;
    let alloc_end_pfn = start_pfn + total_pages;
    let alloc_start = alloc_start_pfn * PAGE_SIZE;
    let alloc_end = alloc_end_pfn * PAGE_SIZE;

    // Create and initialize ZONE_NORMAL
    let mut zone = Zone::new(ZoneType::ZoneNormal, 0, 0);
    zone.init(alloc_start_pfn, alloc_end_pfn);

    // Add pages to the zone's buddy allocator
    // Use memblock_for_each_free_range to iterate over FREE memory ranges only
    // Free all memblock-reserved pages to the buddy allocator
    let mut total_added = 0usize;

    super::memblock::memblock_for_each_free_range(alloc_start, alloc_end, |free_start, free_end| {
        // Convert to PFNs. Round the start UP and the end DOWN: a
        // PARTIALLY-reserved page must never reach the buddy allocator —
        // memblock reservations are byte ranges (e.g. the FDT /chosen
        // initrd range), and truncating them onto page boundaries handed
        // the tail page of a >4KB initrd to the allocator, whose first
        // allocations overwrote the image (gzip "corrupt deflate
        // stream" for every initrd larger than one page).
        let range_start_pfn = (free_start + PAGE_SIZE - 1) / PAGE_SIZE;
        let range_end_pfn = free_end / PAGE_SIZE;
        let range_pages = range_end_pfn.saturating_sub(range_start_pfn);

        if range_pages == 0 {
            return;
        }

        // Add pages in this free range to the zone
        let mut remaining = range_pages;
        let mut current_pfn = range_start_pfn;

        while remaining > 0 {
            // Find highest order that fits and is aligned
            let mut order = 0;
            for o in (0..=MAX_ORDER).rev() {
                let block_size = 1usize << o;
                if current_pfn % block_size == 0 && remaining >= block_size {
                    order = o;
                    break;
                }
            }

            // Add directly to zone's free list without buddy merging
            // During initialization, we know pages are not in any list yet
            zone.add_to_free_list_init(current_pfn, order);
            total_added += 1usize << order;

            current_pfn += 1usize << order;
            remaining -= 1usize << order;
        }
    });

    // Managed pages = what the buddy actually owns (span minus reserved
    // ranges and non-RAM holes), like Linux zone->managed_pages vs
    // spanned_pages. The old span-equals-managed accounting overstated
    // availability and sized watermarks off phantom pages.
    zone.set_managed_pages(total_added);

    // Add zone to node
    node.add_zone(ZoneType::ZoneNormal, zone);

    // Setup per-zone watermarks
    if let Some(zone_ref) = node.zone(ZoneType::ZoneNormal) {
        let total_managed = zone_ref.managed_pages();
        let refs: [&Zone; 1] = [zone_ref];
        super::zone::setup_per_zone_wmarks(&refs, total_managed);
    }

    // One-line boot banner: span vs seeded vs holes, so any future
    // structural loss is visible immediately.
    let span_pages = alloc_end_pfn - alloc_start_pfn;
    // HOTPATH-PRINT: allocator diagnostic — gated/budgeted (static-N cap, trace-event, or error-path arm; see the guard above)
    crate::println!(
        "page_alloc: zone Normal span={} pages ({} MB), seeded={} ({} MB), unmanaged-in-span={} ({} MB)",
        span_pages, span_pages * PAGE_SIZE / (1024 * 1024),
        total_added, total_added * PAGE_SIZE / (1024 * 1024),
        span_pages.saturating_sub(total_added),
        span_pages.saturating_sub(total_added) * PAGE_SIZE / (1024 * 1024)
    );
}

// ==================== Page Allocation APIs ====================

/// __get_free_pages - Allocate contiguous pages
///
/// # Safety
/// Caller must ensure the returned physical address is used only by the kernel
/// and freed exactly once via `__free_pages` with the correct order.
pub fn __get_free_pages(gfp_flags: GfpFlags, order: usize) -> usize {
    alloc_pages(gfp_flags, order)
}

/// __get_free_page - Allocate a single page
///
/// # Safety
/// Caller must ensure the returned physical address is used only by the kernel
/// and freed exactly once via `__free_page`.
pub fn __get_free_page(gfp_flags: GfpFlags) -> usize {
    alloc_page(gfp_flags)
}

/// __get_zeroed_page - Allocate and zero a page
///
/// # Safety
/// Caller must ensure the returned physical address is used only by the kernel
/// and freed exactly once via `__free_page`.
pub fn __get_zeroed_page(gfp_flags: GfpFlags) -> usize {
    get_zeroed_page(gfp_flags)
}

/// __free_pages - Free pages
///
/// # Safety
/// `addr` must be a physical address previously returned by `__get_free_pages`
/// with the same `order`, and must not have been freed already.
pub fn __free_pages(addr: usize, order: usize) {
    free_pages(addr, order);
}

/// __free_page - Free a single page
///
/// # Safety
/// `addr` must be a physical address previously returned by `__get_free_page`
/// or `__get_zeroed_page`, and must not have been freed already.
pub fn __free_page(addr: usize) {
    free_page(addr);
}
