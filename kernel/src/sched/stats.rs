//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Per-task scheduler statistics — the runtime gate and the
//! /proc/[pid]/schedstat triple (T7 perf-support slice).
//!
//! The mandate's "perf 支持" asked for the smallest useful per-task
//! counter surface the perf lane's pbench can consume in-guest. That
//! is Linux's `/proc/[pid]/schedstat` (CONFIG_SCHEDSTATS): three
//! numbers — on-cpu time (ns), runqueue wait time (ns), timeslices —
//! that turn a bench's wall time into on-cpu vs waiting per task
//! (P2 ctxsw, P4 fork/exec). `perf_event_open` is deliberately NOT in
//! this slice: the attr/ring/ioctl ABI is a tranche of its own, and a
//! plain file read is what pbench can consume today.
//!
//! The gate mirrors the reference's `/proc/sys/kernel/sched_schedstats`
//! (0/1, default 0 — runtime-toggleable behind a static key since
//! Linux 4.10). Rux's equivalent of the static key is one relaxed
//! atomic load at each schedule edge when off; the clock reads and
//! counter arithmetic run only when on. The accounting edges live in
//! `__schedule` (one `sched_clock` read serves the pick and the put)
//! and in `enqueue_task_locked` (the wait-window open, under the GRQ
//! lock).

// Kernel layer policy (docs/architecture/kernel-layers.md):
// this module must stay Safe Rust.
#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, Ordering};

/// The runtime gate (the sysctl's storage). Release default OFF, like the
/// reference; the debug profile (config::DEBUG_SCHEDSTATS — Kernel.toml
/// enable_debug_schedstats, armed by DEBUG=1) turns the accounting on at
/// boot.
static SCHEDSTATS: AtomicBool = AtomicBool::new(crate::config::DEBUG_SCHEDSTATS);

/// Is per-task scheduler statistics accounting on?
#[inline]
pub fn enabled() -> bool {
    SCHEDSTATS.load(Ordering::Relaxed)
}

/// Turn per-task scheduler statistics on/off (the sysctl write side).
pub fn set_enabled(on: bool) {
    SCHEDSTATS.store(on, Ordering::Release);
}
