//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! The dynamic-event registry — kprobe_events-created events joined
//! into the EXISTING tracefs framework: same ring (trace::record), same
//! per-event enable/format files, same available_events listing.
//!
//! The static event table (tracepoints!) holds compile-time events;
//! kprobe events are created at runtime, so their TraceEvent structs
//! are built here (leaked — the ring and renderers hold &'static
//! references) and kept in a fixed registry. Event ids come from the
//! kprobe::DYN_ID_BASE range, which can never collide with the static
//! table's sequential ids.
//!
//! INV-KPROBEDYN-1: a registered event is never unregistered while a
//! record with its id can still be rendered (deletion happens only
//! after the probe's byte is restored — no new records can be created);
//! renderers that miss a deleted id render nothing (the id never
//! belongs to another event).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::vec::Vec;
use alloc::string::String;
use core::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

use super::kprobe::{FetchSpec, GROUP, MAX_PROBES};
use super::{TraceEvent, TRACE_ARGS};

static COUNT: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU16 = AtomicU16::new(super::kprobe::DYN_ID_BASE);

static REG_LOCK: crate::sync::spinlock::Spinlock<()> = crate::sync::spinlock::Spinlock::new(());

/// The shared argument renderer for every dynamic event: the record's
/// slots are laid out by the probe spec (s0 = __probe_ip, then the
/// fetch args), so the RENDER dispatches by event id back to the
/// owning probe's spec (kprobe::render_record).
fn dyn_fmt(args: &[u64; TRACE_ARGS]) -> String {
    // The id is not passed through fmt_args — the record-level render
    // path (trace::render_record) special-cases dynamic ids BEFORE
    // calling fmt_args (kprobe::render_record). This closure only
    // serves the format-file path and the rare direct call.
    String::new()
}

/// Create + register a kprobe event (`kprobes/NAME`). Returns the
/// leaked static event, or a negative errno (duplicate name).
pub(crate) fn create_event(
    name: &'static str,
    spec: &'static [FetchSpec],
    retprobe: bool,
) -> Result<&'static TraceEvent, i32> {
    let _g = REG_LOCK.lock();
    if COUNT.load(Ordering::Relaxed) >= MAX_PROBES {
        return Err(crate::errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    }
    if events().iter().any(|e| e.name == name) {
        return Err(crate::errno::Errno::InvalidArgument.as_neg_i32());
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    // The format file's field block: __probe_ip first, then the fetch
    // fields in spec order (the reference's kprobe-event format).
    let mut fields = alloc::format!(
        "\tfield:unsigned long __probe_ip;\toffset:8;\tsize:8;\tsigned:0;\n"
    );
    for f in spec.iter() {
        fields.push_str(&f.ty.field_decl(f.name));
    }
    // r-probe exit records carry $retval (the reference's retval
    // fetcharg field).
    if retprobe {
        fields.push_str(
            "\tfield:unsigned long __probe_retval;\toffset:40;\tsize:8;\tsigned:0;\n",
        );
    }

    let ev: &'static TraceEvent = Box::leak(Box::new(TraceEvent {
        group: GROUP,
        name,
        id,
        print_fmt: leak_print_fmt(spec, retprobe),
        fields: Box::leak(fields.into_boxed_str()),
        enabled: core::sync::atomic::AtomicBool::new(false),
        fmt_args: dyn_fmt,
        filter: super::filter::EventFilter::new(),
    }));

    let slot = (0..MAX_PROBES).find(|s| SLOTS[*s].load(Ordering::Acquire) == 0);
    let Some(slot) = slot else {
        return Err(crate::errno::Errno::NoSpaceLeftOnDevice.as_neg_i32());
    };
    set_slot(slot, Some(ev));
    COUNT.fetch_add(1, Ordering::Release);

    // Publish the tracefs per-event files (enable/id/format) — the
    // events tree dirs were created for kprobes at files::register.
    super::files::create_dynamic_event_files(ev);
    Ok(ev)
}

/// The static slot array needs interior mutability; the registry lock
/// serializes writers, readers scan safely (Option<&'static> — a torn
/// read would render nothing, never crash; INV-KPROBEDYN-1).
static SLOTS: [core::sync::atomic::AtomicUsize; MAX_PROBES] = {
    const Z: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    [Z; MAX_PROBES]
};

fn set_slot(slot: usize, ev: Option<&'static TraceEvent>) {
    let v = match ev {
        Some(e) => e as *const TraceEvent as usize,
        None => 0,
    };
    SLOTS[slot].store(v, Ordering::Release);
}

fn get_slot(slot: usize) -> Option<&'static TraceEvent> {
    super::edges::event_from_ptr(SLOTS[slot].load(Ordering::Acquire))
}

/// The registered dynamic events (snapshot).
pub(crate) fn events() -> Vec<&'static TraceEvent> {
    (0..MAX_PROBES).filter_map(get_slot).collect()
}

/// Delete a dynamic event (its probe was deleted first — no new
/// records can reference it).
pub(crate) fn delete_event(id: u16) {
    let _g = REG_LOCK.lock();
    let slot = (0..MAX_PROBES)
        .find(|s| get_slot(*s).map(|e| e.id == id).unwrap_or(false));
    if let Some(slot) = slot {
        set_slot(slot, None);
        COUNT.fetch_sub(1, Ordering::Release);
        super::files::remove_dynamic_event_files(id);
    }
}

/// The event with `id` (render hot path).
pub(crate) fn event_by_id(id: u16) -> Option<&'static TraceEvent> {
    if id < super::kprobe::DYN_ID_BASE {
        return None;
    }
    (0..MAX_PROBES)
        .filter_map(get_slot)
        .find(|e| e.id == id)
}

/// The print-fmt string (leaked): the reference's kprobe-event print
/// fmt is an arg list — `"(ip) name=0x%lx ..."`.
fn leak_print_fmt(spec: &[FetchSpec], retprobe: bool) -> &'static str {
    let mut s = alloc::format!("\"(__probe_ip) ");
    for f in spec.iter() {
        s.push_str(&alloc::format!("{}=%lx ", f.name));
    }
    if retprobe {
        s.push_str("$retval=%lx");
    }
    s.push('"');
    Box::leak(s.into_boxed_str())
}
