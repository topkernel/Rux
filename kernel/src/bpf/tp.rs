//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!

//! eBPF tracepoint attachment — BPF_PROG_TYPE_TRACEPOINT end-to-end
//! (the Phase-1 demo attachment).
//!
//! ctx layout: the event's data blob exactly as the tracefs "format"
//! file declares it — the 8-byte common header (common_type u16,
//! common_flags u8, common_preempt_count u8, common_pid s32) first,
//! then the event fields at their declared offsets. The layout is
//! parsed once per attach (from TraceEvent::fields, the same static
//! text that backs the tracefs format file) and cached in the slot as
//! a Copy cell.
//!
//! Fire path: trace::record() consults TP_ANY (one relaxed load per
//! record — record only runs for armed events, already slow path) and
//! builds the ctx blob into a frame-local buffer, then runs the prog
//! attached to the event id. No allocation (INV-BPF-NOALLOC-1). A
//! per-CPU recursion guard keeps a nested fire (e.g. a future helper
//! that allocates, re-entering kmem:kmalloc from inside the allocator)
//! from recursing; the nested fire is skipped, never re-entered.
//!
//! Attach path: the reference shape is perf_event_open(
//! PERF_TYPE_TRACEPOINT, config = event_id) + ioctl
//! PERF_EVENT_IOC_SET_BPF(prog_fd) + ioctl ENABLE — perf/mod.rs owns
//! that surface and calls into tp_attach/tp_detach here. Coupling note
//! (documented divergence): the v1 fire hook sits in record(), so a
//! prog fires only while its trace event is armed — the perf ENABLE /
//! DISABLE ioctls own that switch. The reference fires independent of
//! the tracefs enable; the perf-side arm/disarm keeps the observable
//! flow identical for the Phase-1 load → attach → enable → counters
//! sequence.

#![forbid(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use alloc::sync::Arc;

use crate::sync::spinlock::Spinlock;

use super::interp;
use super::prog::BpfProg;
use crate::bpf_edges as unsafe_edge;

/// Maximum event id bound — trace/mod.rs keeps ids well below this.
const TRACE_EVENT_MAX: usize = 64;

/// One trace event's attachment slot.
struct TpSlot {
    /// Arc::into_raw of the attached prog (0 = none). Release/Acquire
    /// pairs with attach/detach; fire reads Acquire.
    prog: AtomicUsize,
    /// The parsed ctx layout (Copy; parse-once at attach).
    layout: Spinlock<Option<TpLayout>>,
}

impl TpSlot {
    const fn new() -> Self {
        TpSlot {
            prog: AtomicUsize::new(0),
            layout: Spinlock::new(None),
        }
    }
}

static TP_SLOTS: [TpSlot; TRACE_EVENT_MAX] =
    [const { TpSlot::new() }; TRACE_EVENT_MAX];

/// The fire hook's cheap gate (trace::record loads this relaxed).
pub static TP_ANY: AtomicBool = AtomicBool::new(false);

/// Per-CPU fire recursion guard (INV-BPF-NORECURSE-1: a fire that
/// reaches the allocator through any future path must not re-enter a
/// fire; nested fires are skipped, an accepted undercount).
static IN_FIRE: [AtomicBool; crate::config::MAX_CPUS] =
    [const { AtomicBool::new(false) }; crate::config::MAX_CPUS];

/// One field row of the ctx layout, parsed from the event's fields
/// text.
#[derive(Clone, Copy)]
pub(crate) struct FieldRow {
    /// Byte offset in the ctx blob (declared by the format file).
    pub(crate) off: u16,
    /// Field size in bytes (1..=16; 16-byte comms consume two arg
    /// slots).
    pub(crate) size: u16,
}

/// Parsed ctx layout for one event.
#[derive(Clone, Copy)]
pub(crate) struct TpLayout {
    pub(crate) rows: [FieldRow; crate::trace::TRACE_ARGS],
    pub(crate) n: usize,
    /// Total blob size (common header + fields).
    pub(crate) ctx_size: usize,
}

impl TpLayout {
    /// Parse the tracefs-shape fields text
    /// ("\tfield:<type> <name>;\toffset:N;\tsize:N;\tsigned:S;\n" per
    /// row) into the slot list. Rows consume ceil(size/8) arg slots in
    /// order.
    pub(crate) fn parse(fields: &str) -> TpLayout {
        let mut rows = [FieldRow { off: 0, size: 0 }; crate::trace::TRACE_ARGS];
        let mut n = 0usize;
        let mut slots = 0usize;
        let mut ctx_size = 8usize; // common header
        for line in fields.lines() {
            if n >= crate::trace::TRACE_ARGS || slots >= crate::trace::TRACE_ARGS {
                break;
            }
            if !line.trim_start().starts_with("field:") {
                continue;
            }
            let off = parse_field_num(line, "offset:").unwrap_or(0);
            let size = parse_field_num(line, "size:").unwrap_or(0);
            if size == 0 || size > 16 {
                continue;
            }
            rows[n] = FieldRow {
                off: off as u16,
                size: size as u16,
            };
            ctx_size = ctx_size.max(off + size);
            n += 1;
            slots += (size + 7) / 8;
        }
        TpLayout {
            rows,
            n,
            ctx_size: ctx_size.min(8 + 8 * crate::trace::TRACE_ARGS),
        }
    }
}

/// Pull the decimal number after a `\t<key>` marker in a format row.
fn parse_field_num(line: &str, key: &str) -> Option<usize> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Attach `prog` to the trace event (by id). Replaces any previous
/// attachment on the slot. Returns 0 or the negative errno.
pub fn tp_attach(event_id: u32, prog: Arc<BpfProg>) -> i32 {
    let idx = event_id as usize;
    if idx >= TRACE_EVENT_MAX {
        return -(crate::errno::constants::EINVAL as i32);
    }
    let Some(ev) = crate::trace::EVENTS.iter().find(|e| e.id as u32 == event_id) else {
        return -(crate::errno::constants::EINVAL as i32);
    };
    let layout = TpLayout::parse(ev.fields);
    let slot = &TP_SLOTS[idx];
    // Swap out any previous attachment.
    let old = slot.prog.swap(0, Ordering::AcqRel);
    *slot.layout.lock() = Some(layout);
    slot.prog.store(Arc::into_raw(prog) as usize, Ordering::Release);
    TP_ANY.store(true, Ordering::Relaxed);
    if old != 0 {
        // INV-BPF-SLOTARC-1 (single-owner take, slot cleared).
        drop(unsafe_edge::slot_prog_take(old));
    }
    0
}

/// Detach any prog from the trace event id. Returns true if one was
/// attached (the Arc drops here).
pub fn tp_detach(event_id: u32) -> bool {
    let idx = event_id as usize;
    if idx >= TRACE_EVENT_MAX {
        return false;
    }
    let ptr = TP_SLOTS[idx].prog.swap(0, Ordering::Acquire);
    if ptr == 0 {
        return false;
    }
    // INV-BPF-SLOTARC-1 (single-owner take, slot cleared).
    drop(unsafe_edge::slot_prog_take(ptr));
    let any = TP_SLOTS.iter().any(|s| s.prog.load(Ordering::Relaxed) != 0);
    TP_ANY.store(any, Ordering::Relaxed);
    true
}

/// Is anything attached to this event id?
pub fn tp_attached(event_id: u32) -> bool {
    let idx = event_id as usize;
    idx < TRACE_EVENT_MAX && TP_SLOTS[idx].prog.load(Ordering::Relaxed) != 0
}

/// The trace::record() hook: run the prog attached to this event.
/// Allocation-free; the ctx blob is a frame-local buffer.
pub fn tp_fire(event_id: u32, args: &[u64; crate::trace::TRACE_ARGS], pid: u32) {
    let idx = event_id as usize;
    if idx >= TRACE_EVENT_MAX {
        return;
    }
    let ptr = TP_SLOTS[idx].prog.load(Ordering::Acquire);
    if ptr == 0 {
        return;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= crate::config::MAX_CPUS {
        return;
    }
    // Recursion guard (INV-BPF-NORECURSE-1).
    if IN_FIRE[cpu].swap(true, Ordering::Relaxed) {
        return;
    }

    // INV-BPF-SLOTARC-1 (shared view; the slot's Arc keeps the
    // pointee alive for the whole kernel lifetime in v1).
    let prog: &BpfProg = unsafe_edge::slot_prog_ref(ptr);

    // Build the ctx blob: common header + declared field offsets from
    // the cached layout.
    let mut ctx_buf = [0u8; 8 + 8 * crate::trace::TRACE_ARGS];
    let layout = *TP_SLOTS[idx].layout.lock();
    if let Some(layout) = layout {
        ctx_buf[0..2].copy_from_slice(&(event_id as u16).to_le_bytes());
        ctx_buf[4..8].copy_from_slice(&pid.to_le_bytes());
        let mut slot_arg = 0usize;
        for r in 0..layout.n {
            let row = layout.rows[r];
            let off = row.off as usize;
            let size = row.size as usize;
            let mut done = 0usize;
            while done < size && slot_arg < crate::trace::TRACE_ARGS {
                let b = args[slot_arg].to_le_bytes();
                let take = (size - done).min(8);
                ctx_buf[off + done..off + done + take].copy_from_slice(&b[..take]);
                done += take;
                slot_arg += 1;
            }
        }
        interp::run(prog, &ctx_buf[..layout.ctx_size]);
    }

    IN_FIRE[cpu].store(false, Ordering::Relaxed);
}
