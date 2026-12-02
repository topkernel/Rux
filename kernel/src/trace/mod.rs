//! MIT License
//!
//! Copyright (c) 2026 Fei Wang
//!
//! Tracepoints — the event mechanism behind the standard tracefs.
//!
//! the reference tracing subsystem has two halves: the EVENT side (a
//! `TRACE_EVENT()` definition per event, a per-event `enable` switch
//! and a per-CPU ring buffer) and the FILE side (tracefs, mounted at
//! /sys/kernel/tracing, with `tracing_on`, `trace`, `trace_pipe`,
//! `available_events`, `set_event` and the `events/<group>/<event>/`
//! tree).
//!
//! Rux implements the same two halves:
//!
//! - this module holds the event table, the per-CPU ring buffers and
//!   the trace text renderer;
//! - `trace::files` is the tracefs side (published under
//!   /sys/kernel/debug/tracing, the path the reference host's documentation has
//!   historically used).
//!
//! The trace text format is the reference host's (fs/trace_output.c), captured
//! byte-for-byte from this host's live /sys/kernel/tracing:
//!
//! ```text
//! # tracer: nop
//! #
//! # entries-in-buffer/entries-written: 9777/9777   #P:32
//! #
//! #                                _-----=> irqs-off/BH-disabled
//! #                               / _----=> need-resched
//! #                              | / _---=> hardirq/softirq
//! #                              || / _--=> preempt-depth
//! #                              ||| / _-=> migrate-disable
//! #                              |||| /     delay
//! #           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION
//! #              | |         |   |||||     |         |
//!           <idle>-0       [010] d..2. 125097.209708: sched_switch: prev_comm=swapper/10 ...
//! ```
//!
//! A record line is `%16s-%-7d [%03d] %c%c%c%c%c %5lu.%06lu: %s: %s`
//! (16-wide right-aligned comm, `-`, 7-wide left-aligned pid, `[#CPU]`,
//! the five flag characters, 5.6-digit seconds-since-boot timestamp).
//!
//! An event is recorded only when its own `enable` switch is on AND
//! the global `tracing_on` is on — the same two-level gate the
//! reference host uses. The site pays ONE relaxed load for the event
//! switch (`TraceEvent::armed`); the `tracing_on` check sits inside
//! `record`, after the argument marshalling — the same split as the
//! reference (static key at the tracepoint, ring-buffer reserve under
//! `tracing_on`). Call sites must marshal their arguments only after
//! `armed()` returns true.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// The tracefs files (the filesystem side of the tracing subsystem).
// The subsystem's ONE audited unsafe file (mainline minimal-first
// consolidation, 2026-11-27): module named `edges` per the sibling
// convention; the #[path] keeps the FILE name the gate requires.
#[path = "unsafe.rs"]
pub mod edges;

pub mod files;

/// ACTIVE instrumentation (debug builds only — the `debug-active`
/// feature; compiled OUT of release per the DEBUG-gate discipline):
/// kprobes/kretprobes + the ftrace function/function_graph tracers,
/// both driven through tracefs.
#[cfg(feature = "debug-active")]
pub mod kprobe;

#[cfg(feature = "debug-active")]
pub mod ftrace;

#[cfg(feature = "debug-active")]
mod kprobe_dyn;

// The kprobe module's registry calls (kprobe_dyn is private to the
// trace tree; these are the only names it exposes).
#[cfg(feature = "debug-active")]
pub(crate) use kprobe_dyn::{
    create_event as dyn_create_event,
    delete_event as dyn_delete_event,
    event_by_id as dyn_event_by_id,
    events as dyn_events,
};

/// The ftrace include-glob list (files.rs set_ftrace_filter body).
#[cfg(feature = "debug-active")]
pub fn ftrace_filter_globs_path() -> Vec<String> {
    ftrace::filter_globs()
}

/// The ftrace notrace-glob list (files.rs set_ftrace_notrace body).
#[cfg(feature = "debug-active")]
pub fn ftrace_notrace_globs_path() -> Vec<String> {
    ftrace::notrace_globs()
}

/// Initialize the ACTIVE instrumentation layer (debug builds):
/// publishes the debugfs kprobes/{list,blacklist} files. Called from
/// debug::init() after the tracefs files exist.
#[cfg(feature = "debug-active")]
pub fn active_init() {
    kprobe::register_debugfs();
}

/// The number of argument slots carried by a trace record.
///
/// Ten: `sched_switch` carries two 16-byte comms (two slots each),
/// two pids, two prios and one state — nine in total.
pub const TRACE_ARGS: usize = 10;

/// TASK_COMM_LEN (16, the standard task-comm size).
pub const COMM_LEN: usize = 16;

/// How an event renders its arguments (the "print fmt" of the standard
/// format file).
pub type ArgFormatter = fn(&[u64; TRACE_ARGS]) -> String;

/// One trace event.
pub struct TraceEvent {
    /// The event group (`sched`, `raw_syscalls`, ...).
    pub group: &'static str,
    /// The event name.
    pub name: &'static str,
    /// The event id (a unique per-event number).
    pub id: u16,
    /// The `print fmt` of the event.
    pub print_fmt: &'static str,
    /// The field list, in the standard "format" file shape (each line
    /// tab-prefixed, `field:...;\toffset:N;\tsize:N;\tsigned:N;\n`).
    pub fields: &'static str,
    /// Per-event enable switch.
    pub enabled: AtomicBool,
    /// The argument renderer.
    pub fmt_args: ArgFormatter,
}

// Send/Sync commitments for TraceEvent live in unsafe.rs (the
// subsystem's one audited unsafe file).

impl TraceEvent {
    /// Is this event armed (its own switch)?
    ///
    /// ONE relaxed load — the whole disabled-path cost at a call site
    /// (the lane charter's overhead gate; the same class as the bespoke
    /// retired dfx switch table). The global `tracing_on` master is checked
    /// inside `record`, after the arguments are marshalled — exactly
    /// where the reference checks it (the tracepoint's static key gates
    /// the site; `tracing_on` gates the ring buffer reserve, which
    /// happens after the fast-assign marshalling). Call sites must
    /// marshal their arguments only after `armed()` returns true.
    #[inline]
    pub fn armed(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// The full event name, as the reference host's available_events shows it.
    pub fn full_name(&self) -> String {
        format!("{}:{}", self.group, self.name)
    }

    /// The "format" file content for this event (the common
    /// fields, a blank line, the event's fields, a blank line, the
    /// print fmt — the live file's exact shape).
    pub fn format_file(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("name: {}\n", self.name));
        out.push_str(&format!("ID: {}\n", self.id));
        out.push_str("format:\n");
        // The common fields every trace event carries.
        out.push_str("\tfield:unsigned short common_type;\toffset:0;\tsize:2;\tsigned:0;\n");
        out.push_str("\tfield:unsigned char common_flags;\toffset:2;\tsize:1;\tsigned:0;\n");
        out.push_str("\tfield:unsigned char common_preempt_count;\toffset:3;\tsize:1;\tsigned:0;\n");
        out.push_str("\tfield:int common_pid;\toffset:4;\tsize:4;\tsigned:1;\n");
        out.push('\n');
        // The event's own fields.
        out.push_str(self.fields);
        out.push('\n');
        out.push_str(&format!("print fmt: {}\n", self.print_fmt));
        out
    }
}

// ============================================================================
// One declaration site per event — the tracepoint! table
// ============================================================================
//
// Every event is declared ONCE, in the `tracepoints!` invocation below:
// its names, its id, the verbatim "print fmt" and field list, the typed
// call signature and the renderer. From that one declaration the macro
// derives the three artifacts a hand-written site used to carry:
//
// 1. the `static` table row (group/name/id/print_fmt/fields/enabled);
// 2. the record-call function `trace_<name>(field, field, ...) -> bool`
//    that packs the typed arguments into the argument slots and records
//    — the `armed()` check is inside, so a call site pays nothing but
//    the argument evaluation when the event is off;
// 3. the renderer `<name>_fmt` used by the text output and the format
//    file.
//
// This is the §4 derive pattern of docs/architecture/rust-design-headroom.md
// (one declaration derives every artifact, so the format and the data can
// no longer drift apart — the table row, the call signature and the file
// shapes are all one edit).

/// How a typed call argument packs into the argument slots.
pub trait PackArg {
    /// How many slots this argument occupies.
    const SLOTS: usize;
    /// Pack into `slots` starting at `*at`, advancing `at`.
    fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize);
}

macro_rules! pack_impl_scalar {
    ($($t:ty),*) => {$(
        impl PackArg for $t {
            const SLOTS: usize = 1;
            #[inline]
            fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize) {
                if *at < TRACE_ARGS {
                    slots[*at] = *self as u64;
                    *at += 1;
                }
            }
        }
    )*};
}

pack_impl_scalar!(u64, i64, u32, i32, u16, i16, u8, i8, usize, isize, bool);

/// A 16-byte comm occupies two slots (little-endian words — the mirror
/// of `comm_from_words`).
impl PackArg for &[u8; COMM_LEN] {
    const SLOTS: usize = 2;
    #[inline]
    fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize) {
        let words = comm_to_words(self);
        for w in words {
            if *at < TRACE_ARGS {
                slots[*at] = w;
                *at += 1;
            }
        }
    }
}

/// A 32-byte short byte sample (a census line head, a tag content
/// sample) occupies four slots as little-endian words — the same
/// word-packing discipline the 16-byte comms take (obs-hygiene: the
/// hilogcensus/spinwatch tracepoint migration needed a fixed sample
/// size between a comm and a dynamic blob; a blob cannot share a
/// record with scalars because its SLOTS reservation is the whole
/// argument array).
impl PackArg for &[u8; 32] {
    const SLOTS: usize = 4;
    #[inline]
    fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize) {
        let mut w = [0u64; 4];
        for (i, word) in w.iter_mut().enumerate() {
            let mut chunk = [0u8; 8];
            chunk.copy_from_slice(&self[i * 8..(i + 1) * 8]);
            *word = u64::from_le_bytes(chunk);
        }
        for word in w {
            if *at < TRACE_ARGS {
                slots[*at] = word;
                *at += 1;
            }
        }
    }
}

/// A short ASCII tag (the rwbs column: "R", "W", ...) packs into one
/// slot as up to 8 little-endian bytes.
impl PackArg for &str {
    const SLOTS: usize = 1;
    #[inline]
    fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize) {
        let mut chunk = [0u8; 8];
        let n = self.len().min(8);
        chunk[..n].copy_from_slice(&self.as_bytes()[..n]);
        if *at < TRACE_ARGS {
            slots[*at] = u64::from_le_bytes(chunk);
            *at += 1;
        }
    }
}

/// A dynamic byte blob (the reference's `__dynamic_array`): packs into
/// every remaining slot as little-endian words, up to `TRACE_ARGS * 8`
/// bytes (80). A longer blob is TRUNCATED — the fixed-size record
/// cannot carry more (a noted capacity divergence from the reference's
/// variable-length records; the format file still describes the
/// dynamic array).
impl PackArg for &[u8] {
    const SLOTS: usize = TRACE_ARGS;
    #[inline]
    fn pack(&self, slots: &mut [u64; TRACE_ARGS], at: &mut usize) {
        for i in *at..TRACE_ARGS {
            let off = (i - *at) * 8;
            if off >= self.len() {
                break;
            }
            let end = (off + 8).min(self.len());
            let mut chunk = [0u8; 8];
            chunk[..end - off].copy_from_slice(&self[off..end]);
            slots[i] = u64::from_le_bytes(chunk);
        }
        *at = TRACE_ARGS;
    }
}

/// Declare the trace event table. One item per event:
///
/// ```text
/// EVENT_STATIC / name_fmt / trace_name : "group", "name", id,
///     print:  "<verbatim print fmt>",
///     fields: "<verbatim field lines>",
///     call    (field: ty, ...),
///     render |args: &[u64; TRACE_ARGS]| { <expr using `args`> } ;
/// ```
///
/// `EVENT_STATIC / name_fmt / trace_name` are the three derived names
/// (the table row, the renderer, the call function) — written out
/// because macro_rules cannot concatenate identifiers; every other
/// artifact is derived. The event table `EVENTS` is emitted from the
/// same list, in declaration order.
macro_rules! tracepoints {
    // Munch one event; emit its three artifacts; accumulate the static.
    // (The @-marked arms must precede the catch-all entry arm below —
    // macro_rules tries arms in order and the entry arm matches any
    // token sequence, including an @tbl form.)
    (
        @tbl [$($acc:ident)*]
        $(#[$doc:meta])*
        $ev:ident / $fmt:ident / $call:ident : $group:literal, $name:literal, $id:literal,
        print: $print:literal,
        fields: $fields:literal,
        call ($($pn:ident : $pt:ty),* $(,)?),
        render $render:expr
        ; $($rest:tt)*
    ) => {
        $(#[$doc])*
        pub static $ev: TraceEvent = TraceEvent {
            group: $group,
            name: $name,
            id: $id,
            print_fmt: $print,
            fields: $fields,
            enabled: AtomicBool::new(false),
            fmt_args: $fmt,
        };

        #[allow(unused_variables)]
        fn $fmt(args: &[u64; TRACE_ARGS]) -> String {
            // `render |args| ...`: the renderer is a closure written at
            // the declaration site, so `args` binds there (macro_rules
            // hygiene would otherwise hide the parameter from it).
            ($render)(args)
        }

        /// Record this event; the typed arguments are packed into the
        /// argument slots. The `armed()` check is FIRST, so a call site
        /// pays nothing but its argument evaluation when the event is
        /// off — the same contract the hand-written sites have.
        #[inline]
        pub fn $call($($pn: $pt),*) -> bool {
            const _: () = assert!(0 $(+ <$pt as PackArg>::SLOTS)* <= TRACE_ARGS);
            if !$ev.armed() {
                return false;
            }
            let mut slots = [0u64; TRACE_ARGS];
            let mut at = 0usize;
            $($pn.pack(&mut slots, &mut at);)*
            record(&$ev, slots)
        }

        tracepoints!(@tbl [$($acc)* $ev] $($rest)*);
    };

    // Base case: every event declared — emit the table.
    (@tbl [$($acc:ident)+]) => {
        /// Every event, in declaration (id) order.
        pub static EVENTS: &[&TraceEvent] = &[$(&$acc),*];
    };

    // Entry (last on purpose — it matches any token sequence): start
    // the table walk with an empty accumulator.
    ($($item:tt)*) => {
        tracepoints!(@tbl [] $($item)*);
    };
}

tracepoints! {
    /// raw_syscalls:sys_enter — every syscall entry, with the raw
    /// (native) number and the six register arguments. the reference
    /// host's events/raw_syscalls/sys_enter, format captured from the
    /// live file.
    EVENT_SYS_ENTER / sys_enter_fmt / trace_sys_enter : "raw_syscalls", "sys_enter", 1,
    print: "\"NR %ld (%lx, %lx, %lx, %lx, %lx, %lx)\", REC->id, REC->args[0], REC->args[1], REC->args[2], REC->args[3], REC->args[4], REC->args[5]",
    fields: "\tfield:long id;\toffset:8;\tsize:8;\tsigned:1;\n\
             \tfield:unsigned long args[6];\toffset:16;\tsize:48;\tsigned:0;\n",
    call (id: i64, arg0: u64, arg1: u64, arg2: u64, arg3: u64, arg4: u64, arg5: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "NR {} ({:x}, {:x}, {:x}, {:x}, {:x}, {:x})",
            args[0] as i64, args[1], args[2], args[3], args[4], args[5], args[6]
        )
    };

    /// raw_syscalls:sys_exit — every syscall return, with the raw number
    /// and the return value. the reference host's
    /// events/raw_syscalls/sys_exit.
    EVENT_SYS_EXIT / sys_exit_fmt / trace_sys_exit : "raw_syscalls", "sys_exit", 2,
    print: "\"NR %ld = %ld\", REC->id, REC->ret",
    fields: "\tfield:long id;\toffset:8;\tsize:8;\tsigned:1;\n\
             \tfield:long ret;\toffset:16;\tsize:8;\tsigned:1;\n",
    call (id: i64, ret: i64),
    render |args: &[u64; TRACE_ARGS]| { format!("NR {} = {}", args[0] as i64, args[1] as i64) };

    /// rux:tmpfsop — tmpfs per-operation timing (the lat_fs tmpfs 10x
    /// campaign). kind: 0=create 1=write_at 2=close 3=unlink. ns = the
    /// operation's wall time in nanoseconds (read_time ticks x 100).
    /// Armed only by trace_event=tmpfsop; zero cost otherwise.
    EVENT_TMPOP / tmpop_fmt / trace_tmpop : "rux", "tmpfsop", 100,
    print: "\"kind=%ld ino=%lu bytes=%lu ns=%lu\", REC->kind, REC->ino, REC->bytes, REC->ns",
    fields: "\tfield:long kind;\toffset:8;\tsize:8;\tsigned:1;\n\
             \tfield:unsigned long ino;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long bytes;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long ns;\toffset:32;\tsize:8;\tsigned:0;\n",
    call (kind: i64, ino: u64, bytes: u64, ns: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "kind={} ino={} bytes={} ns={}",
            args[0] as i64, args[1], args[2], args[3]
        )
    };

    /// rux:openpath — open(2) path-stage timing (the lat_fs open(O_CREAT)
    /// campaign: 67-145us per open convicted, stages unresolved). stage:
    /// 0=resolve (user path copy + join), 1=lookup (path_walk done),
    /// 2=create (fs create callback done), 3=install (fd installed).
    /// ns = cumulative since open entry. Armed only via
    /// trace_event=openpath; zero cost otherwise.
    EVENT_OPENPATH / openpath_fmt / trace_openpath : "rux", "openpath", 101,
    print: "\"stage=%ld creat=%lu ns=%lu\", REC->stage, REC->creat, REC->ns",
    fields: "\tfield:long stage;\toffset:8;\tsize:8;\tsigned:1;\n\
             \tfield:unsigned long creat;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long ns;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (stage: i64, creat: u64, ns: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "stage={} creat={} ns={}",
            args[0] as i64, args[1], args[2]
        )
    };

    /// sched:sched_switch — a context switch. the reference host's
    /// events/sched/sched_switch; the print fmt is the live file's blob
    /// verbatim (the __print_flags expression for prev_state).
    EVENT_SCHED_SWITCH / sched_switch_fmt / trace_sched_switch : "sched", "sched_switch", 3,
    print: "\"prev_comm=%s prev_pid=%d prev_prio=%d prev_state=%s%s ==> next_comm=%s next_pid=%d next_prio=%d\", REC->prev_comm, REC->prev_pid, REC->prev_prio, (REC->prev_state & ((((0x00000000 | 0x00000001 | 0x00000002 | 0x00000004 | 0x00000008 | 0x00000010 | 0x00000020 | 0x00000040) + 1) << 1) - 1)) ? __print_flags(REC->prev_state & ((((0x00000000 | 0x00000001 | 0x00000002 | 0x00000004 | 0x00000008 | 0x00000010 | 0x00000020 | 0x00000040) + 1) << 1) - 1), \"|\", { 0x00000001, \"S\" }, { 0x00000002, \"D\" }, { 0x00000004, \"T\" }, { 0x00000008, \"t\" }, { 0x00000010, \"X\" }, { 0x00000020, \"Z\" }, { 0x00000040, \"P\" }, { 0x00000080, \"I\" }) : \"R\", REC->prev_state & (((0x00000000 | 0x00000001 | 0x00000002 | 0x00000004 | 0x00000008 | 0x00000010 | 0x00000020 | 0x00000040) + 1) << 1) ? \"+\" : \"\", REC->next_comm, REC->next_pid, REC->next_prio",
    fields: "\tfield:char prev_comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t prev_pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prev_prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:long prev_state;\toffset:32;\tsize:8;\tsigned:1;\n\
             \tfield:char next_comm[16];\toffset:40;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t next_pid;\toffset:56;\tsize:4;\tsigned:1;\n\
             \tfield:int next_prio;\toffset:60;\tsize:4;\tsigned:1;\n",
    call (prev_comm: &[u8; COMM_LEN], prev_pid: u32, prev_prio: i32, prev_state: u64,
          next_comm: &[u8; COMM_LEN], next_pid: u32, next_prio: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = |bytes: &[u8; COMM_LEN]| -> String {
            let end = bytes.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
            String::from_utf8_lossy(&bytes[..end]).into_owned()
        };

        let pc = comm_from_words(args[0], args[1]);
        let nc = comm_from_words(args[5], args[6]);
        format!(
            "prev_comm={} prev_pid={} prev_prio={} prev_state={} ==> next_comm={} next_pid={} next_prio={}",
            comm(&pc),
            args[2] as u32,
            args[3] as i32,
            task_state_str(args[4]),
            comm(&nc),
            args[7] as u32,
            args[8] as i32,
        )
    };

    /// sched:sched_waking — a task is about to be woken (emitted before the
    /// enqueue attempt). The reference host's events/sched/sched_waking;
    /// the fields and print fmt are the live file's, identical to
    /// sched_wakeup's.
    EVENT_SCHED_WAKING / sched_waking_fmt / trace_sched_waking : "sched", "sched_waking", 4,
    print: "\"comm=%s pid=%d prio=%d target_cpu=%03d\", REC->comm, REC->pid, REC->prio, REC->target_cpu",
    fields: "\tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:int target_cpu;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32, target_cpu: i32),
    render |args: &[u64; TRACE_ARGS]| { fmt_sched_wakeup(args) };

    /// sched:sched_wakeup — a task left the wait queue and was enqueued
    /// (recorded after the enqueue succeeded). The reference host's
    /// events/sched/sched_wakeup.
    EVENT_SCHED_WAKEUP / sched_wakeup_fmt / trace_sched_wakeup : "sched", "sched_wakeup", 5,
    print: "\"comm=%s pid=%d prio=%d target_cpu=%03d\", REC->comm, REC->pid, REC->prio, REC->target_cpu",
    fields: "\tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:int target_cpu;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32, target_cpu: i32),
    render |args: &[u64; TRACE_ARGS]| { fmt_sched_wakeup(args) };

    /// sched:sched_wakeup_new — the FIRST enqueue of a freshly built task
    /// (the fork path's enqueue). The reference host's
    /// events/sched/sched_wakeup_new; fields identical to sched_wakeup's.
    EVENT_SCHED_WAKEUP_NEW / sched_wakeup_new_fmt / trace_sched_wakeup_new : "sched", "sched_wakeup_new", 6,
    print: "\"comm=%s pid=%d prio=%d target_cpu=%03d\", REC->comm, REC->pid, REC->prio, REC->target_cpu",
    fields: "\tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:int target_cpu;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32, target_cpu: i32),
    render |args: &[u64; TRACE_ARGS]| { fmt_sched_wakeup(args) };

    /// sched:sched_process_fork — a child task was built. The reference
    /// host's events/sched/sched_process_fork; the __data_loc char[]
    /// fields are the live file's (a dynamic string carries its blob
    /// offset in the field word; Rux records the comms inline instead and
    /// renders them the same way).
    EVENT_SCHED_PROCESS_FORK / sched_process_fork_fmt / trace_sched_process_fork : "sched", "sched_process_fork", 7,
    print: "\"comm=%s pid=%d child_comm=%s child_pid=%d\", __get_str(parent_comm), REC->parent_pid, __get_str(child_comm), REC->child_pid",
    fields: "\tfield:__data_loc char[] parent_comm;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t parent_pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:__data_loc char[] child_comm;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t child_pid;\toffset:20;\tsize:4;\tsigned:1;\n",
    call (parent_comm: &[u8; COMM_LEN], parent_pid: u32, child_comm: &[u8; COMM_LEN], child_pid: u32),
    render |args: &[u64; TRACE_ARGS]| { fmt_sched_process_fork(args) };

    /// sched:sched_process_exit — a task entered do_exit. The reference
    /// host's events/sched/sched_process_exit.
    EVENT_SCHED_PROCESS_EXIT / sched_process_exit_fmt / trace_sched_process_exit : "sched", "sched_process_exit", 8,
    print: "\"comm=%s pid=%d prio=%d group_dead=%s\", REC->comm, REC->pid, REC->prio, REC->group_dead ? \"true\" : \"false\"",
    fields: "\tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:bool group_dead;\toffset:32;\tsize:1;\tsigned:0;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32, group_dead: bool),
    render |args: &[u64; TRACE_ARGS]| { fmt_sched_process_exit(args) };

    /// exceptions:page_fault_user — a page fault taken from user mode. The
    /// reference host does not carry the exceptions group (it is the
    /// architecture fault-trace family); the field set and print fmt are
    /// the generic definition's (address/ip/error_code, %ps symbolic
    /// rendering). On riscv64 the error_code carries the access-type bits
    /// (read=0x1 write=0x2 exec=0x4) rather than the x86 error-word, and
    /// ip is the faulting epc.
    EVENT_PAGE_FAULT_USER / page_fault_user_fmt / trace_page_fault_user : "exceptions", "page_fault_user", 9,
    print: "\"address=%ps ip=%ps error_code=0x%lx\", (void *)REC->address, (void *)REC->ip, REC->error_code",
    fields: "\tfield:unsigned long address;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long ip;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long error_code;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (address: u64, ip: u64, error_code: u64),
    render |args: &[u64; TRACE_ARGS]| { fmt_page_fault(args) };

    /// exceptions:page_fault_kernel — a page fault taken from kernel mode
    /// (a vmalloc-style fault or a kernel bug). Same shape as
    /// page_fault_user's.
    EVENT_PAGE_FAULT_KERNEL / page_fault_kernel_fmt / trace_page_fault_kernel : "exceptions", "page_fault_kernel", 10,
    print: "\"address=%ps ip=%ps error_code=0x%lx\", (void *)REC->address, (void *)REC->ip, REC->error_code",
    fields: "\tfield:unsigned long address;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long ip;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long error_code;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (address: u64, ip: u64, error_code: u64),
    render |args: &[u64; TRACE_ARGS]| { fmt_page_fault(args) };

    /// block:block_rq_issue — a block request was handed to the device.
    /// The reference host's events/block/block_rq_issue; the field set
    /// and print fmt are the live file's verbatim. Rux merges no
    /// requests: every buffer-head transfer IS one request. `cmd` is the
    /// SCSI command bytes the reference attaches — virtio-blk carries
    /// none, so the dynamic string is empty and renders as `()`. Rux has
    /// no ioprio; the field reports 0, which the reference's
    /// __print_symbolic renders as the `none` class. `rwbs` carries the
    /// transfer direction only (R read / W write / F flush) — the
    /// reference's sync/meta bits have no counterpart here.
    EVENT_BLOCK_RQ_ISSUE / block_rq_issue_fmt / trace_block_rq_issue : "block", "block_rq_issue", 12,
    print: "\"%d,%d %s %u (%s) %llu + %u %s,%u,%u [%s]\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->rwbs, REC->bytes, __get_str(cmd), (unsigned long long)REC->sector, REC->nr_sector, __print_symbolic((((REC->ioprio) >> 13) & (8 - 1)), { IOPRIO_CLASS_NONE, \"none\" }, { IOPRIO_CLASS_RT, \"rt\" }, { IOPRIO_CLASS_BE, \"be\" }, { IOPRIO_CLASS_IDLE, \"idle\" }, { IOPRIO_CLASS_INVALID, \"invalid\"}), (((REC->ioprio) >> 3) & ((1 << 10) - 1)), ((REC->ioprio) & ((1 << 3) - 1)), REC->comm",
    fields: "\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:sector_t sector;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int nr_sector;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int bytes;\toffset:28;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned short ioprio;\toffset:32;\tsize:2;\tsigned:0;\n\
             \tfield:char rwbs[10];\toffset:34;\tsize:10;\tsigned:0;\n\
             \tfield:char comm[16];\toffset:44;\tsize:16;\tsigned:0;\n\
             \tfield:__data_loc char[] cmd;\toffset:60;\tsize:4;\tsigned:0;\n",
    call (dev: u32, sector: u64, nr_sector: u32, bytes: u32, ioprio: u16,
          rwbs: &str, comm: &[u8; COMM_LEN]),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[6], args[7]);
        let cend = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "{},{} {} {} () {} + {} {},{},{} [{}]",
            (args[0] >> 20) as u32,
            (args[0] & 0xfffff) as u32,
            ascii_from_word(args[5]),
            args[3] as u32,
            args[1],
            args[2] as u32,
            ioprio_class(args[4] as u16),
            (args[4] >> 3) & 0x3ff,
            args[4] & 7,
            String::from_utf8_lossy(&comm[..cend]),
        )
    };

    /// block:block_rq_complete — a block request finished at the device.
    /// The reference host's events/block/block_rq_complete; field set and
    /// print fmt verbatim from the live file. The complete fires from
    /// the completion path (softirq for the async reads), so the
    /// TASK-PID column shows the delivering context, not the issuer —
    /// the reference behaves the same way.
    EVENT_BLOCK_RQ_COMPLETE / block_rq_complete_fmt / trace_block_rq_complete : "block", "block_rq_complete", 13,
    print: "\"%d,%d %s (%s) %llu + %u %s,%u,%u [%d]\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->rwbs, __get_str(cmd), (unsigned long long)REC->sector, REC->nr_sector, __print_symbolic((((REC->ioprio) >> 13) & (8 - 1)), { IOPRIO_CLASS_NONE, \"none\" }, { IOPRIO_CLASS_RT, \"rt\" }, { IOPRIO_CLASS_BE, \"be\" }, { IOPRIO_CLASS_IDLE, \"idle\" }, { IOPRIO_CLASS_INVALID, \"invalid\"}), (((REC->ioprio) >> 3) & ((1 << 10) - 1)), ((REC->ioprio) & ((1 << 3) - 1)), REC->error",
    fields: "\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:sector_t sector;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int nr_sector;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:int error;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned short ioprio;\toffset:32;\tsize:2;\tsigned:0;\n\
             \tfield:char rwbs[10];\toffset:34;\tsize:10;\tsigned:0;\n\
             \tfield:__data_loc char[] cmd;\toffset:44;\tsize:4;\tsigned:0;\n",
    call (dev: u32, sector: u64, nr_sector: u32, error: i32, ioprio: u16, rwbs: &str),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "{},{} {} () {} + {} {},{},{} {}",
            (args[0] >> 20) as u32,
            (args[0] & 0xfffff) as u32,
            ascii_from_word(args[5]),
            args[1],
            args[2] as u32,
            ioprio_class(args[4] as u16),
            (args[4] >> 3) & 0x3ff,
            args[4] & 7,
            args[3] as i32,
        )
    };

    /// binder:binder_transaction — a transaction was queued to its
    /// target. The reference kernel's drivers/android binder trace
    /// definitions (this host's tracefs has no binder group — the
    /// binder family is not compiled in here — so the field set and
    /// print fmt are the reference definitions' verbatim). `to_thread`
    /// is 0 at this point (the reference records the same: the
    /// receiving thread is only chosen at delivery).
    EVENT_BINDER_TRANSACTION / binder_transaction_fmt / trace_binder_transaction : "binder", "binder_transaction", 14,
    print: "\"transaction=%d dest_node=%d dest_proc=%d dest_thread=%d reply=%d flags=0x%x code=0x%x\", __entry->debug_id, __entry->target_node, __entry->to_proc, __entry->to_thread, __entry->reply, __entry->flags, __entry->code",
    fields: "\tfield:int debug_id;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int target_node;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int to_proc;\toffset:16;\tsize:4;\tsigned:1;\n\
             \tfield:int to_thread;\toffset:20;\tsize:4;\tsigned:1;\n\
             \tfield:int reply;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned int code;\toffset:28;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int flags;\toffset:32;\tsize:4;\tsigned:0;\n",
    call (debug_id: u64, target_node: u64, to_proc: u32, to_thread: u32,
          reply: bool, code: u32, flags: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "transaction={} dest_node={} dest_proc={} dest_thread={} reply={} flags={:#x} code={:#x}",
            args[0], args[1], args[2], args[3], args[4], args[6], args[5]
        )
    };

    /// binder:binder_transaction_received — a transaction was handed to
    /// its receiving thread (the BR_TRANSACTION/BR_REPLY read-out). Same
    /// provenance as binder_transaction.
    EVENT_BINDER_TRANSACTION_RECEIVED / binder_transaction_received_fmt / trace_binder_transaction_received : "binder", "binder_transaction_received", 15,
    print: "\"transaction=%d\", __entry->debug_id",
    fields: "\tfield:int debug_id;\toffset:8;\tsize:4;\tsigned:1;\n",
    call (debug_id: u64),
    render |args: &[u64; TRACE_ARGS]| { format!("transaction={}", args[0]) };

    /// binder:binder_transaction_alloc_buf — the target's mmap buffer was
    /// carved for a transaction. The reference's binder_buffer class
    /// (shared by the alloc/release family): debug id, data size,
    /// offsets size, extra (scatter-gather) size.
    EVENT_BINDER_TRANSACTION_ALLOC_BUF / binder_transaction_alloc_buf_fmt / trace_binder_transaction_alloc_buf : "binder", "binder_transaction_alloc_buf", 16,
    print: "\"transaction=%d data_size=%zd offsets_size=%zd extra_buffers_size=%zd\", __entry->debug_id, __entry->data_size, __entry->offsets_size, __entry->extra_buffers_size",
    fields: "\tfield:int debug_id;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:size_t data_size;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:size_t offsets_size;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:size_t extra_buffers_size;\toffset:32;\tsize:8;\tsigned:0;\n",
    call (debug_id: u64, data_size: u64, offsets_size: u64, extra_buffers_size: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "transaction={} data_size={} offsets_size={} extra_buffers_size={}",
            args[0], args[1], args[2], args[3]
        )
    };

    /// binder:binder_transaction_buffer_release — a delivered buffer was
    /// released (the receiver's BC_FREE_BUFFER, or the teardown paths
    /// that free through the same chokepoint). Same field set as
    /// alloc_buf's.
    EVENT_BINDER_TRANSACTION_BUFFER_RELEASE / binder_transaction_buffer_release_fmt / trace_binder_transaction_buffer_release : "binder", "binder_transaction_buffer_release", 17,
    print: "\"transaction=%d data_size=%zd offsets_size=%zd extra_buffers_size=%zd\", __entry->debug_id, __entry->data_size, __entry->offsets_size, __entry->extra_buffers_size",
    fields: "\tfield:int debug_id;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:size_t data_size;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:size_t offsets_size;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:size_t extra_buffers_size;\toffset:32;\tsize:8;\tsigned:0;\n",
    call (debug_id: u64, data_size: u64, offsets_size: u64, extra_buffers_size: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "transaction={} data_size={} offsets_size={} extra_buffers_size={}",
            args[0], args[1], args[2], args[3]
        )
    };

    /// sched:sched_process_free — the LAST reference to a task dropped
    /// and its slot is about to be freed (the reference's
    /// delayed_put_task_struct → free_task, recorded at the final put).
    /// Closes the fork→exit→free lifecycle: a task that exits but never
    /// frees is the leak-hunt signature. Same template as
    /// sched_process_exit (the reference's sched_process_template).
    EVENT_SCHED_PROCESS_FREE / sched_process_free_fmt / trace_sched_process_free : "sched", "sched_process_free", 18,
    print: "\"comm=%s pid=%d prio=%d\", __get_str(comm), REC->pid, REC->prio",
    fields: "\tfield:__data_loc char[] comm;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:16;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[0], args[1]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "comm={} pid={} prio={}",
            String::from_utf8_lossy(&comm[..end]),
            args[2] as u32,
            args[3] as i32,
        )
    };

    /// sched:sched_process_wait — a task entered do_wait. The reference
    /// records the WAITER's comm/prio with the REQUESTED pid (the
    /// wait4/waitid pid argument, -1 for any child), at do_wait entry.
    EVENT_SCHED_PROCESS_WAIT / sched_process_wait_fmt / trace_sched_process_wait : "sched", "sched_process_wait", 19,
    print: "\"comm=%s pid=%d prio=%d\", __get_str(comm), REC->pid, REC->prio",
    fields: "\tfield:__data_loc char[] comm;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:16;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: i32, prio: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[0], args[1]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "comm={} pid={} prio={}",
            String::from_utf8_lossy(&comm[..end]),
            args[2] as i32,
            args[3] as i32,
        )
    };

    /// binder:binder_wait_for_work — a binder reader thread is about to
    /// park waiting for work. The reference's drivers/android/binder.c
    /// binder_thread_read records it just before the blocking wait with
    /// the three availability words (this host has no binder tracefs
    /// group; the definition is binder_trace.h's, 5.15). The wedge
    /// forensics pair: a wait_for_work with no matching work arrival
    /// afterwards names the parked thread that never woke.
    EVENT_BINDER_WAIT_FOR_WORK / binder_wait_for_work_fmt / trace_binder_wait_for_work : "binder", "binder_wait_for_work", 20,
    print: "\"proc_work=%d transaction_stack=%d thread_todo=%d\", REC->proc_work, REC->transaction_stack, REC->thread_todo",
    fields: "\tfield:bool proc_work;\toffset:8;\tsize:1;\tsigned:0;\n\
             \tfield:bool transaction_stack;\toffset:9;\tsize:1;\tsigned:0;\n\
             \tfield:bool thread_todo;\toffset:10;\tsize:1;\tsigned:0;\n",
    call (proc_work: bool, transaction_stack: bool, thread_todo: bool),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "proc_work={} transaction_stack={} thread_todo={}",
            args[0], args[1], args[2]
        )
    };

    /// signal:signal_generate — a signal was sent to a task, with the
    /// disposition outcome. The reference fires it once per __send_signal
    /// with result: 0 delivered, 1 ignored, 2 already pending (standard
    /// signals coalesce), 3 overflow-info, 4 overflow-fail (EAGAIN,
    /// RLIMIT_SIGPENDING), 5 lose-info. group: 1 = thread-group-directed
    /// (kill/SIGCHLD family), 0 = directed at the one thread
    /// (tkill/force_sig/SIGPIPE/timer). The kill-storm forensics event:
    /// every OOM SIGKILL and teardown kill lands here with both ends
    /// named.
    EVENT_SIGNAL_GENERATE / signal_generate_fmt / trace_signal_generate : "signal", "signal_generate", 21,
    print: "\"sig=%d errno=%d code=%d comm=%s pid=%d grp=%d res=%d\", REC->sig, REC->errno, REC->code, REC->comm, REC->pid, REC->group, REC->result",
    fields: "\tfield:int sig;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int errno;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int code;\toffset:16;\tsize:4;\tsigned:1;\n\
             \tfield:char comm[16];\toffset:20;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:36;\tsize:4;\tsigned:1;\n\
             \tfield:int group;\toffset:40;\tsize:4;\tsigned:1;\n\
             \tfield:int result;\toffset:44;\tsize:4;\tsigned:1;\n",
    call (sig: i32, errno: i32, code: i32, comm: &[u8; COMM_LEN], pid: u32, group: i32, result: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[3], args[4]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "sig={} errno={} code={} comm={} pid={} grp={} res={}",
            args[0] as i32,
            args[1] as i32,
            args[2] as i32,
            String::from_utf8_lossy(&comm[..end]),
            args[5] as u32,
            args[6] as i32,
            args[7] as i32,
        )
    };

    /// oom:mark_victim — the OOM killer committed to a victim. The
    /// reference's mm/oom_kill.c records it when the kill decision is
    /// final. Field honesty: Rux's mm keeps ONE resident-page counter
    /// (fault-in inc / unmap dec, anon + file together); it lands in
    /// anon_rss (the dominant class for victims). file_rss, shmem_rss
    /// and pgtables have no per-mm counterpart and report 0 — the split
    /// is not tracked per-mm yet. The print keeps the reference's
    /// literal `file-rss:` colon quirk verbatim.
    EVENT_MARK_VICTIM / mark_victim_fmt / trace_mark_victim : "oom", "mark_victim", 22,
    print: "\"pid=%d comm=%s total-vm=%lukB anon-rss=%lukB file-rss:%lukB shmem-rss=%lukB uid=%u pgtables=%lukB oom_score_adj=%hd\", REC->pid, __get_str(comm), REC->total_vm, REC->anon_rss, REC->file_rss, REC->shmem_rss, REC->uid, REC->pgtables, REC->oom_score_adj",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:__data_loc char[] comm;\toffset:12;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned long total_vm;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long anon_rss;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long file_rss;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long shmem_rss;\toffset:40;\tsize:8;\tsigned:0;\n\
             \tfield:uid_t uid;\toffset:48;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned long pgtables;\toffset:56;\tsize:8;\tsigned:0;\n\
             \tfield:short oom_score_adj;\toffset:64;\tsize:2;\tsigned:1;\n",
    call (pid: u32, comm: &[u8; COMM_LEN], total_vm: u64, anon_rss: u64, file_rss: u64,
          shmem_rss: u64, uid: u32, pgtables: u64, oom_score_adj: i16),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[1], args[2]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "pid={} comm={} total-vm={}kB anon-rss={}kB file-rss:{}kB shmem-rss={}kB uid={} pgtables={}kB oom_score_adj={}",
            args[0] as u32,
            String::from_utf8_lossy(&comm[..end]),
            args[3],
            args[4],
            args[5],
            args[6],
            args[7] as u32,
            args[8],
            args[9] as i16,
        )
    };

    /// irq:irq_handler_entry — immediately before an IRQ action handler
    /// runs. The reference host's events/irq/irq_handler_entry
    /// (kernel/irq/handle.c records it around action->handler). The
    /// name is the action's name (`__data_loc char[]` in the reference;
    /// Rux stores the 16-byte name inline, the same approach the sched
    /// comms take).
    EVENT_IRQ_HANDLER_ENTRY / irq_handler_entry_fmt / trace_irq_handler_entry : "irq", "irq_handler_entry", 23,
    print: "\"irq=%d name=%s\", REC->irq, __get_str(name)",
    fields: "\tfield:int irq;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:__data_loc char[] name;\toffset:12;\tsize:4;\tsigned:0;\n",
    call (irq: i32, name: &[u8; COMM_LEN]),
    render |args: &[u64; TRACE_ARGS]| {
        let name = comm_from_words(args[1], args[2]);
        let end = name.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!("irq={} name={}", args[0] as i32, String::from_utf8_lossy(&name[..end]))
    };

    /// irq:irq_handler_exit — immediately after the action handler
    /// returns, with its result. The reference host's
    /// events/irq/irq_handler_exit; `ret` is the handler's return value
    /// (nonzero means handled — __printk's `%s` picks "handled" vs
    /// "unhandled").
    EVENT_IRQ_HANDLER_EXIT / irq_handler_exit_fmt / trace_irq_handler_exit : "irq", "irq_handler_exit", 24,
    print: "\"irq=%d ret=%s\", REC->irq, REC->ret ? \"handled\" : \"unhandled\"",
    fields: "\tfield:int irq;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int ret;\toffset:12;\tsize:4;\tsigned:1;\n",
    call (irq: i32, ret: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "irq={} ret={}",
            args[0] as i32,
            if args[1] != 0 { "handled" } else { "unhandled" }
        )
    };

    /// sched:sched_migrate_task — a task's CPU stamp moves to another
    /// CPU. The reference host's events/sched/sched_migrate_task
    /// (kernel/sched/core.c records it in set_task_cpu, before the
    /// stamp changes). Rux's placement points: the wake-time steer and
    /// the home-resync correction — the sites where an EXISTING task's
    /// stamp is moved (first stamps take the reference's untraced
    /// __set_task_cpu path).
    EVENT_SCHED_MIGRATE_TASK / sched_migrate_task_fmt / trace_sched_migrate_task : "sched", "sched_migrate_task", 25,
    print: "\"comm=%s pid=%d prio=%d orig_cpu=%d dest_cpu=%d\", REC->comm, REC->pid, REC->prio, REC->orig_cpu, REC->dest_cpu",
    fields: "\tfield:char comm[16];\toffset:8;\tsize:16;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:int prio;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:int orig_cpu;\toffset:32;\tsize:4;\tsigned:1;\n\
             \tfield:int dest_cpu;\toffset:36;\tsize:4;\tsigned:1;\n",
    call (comm: &[u8; COMM_LEN], pid: u32, prio: i32, orig_cpu: i32, dest_cpu: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[0], args[1]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "comm={} pid={} prio={} orig_cpu={} dest_cpu={}",
            String::from_utf8_lossy(&comm[..end]),
            args[2] as u32,
            args[3] as i32,
            args[4] as i32,
            args[5] as i32,
        )
    };

    /// printk:console — a printk record was formatted into the store.
    /// The reference host's events/printk/console (kernel/printk/printk.c
    /// fires it in printk_sprint, with the KERN prefix and the trailing
    /// newline stripped). The dynamic message is carried in the
    /// argument slots — up to 80 bytes; longer messages are truncated
    /// (the fixed-size record's capacity limit).
    EVENT_CONSOLE / console_fmt / trace_console : "printk", "console", 26,
    print: "\"%s\", __get_str(msg)",
    fields: "\tfield:__data_loc char[] msg;\toffset:8;\tsize:4;\tsigned:0;\n",
    call (msg: &[u8]),
    render |args: &[u64; TRACE_ARGS]| {
        let mut bytes = [0u8; TRACE_ARGS * 8];
        for (i, word) in args.iter().enumerate() {
            bytes[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    /// kmem:kmalloc — one kernel heap allocation, with the ORIGIN
    /// (call_site, `%pS`-symbolized) the heap-leak hunts want: every
    /// Box/Vec/String build flows through the one GlobalAlloc
    /// chokepoint, so this single event names the allocating function.
    /// The reference host's events/kmem/kmalloc, field list and print
    /// fmt verbatim (the `accounted` column is DERIVED from
    /// __GFP_ACCOUNT there — no field row — and the same derivation
    /// runs here). Field honesty: Rux's allocator takes no gfp mask;
    /// the sites pass GFP_KERNEL (the analog of a plain kernel
    /// allocation), so gfp_flags renders "GFP_KERNEL" and accounted
    /// renders false — the reference's rendering of that mask. node is
    /// NUMA_NO_NODE (-1): Rux has no NUMA policy.
    EVENT_KMALLOC / kmalloc_fmt / trace_kmalloc : "kmem", "kmalloc", 27,
    print: "\"call_site=%pS ptr=%p bytes_req=%zu bytes_alloc=%zu gfp_flags=%s node=%d accounted=%s\", (void *)REC->call_site, REC->ptr, REC->bytes_req, REC->bytes_alloc, (REC->gfp_flags) ? __print_flags(REC->gfp_flags, \"|\", {( unsigned long)(((((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)) | (( gfp_t)((((1UL))) << (18))) | (( gfp_t)((((1UL))) << (19))) | (( gfp_t)((((1UL))) << (13)))) & ~(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))) | (( gfp_t)((((1UL))) << (10)))), \"GFP_TRANSHUGE\"}, {( unsigned long)((((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)) | (( gfp_t)((((1UL))) << (18))) | (( gfp_t)((((1UL))) << (19))) | (( gfp_t)((((1UL))) << (13)))) & ~(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))), \"GFP_TRANSHUGE_LIGHT\"}, {( unsigned long)((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)), \"GFP_HIGHUSER_MOVABLE\"}, {( unsigned long)(((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))), \"GFP_HIGHUSER\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))), \"GFP_USER\"}, {( unsigned long)(((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7)))) | (( gfp_t)((((1UL))) << (22)))), \"GFP_KERNEL_ACCOUNT\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7)))), \"GFP_KERNEL\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6)))), \"GFP_NOFS\"}, {( unsigned long)((( gfp_t)((((1UL))) << (5)))|(( gfp_t)((((1UL))) << (11)))), \"GFP_ATOMIC\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))), \"GFP_NOIO\"}, {( unsigned long)((( gfp_t)((((1UL))) << (11))) | (( gfp_t)((((1UL))) << (13)))), \"GFP_NOWAIT\"}, {( unsigned long)(( gfp_t)((((1UL))) << (0))), \"GFP_DMA\"}, {( unsigned long)(( gfp_t)((((1UL))) << (2))), \"GFP_DMA32\"}, {( unsigned long)(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))), \"__GFP_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (0))), \"__GFP_DMA\"}, {( unsigned long)(( gfp_t)((((1UL))) << (1))), \"__GFP_HIGHMEM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (2))), \"__GFP_DMA32\"}, {( unsigned long)(( gfp_t)((((1UL))) << (3))), \"__GFP_MOVABLE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (4))), \"__GFP_RECLAIMABLE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (5))), \"__GFP_HIGH\"}, {( unsigned long)(( gfp_t)((((1UL))) << (6))), \"__GFP_IO\"}, {( unsigned long)(( gfp_t)((((1UL))) << (7))), \"__GFP_FS\"}, {( unsigned long)(( gfp_t)((((1UL))) << (8))), \"__GFP_ZERO\"}, {( unsigned long)(( gfp_t)((((1UL))) << (10))), \"__GFP_DIRECT_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (11))), \"__GFP_KSWAPD_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (12))), \"__GFP_WRITE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (13))), \"__GFP_NOWARN\"}, {( unsigned long)(( gfp_t)((((1UL))) << (14))), \"__GFP_RETRY_MAYFAIL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (15))), \"__GFP_NOFAIL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (16))), \"__GFP_NORETRY\"}, {( unsigned long)(( gfp_t)((((1UL))) << (17))), \"__GFP_MEMALLOC\"}, {( unsigned long)(( gfp_t)((((1UL))) << (18))), \"__GFP_COMP\"}, {( unsigned long)(( gfp_t)((((1UL))) << (19))), \"__GFP_NOMEMALLOC\"}, {( unsigned long)(( gfp_t)((((1UL))) << (20))), \"__GFP_HARDWALL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (21))), \"__GFP_THISNODE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (22))), \"__GFP_ACCOUNT\"}, {( unsigned long)(( gfp_t)((((1UL))) << (23))), \"__GFP_ZEROTAGS\"}, {( unsigned long)(( gfp_t)((((1UL))) << (24))), \"__GFP_NO_OBJ_EXT\"}, { 0, ((void *)0) } ) : \"none\", REC->node, (1 && (REC->gfp_flags & ( unsigned long)(( gfp_t)((((1UL))) << (22))))) ? \"true\" : \"false\"",
    fields: "\tfield:unsigned long call_site;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:const void *ptr;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:size_t bytes_req;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:size_t bytes_alloc;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long gfp_flags;\toffset:40;\tsize:8;\tsigned:0;\n\
             \tfield:int node;\toffset:48;\tsize:4;\tsigned:1;\n",
    call (call_site: u64, ptr: u64, bytes_req: u64, bytes_alloc: u64,
          gfp_flags: u64, node: i32, accounted: bool),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "call_site={} ptr={:#x} bytes_req={} bytes_alloc={} gfp_flags={} node={} accounted={}",
            ps_render(args[0]),
            args[1],
            args[2],
            args[3],
            gfp_flags_text(args[4]),
            args[5] as i32,
            if args[6] != 0 { "true" } else { "false" },
        )
    };

    /// kmem:kfree — one kernel heap free, same origin discipline. The
    /// reference host's events/kmem/kfree, field list and print fmt
    /// verbatim: call_site and ptr, nothing else.
    EVENT_KFREE / kfree_fmt / trace_kfree : "kmem", "kfree", 28,
    print: "\"call_site=%pS ptr=%p\", (void *)REC->call_site, REC->ptr",
    fields: "\tfield:unsigned long call_site;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:const void *ptr;\toffset:16;\tsize:8;\tsigned:0;\n",
    call (call_site: u64, ptr: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!("call_site={} ptr={:#x}", ps_render(args[0]), args[1])
    };

    /// kmem:mm_page_alloc — one buddy allocation of 2^order pages, the
    /// reference's page-allocator return record (mm/page_alloc.c fires
    /// it at the __alloc_pages return, page NULL on failure). The
    /// reference host's events/kmem/mm_page_alloc; field rows from
    /// TP_STRUCT__entry, print fmt from TP_printk with the same
    /// substitutions the live format files show (fields become REC->,
    /// show_gfp_flags expands to the __print_flags blob). Divergences
    /// (noted, none silent): the `page=` column renders Rux's real
    /// struct-page address, not a %p-hashed value (no kptr restriction
    /// inside Rux's own trace); gfp_flags carries the REFERENCE mask
    /// the Rux GfpFlags translate to (Rux's GfpFlags are a private
    /// namespace — GFP_KERNEL=0x01 there — so the site maps them onto
    /// the reference values the print fmt's flag table names), and
    /// migratetype derives from __GFP_MOVABLE exactly the reference's
    /// gfp_migratetype() way (no RECLAIMABLE bit exists in Rux).
    EVENT_MM_PAGE_ALLOC / mm_page_alloc_fmt / trace_mm_page_alloc : "kmem", "mm_page_alloc", 29,
    print: "\"page=%p pfn=0x%lx order=%d migratetype=%d gfp_flags=%s\", REC->pfn != -1UL ? pfn_to_page(REC->pfn) : NULL, REC->pfn != -1UL ? REC->pfn : 0, REC->order, REC->migratetype, (REC->gfp_flags) ? __print_flags(REC->gfp_flags, \"|\", {( unsigned long)(((((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)) | (( gfp_t)((((1UL))) << (18))) | (( gfp_t)((((1UL))) << (19))) | (( gfp_t)((((1UL))) << (13)))) & ~(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))) | (( gfp_t)((((1UL))) << (10)))), \"GFP_TRANSHUGE\"}, {( unsigned long)((((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)) | (( gfp_t)((((1UL))) << (18))) | (( gfp_t)((((1UL))) << (19))) | (( gfp_t)((((1UL))) << (13)))) & ~(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))), \"GFP_TRANSHUGE_LIGHT\"}, {( unsigned long)((((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))) | (( gfp_t)((((1UL))) << (3))) | (( gfp_t)0)), \"GFP_HIGHUSER_MOVABLE\"}, {( unsigned long)(((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))) | (( gfp_t)((((1UL))) << (1)))), \"GFP_HIGHUSER\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7))) | (( gfp_t)((((1UL))) << (20)))), \"GFP_USER\"}, {( unsigned long)(((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7)))) | (( gfp_t)((((1UL))) << (22)))), \"GFP_KERNEL_ACCOUNT\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6))) | (( gfp_t)((((1UL))) << (7)))), \"GFP_KERNEL\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))) | (( gfp_t)((((1UL))) << (6)))), \"GFP_NOFS\"}, {( unsigned long)((( gfp_t)((((1UL))) << (5)))|(( gfp_t)((((1UL))) << (11)))), \"GFP_ATOMIC\"}, {( unsigned long)((( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11))))), \"GFP_NOIO\"}, {( unsigned long)((( gfp_t)((((1UL))) << (11))) | (( gfp_t)((((1UL))) << (13)))), \"GFP_NOWAIT\"}, {( unsigned long)(( gfp_t)((((1UL))) << (0))), \"GFP_DMA\"}, {( unsigned long)(( gfp_t)((((1UL))) << (2))), \"GFP_DMA32\"}, {( unsigned long)(( gfp_t)(((((1UL))) << (10))|((((1UL))) << (11)))), \"__GFP_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (0))), \"__GFP_DMA\"}, {( unsigned long)(( gfp_t)((((1UL))) << (1))), \"__GFP_HIGHMEM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (2))), \"__GFP_DMA32\"}, {( unsigned long)(( gfp_t)((((1UL))) << (3))), \"__GFP_MOVABLE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (4))), \"__GFP_RECLAIMABLE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (5))), \"__GFP_HIGH\"}, {( unsigned long)(( gfp_t)((((1UL))) << (6))), \"__GFP_IO\"}, {( unsigned long)(( gfp_t)((((1UL))) << (7))), \"__GFP_FS\"}, {( unsigned long)(( gfp_t)((((1UL))) << (8))), \"__GFP_ZERO\"}, {( unsigned long)(( gfp_t)((((1UL))) << (10))), \"__GFP_DIRECT_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (11))), \"__GFP_KSWAPD_RECLAIM\"}, {( unsigned long)(( gfp_t)((((1UL))) << (12))), \"__GFP_WRITE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (13))), \"__GFP_NOWARN\"}, {( unsigned long)(( gfp_t)((((1UL))) << (14))), \"__GFP_RETRY_MAYFAIL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (15))), \"__GFP_NOFAIL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (16))), \"__GFP_NORETRY\"}, {( unsigned long)(( gfp_t)((((1UL))) << (17))), \"__GFP_MEMALLOC\"}, {( unsigned long)(( gfp_t)((((1UL))) << (18))), \"__GFP_COMP\"}, {( unsigned long)(( gfp_t)((((1UL))) << (19))), \"__GFP_NOMEMALLOC\"}, {( unsigned long)(( gfp_t)((((1UL))) << (20))), \"__GFP_HARDWALL\"}, {( unsigned long)(( gfp_t)((((1UL))) << (21))), \"__GFP_THISNODE\"}, {( unsigned long)(( gfp_t)((((1UL))) << (22))), \"__GFP_ACCOUNT\"}, {( unsigned long)(( gfp_t)((((1UL))) << (23))), \"__GFP_ZEROTAGS\"}, {( unsigned long)(( gfp_t)((((1UL))) << (24))), \"__GFP_NO_OBJ_EXT\"}, { 0, ((void *)0) } ) : \"none\"",
    fields: "\tfield:unsigned long pfn;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int order;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:gfp_t gfp_flags;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:int migratetype;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (pfn: u64, order: u32, gfp_flags: u64, migratetype: i32),
    render |args: &[u64; TRACE_ARGS]| {
        let pfn = args[0];
        let page = if pfn != u64::MAX {
            crate::mm::page_desc::pfn_to_page(pfn as usize) as u64
        } else {
            0
        };
        format!(
            "page={:#x} pfn={:#x} order={} migratetype={} gfp_flags={}",
            page,
            if pfn != u64::MAX { pfn } else { 0 },
            args[1] as u32,
            args[3] as i32,
            gfp_flags_text(args[2]),
        )
    };

    /// kmem:mm_page_free — pages returning to the allocator, fired at
    /// the free_pages() entry (the reference's __free_pages_ok record).
    /// The reference host's events/kmem/mm_page_free. Divergence: Rux
    /// fires it for EVERY order at its single free funnel; the
    /// reference's order-0 PCP frees carry mm_page_free_batched instead
    /// (an event this table does not carry — mm_page_free is the
    /// ledger's named pair).
    EVENT_MM_PAGE_FREE / mm_page_free_fmt / trace_mm_page_free : "kmem", "mm_page_free", 30,
    print: "\"page=%p pfn=0x%lx order=%d\", pfn_to_page(REC->pfn), REC->pfn, REC->order",
    fields: "\tfield:unsigned long pfn;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int order;\toffset:16;\tsize:4;\tsigned:0;\n",
    call (pfn: u64, order: u32),
    render |args: &[u64; TRACE_ARGS]| {
        let page = crate::mm::page_desc::pfn_to_page(args[0] as usize) as u64;
        format!("page={:#x} pfn={:#x} order={}", page, args[0], args[1] as u32)
    };

    /// vmscan:mm_vmscan_lru_shrink_inactive — one record per
    /// shrink_inactive_list() call on the anonymous LRU (the SP-7 swap
    /// skip-reason hunt's tracefs vehicle). Field set and print fmt
    /// follow the reference's events/vmscan/mm_vmscan_lru_shrink_inactive
    /// with two divergences, both noted: the trailing `flags` field is
    /// omitted (TRACE_ARGS capacity; Rux has no reclaim-state flags
    /// bitmap), and only the ANON arm fires it (the file arm's
    /// shrink_reclaim carries no batch accounting yet).
    EVENT_MM_VMSCAN_LRU_SHRINK_INACTIVE / mm_vmscan_lru_shrink_inactive_fmt
        / trace_mm_vmscan_lru_shrink_inactive : "vmscan", "mm_vmscan_lru_shrink_inactive", 31,
    print: "\"nid=%d nr_scanned=%ld nr_reclaimed=%ld nr_dirty=%ld nr_writeback=%ld nr_congested=%ld nr_immediate=%ld nr_ref_keep=%ld nr_unmap_fail=%ld priority=%d\", REC->nid, REC->nr_scanned, REC->nr_reclaimed, REC->nr_dirty, REC->nr_writeback, REC->nr_congested, REC->nr_immediate, REC->nr_ref_keep, REC->nr_unmap_fail, REC->priority",
    fields: "\tfield:int nid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:long nr_scanned;\toffset:16;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_reclaimed;\toffset:24;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_dirty;\toffset:32;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_writeback;\toffset:40;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_congested;\toffset:48;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_immediate;\toffset:56;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_ref_keep;\toffset:64;\tsize:8;\tsigned:1;\n\
             \tfield:long nr_unmap_fail;\toffset:72;\tsize:8;\tsigned:1;\n\
             \tfield:int priority;\toffset:80;\tsize:4;\tsigned:1;\n",
    call (nid: i32, nr_scanned: i64, nr_reclaimed: i64, nr_dirty: i64, nr_writeback: i64,
          nr_congested: i64, nr_immediate: i64, nr_ref_keep: i64, nr_unmap_fail: i64,
          priority: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "nid={} nr_scanned={} nr_reclaimed={} nr_dirty={} nr_writeback={} nr_congested={} nr_immediate={} nr_ref_keep={} nr_unmap_fail={} priority={}",
            args[0] as i32, args[1] as i64, args[2] as i64, args[3] as i64,
            args[4] as i64, args[5] as i64, args[6] as i64, args[7] as i64,
            args[8] as i64, args[9] as i32
        )
    };

    /// net:udp_deliver — one record per datagram entering the UDP
    /// delivery scan (udp_rcv), with the OUTCOME: the protocol slot the
    /// datagram was queued to (-1 = no matching socket, -2 = receive
    /// budget exhausted — dropped), the addressing that drove the match,
    /// and the queue length after. The r13 lat_udp strand hunt's hop 1:
    /// the last visible kernel evidence on stranding boots was the
    /// delivery of the echo to the parked ping child's socket; this
    /// event makes every delivery visible without a print budget.
    EVENT_NET_UDP_DELIVER / net_udp_deliver_fmt / trace_net_udp_deliver :
        "net", "udp_deliver", 32,
    print: "\"fd=%d dport=%u sport=%u qlen=%u\", REC->fd, REC->dport, REC->sport, REC->qlen",
    fields: "\tfield:int fd;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned short dport;\toffset:12;\tsize:2;\tsigned:0;\n\
             \tfield:unsigned short sport;\toffset:14;\tsize:2;\tsigned:0;\n\
             \tfield:unsigned int qlen;\toffset:16;\tsize:4;\tsigned:0;\n",
    call (fd: i32, dport: u16, sport: u16, qlen: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "fd={} dport={} sport={} qlen={}",
            args[0] as i32, args[1] as u16, args[2] as u16, args[3] as u32
        )
    };

    /// net:udp_wake — one record per VFS socket woken by a UDP delivery
    /// (wake_udp_socket → wake_udp_matches): the protocol slot, how many
    /// VFS sockets matched it, whether the socket's wait queue had
    /// sleepers (the lock-free waiters counter — 0 means the wake call
    /// returned on the empty fast path without touching a queue), and
    /// how many tasks wake_up_all reports as actually woken. The r13
    /// hunt's hop 2: distinguishes "wake never addressed" (matched=0 /
    /// sleepers=0) from "wake addressed but accomplished nothing"
    /// (sleepers>0, woken=0 — the silently dropped class).
    EVENT_NET_UDP_WAKE / net_udp_wake_fmt / trace_net_udp_wake :
        "net", "udp_wake", 33,
    print: "\"fd=%d matched=%u sleepers=%u woken=%u\", REC->fd, REC->matched, REC->sleepers, REC->woken",
    fields: "\tfield:int fd;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned int matched;\toffset:12;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int sleepers;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int woken;\toffset:20;\tsize:4;\tsigned:0;\n",
    call (fd: i32, matched: u32, sleepers: u32, woken: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "fd={} matched={} sleepers={} woken={}",
            args[0] as i32, args[1] as u32, args[2] as u32, args[3] as u32
        )
    };

    /// net:lo_xmit — one record per loopback transmit: payload length,
    /// backlog depth after the push (or at the drop), the return code
    /// (0 queued, -105 ENOBUFS backlog full), the skb data pointer, and
    /// the UDP checksum AS BUILT (0 when the frame is too short to be
    /// eth+ip+udp — the r13 hunt reads it back at any later drop site:
    /// a changed value convicts an in-flight byte rewrite between the
    /// backlog push and the drain). The r13 hunt's hop 0: the echo's
    /// entire wire journey is the loopback backlog → NetRx softirq →
    /// udp_rcv chain; a datagram dropped at the backlog cap produces no
    /// other event anywhere.
    EVENT_NET_LO_XMIT / net_lo_xmit_fmt / trace_net_lo_xmit :
        "net", "lo_xmit", 34,
    print: "\"len=%u backlog=%u rc=%d skb=%pL ucsum=%#x\", REC->len, REC->backlog, REC->rc, REC->skb, REC->ucsum",
    fields: "\tfield:unsigned int len;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int backlog;\toffset:12;\tsize:4;\tsigned:0;\n\
             \tfield:int rc;\toffset:16;\tsize:4;\tsigned:1;\n\
             \tfield:void *skb;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned short ucsum;\toffset:32;\tsize:2;\tsigned:0;\n",
    call (len: u32, backlog: u32, rc: i32, skb: u64, ucsum: u16),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "len={} backlog={} rc={} skb={:#x} ucsum={:#x}",
            args[0] as u32, args[1] as u32, args[2] as i32, args[3], args[4] as u16
        )
    };

    /// net:sock_wait — the blocking-socket wait engine's rounds
    /// (socket_wait_round): pid, the protocol slot waited on, the wait
    /// kind (0 recv, 1 send, 2 accept, 3 connect), the stage (0 = the
    /// condition re-check AFTER prepare_to_wait, with its ready result;
    /// 1 = return from schedule()), and for stage 0 the re-check verdict
    /// (1 = condition met, slept never happened). The r13 hunt's parker
    /// side: on a strand boot the victim's LAST record must be
    /// stage=0 ready=0 — parked with the wait entry published — and
    /// every later udp_wake for its slot with sleepers=0 woken=0
    /// convicts the queue side; sleepers>0 woken=0 convicts the wake
    /// drop; sleepers>0 woken=1 with no stage=1 record convicts the
    /// enqueue-but-never-picked leg.
    EVENT_NET_SOCK_WAIT / net_sock_wait_fmt / trace_net_sock_wait :
        "net", "sock_wait", 35,
    print: "\"pid=%d fd=%d kind=%u stage=%u ready=%u\", REC->pid, REC->fd, REC->kind, REC->stage, REC->ready",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int fd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned char kind;\toffset:16;\tsize:1;\tsigned:0;\n\
             \tfield:unsigned char stage;\toffset:17;\tsize:1;\tsigned:0;\n\
             \tfield:unsigned char ready;\toffset:18;\tsize:1;\tsigned:0;\n",
    call (pid: i32, fd: i32, kind: u8, stage: u8, ready: u8),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} fd={} kind={} stage={} ready={}",
            args[0] as i32, args[1] as i32, args[2] as u8, args[3] as u8, args[4] as u8
        )
    };

    /// timer:itimer_arm — every ITIMER_REAL arm/disarm (setitimer(2) /
    /// alarm(2) both land here): pid, the absolute jiffies deadline (0 =
    /// disarm), the re-arm interval, and whether the kernel timer wheel
    /// actually accepted the entry (arm_ok=0 is the pool-exhausted
    /// silent failure — a watchdog that will never fire). The r13 hunt's
    /// second channel: the lat_udp ping child's alarm(15) SIGALRM
    /// watchdog never fired on stranding boots; this event separates
    /// "never armed" / "armed but the wheel lost it" (no SIGALRM in
    /// signal:signal_generate despite arm_ok=1 and the deadline passing)
    /// from "fired but the wake was lost".
    EVENT_TIMER_ITIMER_ARM / timer_itimer_arm_fmt / trace_timer_itimer_arm :
        "timer", "itimer_arm", 36,
    print: "\"pid=%d expires=%llu interval=%llu arm_ok=%u\", REC->pid, REC->expires, REC->interval, REC->arm_ok",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long long expires;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long interval;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int arm_ok;\toffset:32;\tsize:4;\tsigned:0;\n",
    call (pid: i32, expires: u64, interval: u64, arm_ok: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} expires={} interval={} arm_ok={}",
            args[0] as i32, args[1], args[2], args[3] as u32
        )
    };

    /// net:pkt_drop — the SILENT early-return drops of the loopback
    /// delivery chain (the r13 hunt). layer 1 = ip_rcv (version/ihl/
    /// hdr_len/checksum/tot_len classes), layer 2 = udp_rcv (header
    /// parse, UDP checksum — stated vs computed values name a
    /// build-side checksum bug vs an in-flight rewrite).
    EVENT_NET_PKT_DROP / net_pkt_drop_fmt / trace_net_pkt_drop :
        "net", "pkt_drop", 37,
    print: "\"skb=%pL layer=%u reason=%u ucsum=%#x computed=%#x\", REC->skb, REC->layer, REC->reason, REC->ucsum, REC->computed",
    fields: "\tfield:void *skb;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned char layer;\toffset:16;\tsize:1;\tsigned:0;\n\
             \tfield:unsigned char reason;\toffset:17;\tsize:1;\tsigned:0;\n\
             \tfield:unsigned short ucsum;\toffset:18;\tsize:2;\tsigned:0;\n\
             \tfield:unsigned short computed;\toffset:20;\tsize:2;\tsigned:0;\n",
    call (skb: u64, layer: u8, reason: u8, ucsum: u16, computed: u16),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "skb={:#x} layer={} reason={} ucsum={:#x} computed={:#x}",
            args[0], args[1] as u8, args[2] as u8, args[3] as u16, args[4] as u16
        )
    };

    /// ext4:ext4_sync_file_enter — an fsync/fdatasync entered the ext4
    /// durability path. The reference kernel's include/trace/events/
    /// ext4.h TRACE_EVENT(ext4_sync_file_enter); field rows and print fmt
    /// verbatim (MAJOR/MINOR expanded as the live format file shows).
    /// Divergences (noted, none silent): `parent` reports 0 — Rux's
    /// ext4_sync_file works from the inode with no dentry parent at
    /// hand (the round-1 block_rq_issue ioprio precedent: keep the
    /// reference field, report the honest constant); `datasync`
    /// distinguishes fdatasync(1) from fsync(0) at the single VFS entry
    /// (Rux's sync core is shared — the reference threads the same flag
    /// into ext4_sync_file).
    EVENT_EXT4_SYNC_FILE_ENTER / ext4_sync_file_enter_fmt / trace_ext4_sync_file_enter :
        "ext4", "ext4_sync_file_enter", 38,
    print: "\"dev %d,%d ino %llu parent %llu datasync %d \", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->parent, REC->datasync",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:u64 parent;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:dev_t dev;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:int datasync;\toffset:28;\tsize:4;\tsigned:1;\n",
    call (dev: u32, ino: u64, parent: u64, datasync: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} parent {} datasync {} ",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[2], args[3] as i32
        )
    };

    /// ext4:ext4_sync_file_exit — the durability point returned. The
    /// reference's TRACE_EVENT(ext4_sync_file_exit), verbatim; `ret` is
    /// 0 or the negative errno, same as the reference.
    EVENT_EXT4_SYNC_FILE_EXIT / ext4_sync_file_exit_fmt / trace_ext4_sync_file_exit :
        "ext4", "ext4_sync_file_exit", 39,
    print: "\"dev %d,%d ino %llu ret %d\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->ret",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:dev_t dev;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:int ret;\toffset:20;\tsize:4;\tsigned:1;\n",
    call (dev: u32, ino: u64, ret: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} ret {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[2] as i32
        )
    };

    /// ext4:ext4_ext_map_blocks_enter — a logical-block lookup entered
    /// the extent-mapping funnel. The reference's DEFINE_EVENT(
    /// ext4__map_blocks_enter, ext4_ext_map_blocks_enter); field rows and
    /// print fmt verbatim, show_map_flags expanded to the __print_flags
    /// blob the live format file carries (TRACE_DEFINE_ENUM resolves the
    /// EXT4_GET_BLOCKS_* values). Divergences (noted): Rux's funnel maps
    /// ONE block per call, so len is always 1 (the reference carries the
    /// requested span); Rux passes no EXT4_GET_BLOCKS_* flags, so flags
    /// is 0 and renders empty.
    EVENT_EXT4_EXT_MAP_BLOCKS_ENTER / ext4_ext_map_blocks_enter_fmt
        / trace_ext4_ext_map_blocks_enter : "ext4", "ext4_ext_map_blocks_enter", 40,
    print: "\"dev %d,%d ino %llu lblk %u len %u flags %s\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->lblk, REC->len, __print_flags(REC->flags, \"|\", { 0x1, \"CREATE\" }, { 0x2, \"UNWRIT\" }, { 0x4, \"DELALLOC\" }, { 0x8, \"SPLIT_NOMERGE\" }, { 0x10, \"CONVERT\" }, { 0x20, \"METADATA_NOFAIL\" }, { 0x40, \"NO_NORMALIZE\" }, { 0x100, \"CONVERT_UNWRITTEN\" }, { 0x200, \"ZERO\" }, { 0x400, \"IO_SUBMIT\" }, { 0x40000000, \"EX_NOCACHE\" })",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:dev_t dev;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:ext4_lblk_t lblk;\toffset:20;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int len;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int flags;\toffset:28;\tsize:4;\tsigned:0;\n",
    call (dev: u32, ino: u64, lblk: u32, len: u32, flags: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} lblk {} len {} flags {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[2] as u32,
            args[3] as u32, map_flags_text(args[4])
        )
    };

    /// ext4:ext4_ext_map_blocks_exit — the extent-mapping funnel's
    /// verdict: pblk/len/mflags as resolved, ret as the reference's
    /// ext4_map_blocks return (1 = one block mapped, 0 = hole with
    /// nothing mapped, negative = errno). The reference's DEFINE_EVENT(
    /// ext4__map_blocks_exit, ext4_ext_map_blocks_exit) verbatim, both
    /// flag show-macros expanded. Divergences (noted): unwritten
    /// (fallocate-preallocated) extents carry M|U with the real pblk —
    /// the reference maps them the same way; a hole reports pblk 0 len
    /// 0 mflags empty (the reader zero-fills), exactly the reference's
    /// miss shape. The exthunt hunt's EXT-HUNT-READHOLE class is this
    /// event's pblk=0 arm.
    EVENT_EXT4_EXT_MAP_BLOCKS_EXIT / ext4_ext_map_blocks_exit_fmt
        / trace_ext4_ext_map_blocks_exit : "ext4", "ext4_ext_map_blocks_exit", 41,
    print: "\"dev %d,%d ino %llu flags %s lblk %u pblk %llu len %u mflags %s ret %d\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, __print_flags(REC->flags, \"|\", { 0x1, \"CREATE\" }, { 0x2, \"UNWRIT\" }, { 0x4, \"DELALLOC\" }, { 0x8, \"SPLIT_NOMERGE\" }, { 0x10, \"CONVERT\" }, { 0x20, \"METADATA_NOFAIL\" }, { 0x40, \"NO_NORMALIZE\" }, { 0x100, \"CONVERT_UNWRITTEN\" }, { 0x200, \"ZERO\" }, { 0x400, \"IO_SUBMIT\" }, { 0x40000000, \"EX_NOCACHE\" }), REC->lblk, REC->pblk, REC->len, __print_flags(REC->mflags, \"\", { 0x20, \"N\" }, { 0x10, \"M\" }, { 0x800, \"U\" }, { 0x200, \"B\" }), REC->ret",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:ext4_fsblk_t pblk;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:dev_t dev;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int flags;\toffset:28;\tsize:4;\tsigned:0;\n\
             \tfield:ext4_lblk_t lblk;\toffset:32;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int len;\toffset:36;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int mflags;\toffset:40;\tsize:4;\tsigned:0;\n\
             \tfield:int ret;\toffset:44;\tsize:4;\tsigned:1;\n",
    call (dev: u32, ino: u64, pblk: u64, lblk: u32, len: u32, mflags: u32, flags: u32, ret: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} flags {} lblk {} pblk {} len {} mflags {} ret {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], map_flags_text(args[6]),
            args[3] as u32, args[2], args[4] as u32, mflags_text(args[5]), args[7] as i32
        )
    };

    /// ext4:ext4_da_write_begin — a delayed-allocation buffered write
    /// began. The reference's DEFINE_EVENT(ext4__write_begin,
    /// ext4_da_write_begin); field rows and print fmt verbatim (the
    /// class is shared with ext4_write_begin — identical shapes). Rux's
    /// buffered write path IS delayed allocation (bytes land in dirty
    /// page-cache frames; block allocation + journaling defer to the
    /// writeback points), so the da_ names are the honest ones.
    EVENT_EXT4_DA_WRITE_BEGIN / ext4_da_write_begin_fmt / trace_ext4_da_write_begin :
        "ext4", "ext4_da_write_begin", 42,
    print: "\"dev %d,%d ino %llu pos %lld len %u\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->pos, REC->len",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:loff_t pos;\toffset:16;\tsize:8;\tsigned:1;\n\
             \tfield:dev_t dev;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int len;\toffset:28;\tsize:4;\tsigned:0;\n",
    call (dev: u32, ino: u64, pos: i64, len: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} pos {} len {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[2] as i64, args[3] as u32
        )
    };

    /// ext4:ext4_da_write_end — the delayed-allocation write returned.
    /// The reference's DEFINE_EVENT(ext4__write_end, ext4_da_write_end)
    /// verbatim. Divergence (noted): the reference fires write_end from
    /// the page-copy function with the bytes copied; Rux fires it at the
    /// buffered-write return with copied = the successful byte count,
    /// and does NOT fire it for a failed write (nothing was copied) —
    /// the failure stays visible as a write_begin with no matching
    /// write_end.
    EVENT_EXT4_DA_WRITE_END / ext4_da_write_end_fmt / trace_ext4_da_write_end :
        "ext4", "ext4_da_write_end", 43,
    print: "\"dev %d,%d ino %llu pos %lld len %u copied %u\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->pos, REC->len, REC->copied",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:loff_t pos;\toffset:16;\tsize:8;\tsigned:1;\n\
             \tfield:dev_t dev;\toffset:24;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int len;\toffset:28;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int copied;\toffset:32;\tsize:4;\tsigned:0;\n",
    call (dev: u32, ino: u64, pos: i64, len: u32, copied: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} pos {} len {} copied {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[2] as i64,
            args[3] as u32, args[4] as u32
        )
    };

    /// ext4:ext4_free_blocks — data/metadata blocks returned to the
    /// allocator at the unlink/truncate free funnel. The reference's
    /// TRACE_EVENT(ext4_free_blocks); field rows and print fmt verbatim,
    /// show_free_flags expanded. Divergences (noted): Rux's free funnel
    /// passes no EXT4_FREE_BLOCKS_* flags, so flags is 0 and renders
    /// empty; count is the run length freed (1 for single-block frees,
    /// the whole contiguous extent for run frees — the reference batches
    /// the same way).
    EVENT_EXT4_FREE_BLOCKS / ext4_free_blocks_fmt / trace_ext4_free_blocks :
        "ext4", "ext4_free_blocks", 44,
    print: "\"dev %d,%d ino %llu mode 0%o block %llu count %lu flags %s\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->ino, REC->mode, REC->block, REC->count, __print_flags(REC->flags, \"|\", { 0x1, \"METADATA\" }, { 0x2, \"FORGET\" }, { 0x4, \"VALIDATED\" }, { 0x8, \"NO_QUOTA\" }, { 0x10, \"1ST_CLUSTER\" }, { 0x20, \"LAST_CLUSTER\" })",
    fields: "\tfield:u64 ino;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:__u64 block;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long count;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:dev_t dev;\toffset:32;\tsize:4;\tsigned:0;\n\
             \tfield:int flags;\toffset:36;\tsize:4;\tsigned:1;\n\
             \tfield:__u16 mode;\toffset:40;\tsize:2;\tsigned:0;\n",
    call (dev: u32, ino: u64, block: u64, count: u64, flags: i32, mode: u16),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} ino {} mode 0{:o} block {} count {} flags {}",
            args[0] >> 20, args[0] & 0xfffff, args[1], args[5] as u16,
            args[2], args[3], free_flags_text(args[4] as u32)
        )
    };

    /// jbd2:jbd2_start_commit — a transaction began committing. The
    /// reference's DEFINE_EVENT(jbd2_commit, jbd2_start_commit); field
    /// rows and print fmt verbatim. Divergences (noted): fired at
    /// Rux's single commit funnel (the jbd2_journal_stop commit call —
    /// every commit in Rux passes there), and `sync_commit` carries the
    /// stopping handle's h_sync (Rux's Transaction has no
    /// t_synchronous_commit field; h_sync is what forces the commit,
    /// the same datum the reference's field encodes).
    EVENT_JBD2_START_COMMIT / jbd2_start_commit_fmt / trace_jbd2_start_commit :
        "jbd2", "jbd2_start_commit", 45,
    print: "\"dev %d,%d transaction %u sync %d\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->transaction, REC->sync_commit",
    fields: "\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:char sync_commit;\toffset:12;\tsize:1;\tsigned:1;\n\
             \tfield:tid_t transaction;\toffset:16;\tsize:4;\tsigned:0;\n",
    call (dev: u32, transaction: u32, sync_commit: i8),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} transaction {} sync {}",
            args[0] >> 20, args[0] & 0xfffff, args[1] as u32, args[2] as i8
        )
    };

    /// jbd2:jbd2_end_commit — the commit finished and the log tail
    /// advanced. The reference's TRACE_EVENT(jbd2_end_commit) verbatim;
    /// `head` is the post-commit j_tail_sequence, the value the
    /// reference prints for the same reason (the oldest transaction
    /// still needed for recovery).
    EVENT_JBD2_END_COMMIT / jbd2_end_commit_fmt / trace_jbd2_end_commit :
        "jbd2", "jbd2_end_commit", 46,
    print: "\"dev %d,%d transaction %u sync %d head %u\", ((unsigned int) ((REC->dev) >> 20)), ((unsigned int) ((REC->dev) & ((1U << 20) - 1))), REC->transaction, REC->sync_commit, REC->head",
    fields: "\tfield:dev_t dev;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:char sync_commit;\toffset:12;\tsize:1;\tsigned:1;\n\
             \tfield:tid_t transaction;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:tid_t head;\toffset:20;\tsize:4;\tsigned:0;\n",
    call (dev: u32, transaction: u32, sync_commit: i8, head: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev {},{} transaction {} sync {} head {}",
            args[0] >> 20, args[0] & 0xfffff, args[1] as u32,
            args[2] as i8, args[3] as u32
        )
    };

    /// rux:epoll_ctl_insert — an EPOLL_CTL_ADD registered an interest.
    /// Documented divergence (the ledger's epollscan/epolltrace row):
    /// the reference kernel carries NO epoll trace events, so the rux:
    /// group is Rux-designed visibility in the reference's event/format
    /// shape — pid, the epoll fd, the target fd, and the registered
    /// event mask.
    EVENT_EPOLL_CTL_INSERT / epoll_ctl_insert_fmt / trace_epoll_ctl_insert :
        "rux", "epoll_ctl_insert", 47,
    print: "\"pid=%d epfd=%d fd=%d events=%#x\", REC->pid, REC->epfd, REC->fd, REC->events",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int epfd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int fd;\toffset:16;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned int events;\toffset:20;\tsize:4;\tsigned:0;\n",
    call (pid: i32, epfd: i32, fd: i32, events: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} epfd={} fd={} events={:#x}",
            args[0] as i32, args[1] as i32, args[2] as i32, args[3] as u32
        )
    };

    /// rux:epoll_ctl_remove — an EPOLL_CTL_DEL unregistered an interest.
    /// Same provenance as epoll_ctl_insert.
    EVENT_EPOLL_CTL_REMOVE / epoll_ctl_remove_fmt / trace_epoll_ctl_remove :
        "rux", "epoll_ctl_remove", 48,
    print: "\"pid=%d epfd=%d fd=%d\", REC->pid, REC->epfd, REC->fd",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int epfd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int fd;\toffset:16;\tsize:4;\tsigned:1;\n",
    call (pid: i32, epfd: i32, fd: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!("pid={} epfd={} fd={}", args[0] as i32, args[1] as i32, args[2] as i32)
    };

    /// rux:epoll_wait_scan — one epoll_wait readiness scan round: how
    /// many interests the scan saw and how many it collected. The
    /// epollscan hunt's datum (the r13ep2 boot: 14 drained events, every
    /// wait idle — the missing fact was whether the scan ran at all and
    /// what it found). A wait that loops fires one record per round.
    EVENT_EPOLL_WAIT_SCAN / epoll_wait_scan_fmt / trace_epoll_wait_scan :
        "rux", "epoll_wait_scan", 49,
    print: "\"pid=%d epfd=%d nent=%u ready=%u\", REC->pid, REC->epfd, REC->nent, REC->ready",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int epfd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned int nent;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned int ready;\toffset:20;\tsize:4;\tsigned:0;\n",
    call (pid: i32, epfd: i32, nent: u32, ready: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} epfd={} nent={} ready={}",
            args[0] as i32, args[1] as i32, args[2] as u32, args[3] as u32
        )
    };

    /// rux:epoll_wait_exit — an epoll_wait returned: the syscall result
    /// (>0 delivered count, 0 timeout, negative errno — the EINTR-storm
    /// class the epolltrace hunt needed) with the timeout that was
    /// asked for.
    EVENT_EPOLL_WAIT_EXIT / epoll_wait_exit_fmt / trace_epoll_wait_exit :
        "rux", "epoll_wait_exit", 50,
    print: "\"pid=%d epfd=%d ret=%ld timeout_ms=%d\", REC->pid, REC->epfd, REC->ret, REC->timeout_ms",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int epfd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:long ret;\toffset:16;\tsize:8;\tsigned:1;\n\
             \tfield:int timeout_ms;\toffset:24;\tsize:4;\tsigned:1;\n",
    call (pid: i32, epfd: i32, ret: i64, timeout_ms: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} epfd={} ret={} timeout_ms={}",
            args[0] as i32, args[1] as i32, args[2] as i64, args[3] as i32
        )
    };

    /// rux:epoll_delivery — one ready interest handed to the waiter:
    /// the fd, the delivered event mask, and the file-ops table pointer
    /// rendered symbolic (%pS) — the epolltrace hunt's fd/ops identity,
    /// distinguishing a pipe wake from a socket wake from an eventfd
    /// wake without a print budget.
    EVENT_EPOLL_DELIVERY / epoll_delivery_fmt / trace_epoll_delivery :
        "rux", "epoll_delivery", 51,
    print: "\"pid=%d fd=%d events=%#x ops=%pS\", REC->pid, REC->fd, REC->events, (void *)REC->ops",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int fd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned int events;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:void *ops;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (pid: i32, fd: i32, events: u32, ops: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} fd={} events={:#x} ops={}",
            args[0] as i32, args[1] as i32, args[2] as u32, ps_render(args[3])
        )
    };

    /// rux:hilog_top — the top row of the hilogtap census dump (aggregate-
    /// as-event: the OH log fabric runs at up to 10^6 msg/s, so the
    /// unified-framework event carries the 30-60 s AGGREGATE, not the
    /// per-message stream). pid/comm identify the top unix-dgram log
    /// sender; n/ea are the cumulative delivered / EAGAIN counts.
    EVENT_HILOG_TOP / hilog_top_fmt / trace_hilog_top :
        "rux", "hilog_top", 52,
    print: "\"pid=%d comm=%s delivered=%llu eagain=%llu\", REC->pid, REC->comm, REC->delivered, REC->eagain",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:char comm[16];\toffset:16;\tsize:16;\tsigned:0;\n\
             \tfield:unsigned long long delivered;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long eagain;\toffset:40;\tsize:8;\tsigned:0;\n",
    call (pid: i32, comm: &[u8; COMM_LEN], delivered: u64, eagain: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[1], args[2]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "pid={} comm={} delivered={} eagain={}",
            args[0] as i32,
            core::str::from_utf8(&comm[..end]).unwrap_or("?"),
            args[3],
            args[4]
        )
    };

    /// input:input_event — one input event crossed from a virtio input
    /// device (virtio-keyboard / virtio-tablet) into the kernel input
    /// core, i.e. it was drained off the virtqueue and is about to enter
    /// the evdev client queues. The input-chain hunts' hop-1 event: it
    /// answers "did the injected gesture reach the kernel at all".
    /// `dev` is the device-class tag ("kbd" or "ptr"). Rux-native event
    /// (the reference has no input tracepoints — its evbug is a printk
    /// driver), so the field set is ours in the reference's format-file
    /// shape.
    EVENT_INPUT_EVENT / input_event_fmt / trace_input_event :
        "input", "input_event", 53,
    print: "\"dev=%s type=%u code=%u value=%d\", REC->dev, REC->type, REC->code, REC->value",
    fields: "\tfield:char dev[8];\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:__u16 type;\toffset:16;\tsize:2;\tsigned:0;\n\
             \tfield:__u16 code;\toffset:18;\tsize:2;\tsigned:0;\n\
             \tfield:int value;\toffset:20;\tsize:4;\tsigned:1;\n",
    call (dev: &str, type_: u16, code: u16, value: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "dev={} type={} code={} value={}",
            ascii_from_word(args[0]),
            args[1] as u16,
            args[2] as u16,
            args[3] as i32,
        )
    };

    /// input:evdev_read — one input_event was handed to userspace by a
    /// read() on an /dev/input/eventX node. The reader's pid/comm ride
    /// the record header (the TASK-PID column), so this single event
    /// answers hop 2 — "did any process read the evdev node during the
    /// injection window" — AND names who. `node` is the evdev minor
    /// (64/65/66 = event0/1/2, the reference's minors).
    EVENT_EVDEV_READ / evdev_read_fmt / trace_evdev_read :
        "input", "evdev_read", 54,
    print: "\"node=event%d type=%u code=%u value=%d\", REC->node - 64, REC->type, REC->code, REC->value",
    fields: "\tfield:unsigned int node;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:__u16 type;\toffset:16;\tsize:2;\tsigned:0;\n\
             \tfield:__u16 code;\toffset:18;\tsize:2;\tsigned:0;\n\
             \tfield:int value;\toffset:20;\tsize:4;\tsigned:1;\n",
    call (node: u32, type_: u16, code: u16, value: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "node=event{} type={} code={} value={}",
            args[0].saturating_sub(64),
            args[1] as u16,
            args[2] as u16,
            args[3] as i32,
        )
    };

    /// input:evdev_open — an /dev/input/eventX node was opened. Same
    /// header discipline (pid/comm name the opener): a boot where
    /// evdev_read never fires but evdev_open does names a consumer that
    /// opened the device and never read (or read and got nothing).
    EVENT_EVDEV_OPEN / evdev_open_fmt / trace_evdev_open :
        "input", "evdev_open", 55,
    print: "\"node=event%d\", REC->node - 64",
    fields: "\tfield:unsigned int node;\toffset:8;\tsize:4;\tsigned:0;\n",
    call (node: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!("node=event{}", args[0].saturating_sub(64))
    };

    /// input:evdev_wake — the per-entry verdict of one poll-wait-queue
    /// wake issued by evdev push_event (the wake-drop hunt's per-wake
    /// answer for "wake fires, does the target run"). `verdict`:
    ///   0 EMPTY     — no entry on the queue (nobody parks here)
    ///   1 DELIVERED — wake linked the task (post-state RUNNING or the
    ///                 target left for a pick)
    ///   2 REFUSED   — wake_up_process refused (entry token returned)
    ///   3 STICKY    — entry carried a spent token; re-issue woke a
    ///                 sleeping target (sc100 path)
    ///   4 GONE      — entry vanished inside the wake window (the
    ///                 sleeper's unwait raced the push)
    /// pre/post are the task's state bits either side of the wake;
    /// linked is the GRQ CFS-linkage snapshot after it.
    EVENT_EVDEV_WAKE / evdev_wake_fmt / trace_evdev_wake :
        "input", "evdev_wake", 56,
    print: "\"pid=%d verdict=%u pre=%#x post=%#x linked=%d waiters=%d\", REC->pid, REC->verdict, REC->pre_state, REC->post_state, REC->linked, REC->waiters",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:__u32 verdict;\toffset:12;\tsize:4;\tsigned:0;\n\
             \tfield:__u32 pre_state;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:__u32 post_state;\toffset:20;\tsize:4;\tsigned:0;\n\
             \tfield:int linked;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:__u32 waiters;\toffset:28;\tsize:4;\tsigned:0;\n",
    call (pid: u32, verdict: u32, pre_state: u32, post_state: u32, linked: i32, waiters: u32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} verdict={} pre={:#x} post={:#x} linked={} waiters={}",
            args[0] as u32,
            args[1] as u32,
            args[2] as u32,
            args[3] as u32,
            args[4] as i32,
            args[5] as u32,
        )
    };

    /// rux:hilog_census — the hilog-flood census's ARM SWITCH and its
    /// per-sender aggregate row in one event (obs-hygiene migration of
    /// the bespoke `hilogcensus=1` cmdline token into the unified
    /// framework; aggregate-as-event: the fabric runs up to 10^6 msg/s,
    /// so the event carries the 30-60 s dump row, never a message).
    /// Arming `rux:hilog_census` (trace_event= or set_event) runs the
    /// counting hooks; each dumped top-sender row then records here.
    /// The old `hilogcensus=1` token remains as a compatibility alias
    /// that arms this event at boot.
    EVENT_HILOG_CENSUS / hilog_census_fmt / trace_hilog_census :
        "rux", "hilog_census", 57,
    print: "\"pid=%d comm=%s delivered=%llu eagain=%llu err=%llu bytes=%llu relay=%llu miss=%llu\", REC->pid, REC->comm, REC->delivered, REC->eagain, REC->err, REC->bytes, REC->relay, REC->miss",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:char comm[16];\toffset:16;\tsize:16;\tsigned:0;\n\
             \tfield:unsigned long long delivered;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long eagain;\toffset:40;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long err;\toffset:48;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long bytes;\toffset:56;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long relay;\toffset:64;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long miss;\toffset:72;\tsize:8;\tsigned:0;\n",
    call (pid: i32, comm: &[u8; COMM_LEN], delivered: u64, eagain: u64, err: u64,
          bytes: u64, relay: u64, miss: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[1], args[2]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "pid={} comm={} delivered={} eagain={} err={} bytes={} relay={} miss={}",
            args[0] as i32,
            String::from_utf8_lossy(&comm[..end]),
            args[3],
            args[4],
            args[5],
            args[6],
            args[7],
            args[8],
        )
    };

    /// rux:hilog_kmsg — one /dev/kmsg writer's census row: pid, comm,
    /// cumulative write count and the LAST line-head sample (32 bytes —
    /// the repeating-pattern evidence the serial HILOGTAP kmsg lines
    /// carry; longer heads truncate at the fixed record capacity).
    /// Same migration round as rux:hilog_census.
    EVENT_HILOG_KMSG / hilog_kmsg_fmt / trace_hilog_kmsg :
        "rux", "hilog_kmsg", 58,
    print: "\"pid=%d comm=%s n=%llu head=%s\", REC->pid, REC->comm, REC->n, REC->head",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:char comm[16];\toffset:16;\tsize:16;\tsigned:0;\n\
             \tfield:unsigned long long n;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:char head[32];\toffset:40;\tsize:32;\tsigned:0;\n",
    call (pid: i32, comm: &[u8; COMM_LEN], n: u64, head: &[u8; 32]),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[1], args[2]);
        let cend = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        let mut head = [0u8; 32];
        for (i, word) in args[4..8].iter().enumerate() {
            head[i * 8..(i + 1) * 8].copy_from_slice(&word.to_le_bytes());
        }
        let hend = head.iter().position(|&b| b == 0).unwrap_or(32);
        format!(
            "pid={} comm={} n={} head={}",
            args[0] as i32,
            String::from_utf8_lossy(&comm[..cend]),
            args[3],
            String::from_utf8_lossy(&head[..hend]),
        )
    };

    /// rux:spinwatch — the stuck-epoll spin detector's ARM SWITCH and
    /// report marker in one event (obs-hygiene migration of the bespoke
    /// `spinwatch=1` cmdline token). Records when a task crosses the
    /// zero-event epoll_wait threshold (>80 per 200 ms): pid, comm,
    /// epfd and the window count at the report. The per-fd interest
    /// rows ride rux:spinwatch_fd on the same report.
    EVENT_SPINWATCH / spinwatch_fmt / trace_spinwatch :
        "rux", "spinwatch", 59,
    print: "\"pid=%d comm=%s epfd=%d n=%u\", REC->pid, REC->comm, REC->epfd, REC->n",
    fields: "\tfield:int pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:char comm[16];\toffset:16;\tsize:16;\tsigned:0;\n\
             \tfield:int epfd;\toffset:32;\tsize:4;\tsigned:1;\n\
             \tfield:__u32 n;\toffset:36;\tsize:4;\tsigned:0;\n",
    call (pid: i32, comm: &[u8; COMM_LEN], epfd: i32, n: u32),
    render |args: &[u64; TRACE_ARGS]| {
        let comm = comm_from_words(args[1], args[2]);
        let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        format!(
            "pid={} comm={} epfd={} n={}",
            args[0] as i32,
            String::from_utf8_lossy(&comm[..end]),
            args[3] as i32,
            args[4] as u32,
        )
    };

    /// rux:spinwatch_fd — one fd row of a spinwatch interest-set dump:
    /// the fd, the wanted event mask, the CURRENT poll verdict and the
    /// file-ops table pointer (%pS — names the file class without a
    /// print budget). The stuck-ready fd inside a spinner's wait set
    /// shows itself in the ring, no serial parse needed.
    EVENT_SPINWATCH_FD / spinwatch_fd_fmt / trace_spinwatch_fd :
        "rux", "spinwatch_fd", 60,
    print: "\"epfd=%d fd=%d want=%#x ready=%#x ops=%pS\", REC->epfd, REC->fd, REC->want, REC->ready, (void *)REC->ops",
    fields: "\tfield:int epfd;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:int fd;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:__u32 want;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:__u32 ready;\toffset:20;\tsize:4;\tsigned:0;\n\
             \tfield:void *ops;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (epfd: i32, fd: i32, want: u32, ready: u32, ops: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "epfd={} fd={} want={:#x} ready={:#x} ops={}",
            args[0] as i32,
            args[1] as i32,
            args[2] as u32,
            args[3] as u32,
            ps_render(args[4])
        )
    };

    /// rux:fuxstuck — one FUX-STUCK census row of the futex-stuck
    /// census (dfx-migrate migration of the bespoke `rux:fuxstuck (retired dfx=fuxstuck)`
    /// switch; the event IS the family's gate — arm it via
    /// `trace_event=` or `set_event`, and the census, the RWFRZ freeze
    /// machinery, the reader scans and the wake-verdict hooks all run,
    /// with their serial prints as echo consumers of this same enable).
    /// The row carries the representative waiter of one stuck word:
    /// tgid/tid, the uaddr and mm identity, waiter count, the park-age
    /// window in seconds, and the stuck thread's entry syscall/epc.
    /// The full FUX-STUCK serial line carries more context (fval, fto,
    /// the tgidthr histogram) — the record carries what identifies the
    /// hit offline.
    EVENT_FUXSTUCK / fuxstuck_fmt / trace_fuxstuck :
        "rux", "fuxstuck", 61,
    print: "\"tgid=%d tid=%d uaddr=%#lx mm=%#lx n=%u age=%us..%us sys=%d epc=%#lx\", REC->tgid, REC->tid, REC->uaddr, REC->mm, REC->n, REC->age_min, REC->age_max, REC->sys, REC->epc",
    fields: "\tfield:pid_t tgid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:pid_t tid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long uaddr;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long mm;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:__u32 n;\toffset:32;\tsize:4;\tsigned:0;\n\
             \tfield:__u32 age_min;\toffset:36;\tsize:4;\tsigned:0;\n\
             \tfield:__u32 age_max;\toffset:40;\tsize:4;\tsigned:0;\n\
             \tfield:int sys;\toffset:44;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long epc;\toffset:48;\tsize:8;\tsigned:0;\n",
    call (tgid: u32, tid: u32, uaddr: u64, mm: u64, n: u32, age_min: u32,
          age_max: u32, sys: i32, epc: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "tgid={} tid={} uaddr={:#x} mm={:#x} n={} age={}s..{}s sys={} epc={:#x}",
            args[0] as u32,
            args[1] as u32,
            args[2],
            args[3],
            args[4] as u32,
            args[5] as u32,
            args[6] as u32,
            args[7] as i32,
            args[8],
        )
    };

    /// rux:txnhang — one TXN-HANG hit of the in-flight binder
    /// transaction audit (dfx-migrate migration of `rux:txnhunt (retired dfx=txnhunt)`;
    /// the event IS the family's gate). A sync transaction picked up
    /// by its server but unreplied for >= 1 s: the txn id and code,
    /// both ends (from pid.tid -> to pid.tid), the age, and the
    /// server thread's state/entry-rip/first-arg. The TXN-HANG-SRV /
    /// -OWE / -STK / -HLD companion lines stay serial-only (their
    /// context is multi-line); this record is the greppable hit row.
    EVENT_TXNHANG / txnhang_fmt / trace_txnhang :
        "rux", "txnhang", 62,
    print: "\"txn=%llu code=%u from=%d.%d to=%d.%d exec_ms=%llu state=%#lx rip=%#lx a0=%#lx\", REC->txn, REC->code, REC->from_pid, REC->from_tid, REC->to_pid, REC->to_tid, REC->exec_ms, REC->state, REC->rip, REC->a0",
    fields: "\tfield:unsigned long long txn;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned int code;\toffset:16;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t from_pid;\toffset:20;\tsize:4;\tsigned:1;\n\
             \tfield:pid_t from_tid;\toffset:24;\tsize:4;\tsigned:1;\n\
             \tfield:pid_t to_pid;\toffset:28;\tsize:4;\tsigned:1;\n\
             \tfield:pid_t to_tid;\toffset:32;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long long exec_ms;\toffset:40;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long state;\toffset:48;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long rip;\toffset:56;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long a0;\toffset:64;\tsize:8;\tsigned:0;\n",
    call (txn: u64, code: u32, from_pid: u32, from_tid: u32, to_pid: u32,
          to_tid: u32, exec_ms: u64, state: u64, rip: u64, a0: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "txn={} code={} from={}.{} to={}.{} exec_ms={} state={:#x} rip={:#x} a0={:#x}",
            args[0],
            args[1] as u32,
            args[2] as i32,
            args[3] as i32,
            args[4] as i32,
            args[5] as i32,
            args[6],
            args[7],
            args[8],
            args[9],
        )
    };

    /// rux:schedtrace — one scheduler-forensics hit row (dfx-migrate
    /// migration of `rux:schedtrace (retired dfx=schedtrace)`; the event IS the family's gate —
    /// EXITNOTIFY delivery log, WAKE-REFUSED evidence, R56 orphan
    /// harvest, ENQ-CLAIMED stamping, the wakewatch mini-ring dumps and
    /// the reaper zombie scan all key off it). `kind` names the probe:
    ///   0 EXITNOTIFY      — a child-exit notification was delivered
    ///                       (a=child pid, b=parent pid)
    ///   1 WAKE_REFUSED    — a wake was refused with the target still
    ///                       sleeping (a=pid, b=state bits)
    ///   2 ORPHAN_HARVEST  — the idle-loop harvester re-linked a live
    ///                       orphaned task (a=pid, b=cpu slot or 0)
    ///   3 ENQ_CLAIMED     — an enqueue claimed a CPU for the task
    ///                       (a=pid, b=claim/cpu word)
    EVENT_SCHEDTRACE / schedtrace_fmt / trace_schedtrace :
        "rux", "schedtrace", 63,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"EXITNOTIFY\" }, { 1, \"WAKE_REFUSED\" }, { 2, \"ORPHAN_HARVEST\" }, { 3, \"ENQ_CLAIMED\" }), REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] as u32 {
            0 => "EXITNOTIFY",
            1 => "WAKE_REFUSED",
            2 => "ORPHAN_HARVEST",
            3 => "ENQ_CLAIMED",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:mmforensics — one mm-forensics hit row (dfx-migrate
    /// migration of `rux:mmforensics (retired dfx=mmforensics)`; the event IS the family's gate —
    /// the PTEI/PT_STAMP/PT_FREE rings, the double-teardown detector
    /// and capture_frame all key off it). `kind` names the hit:
    ///   0 FUT_REPEAT — a page-table root was torn down twice (the
    ///                  double-own bug signature; a=root ppn,
    ///                  b=prev pid<<32|now pid)
    ///   1 PTEI       — a PTE install landed in the forensic ring
    ///                  (a=root ppn, b=va, pid=recording task)
    ///   2 PT_STAMP   — a table alloc/free stamp (a=ppn, b=site char)
    ///   3 CAPTURE    — a suspect frame was captured (a=pfn,
    ///                  b=first 8 bytes of the why-tag)
    EVENT_MMFORENSICS / mmforensics_fmt / trace_mmforensics :
        "rux", "mmforensics", 64,
    print: "\"kind=%s root=%#lx b=%#lx pid=%d\", __print_symbolic(REC->kind, { 0, \"FUT_REPEAT\" }, { 1, \"PTEI\" }, { 2, \"PT_STAMP\" }, { 3, \"CAPTURE\" }), REC->root, REC->b, REC->pid",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned long root;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (kind: u32, root: u64, b: u64, pid: u32),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] as u32 {
            0 => "FUT_REPEAT",
            1 => "PTEI",
            2 => "PT_STAMP",
            3 => "CAPTURE",
            _ => "?",
        };
        format!("kind={} root={:#x} b={:#x} pid={}", kind, args[1], args[2], args[3] as i32)
    };

    /// rux:sysring — one row of the forensic SYSCALL_RING's replayed
    /// views (dfx-migrate migration of `rux:sysring (retired dfx=sysring)`; the event IS the
    /// family's gate — the ring record at syscall exit, the panic/NOVMA
    /// replays and the childexit dump all key off it). The record
    /// mirrors one ring entry: pid, nr, a0, a1, ret. The raw per-
    /// syscall stream already lives in raw_syscalls:sys_enter/sys_exit;
    /// this event carries the ring REPLAY rows (childexit sequence,
    /// census tail) that the hunts grep off the serial.
    EVENT_SYSRING / sysring_fmt / trace_sysring :
        "rux", "sysring", 65,
    print: "\"pid=%d nr=%u a0=%#lx a1=%#lx ret=%#lx\", REC->pid, REC->nr, REC->a0, REC->a1, REC->ret",
    fields: "\tfield:pid_t pid;\toffset:8;\tsize:4;\tsigned:1;\n\
             \tfield:__u32 nr;\toffset:12;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned long a0;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long a1;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long ret;\toffset:32;\tsize:8;\tsigned:0;\n",
    call (pid: u32, nr: u32, a0: u64, a1: u64, ret: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "pid={} nr={} a0={:#x} a1={:#x} ret={:#x}",
            args[0] as i32,
            args[1] as u32,
            args[2],
            args[3],
            args[4],
        )
    };

    /// rux:ohhunt — one OH graphics-hunt tap row (dfx-migrate migration
    /// of `rux:ohhunt (retired dfx=ohhunt)`; the event IS the family's gate — the drm ioctl
    /// traces, the mmap placement attribution, the prime-import probe,
    /// the SIGABRT first-raise dump, the mount/bindwalk taps and the
    /// NOBLEDBG/UNIXCONNECT lines all key off it, with `sprobe=1` as
    /// the legacy opt-in alias). `kind` names the tap:
    ///   0 DRM_IOCTL    — a drm ioctl of interest (a=cmd, b=ret)
    ///   1 MMAP_PLACE   — a drm mmap placement (a=va, b=pgoff)
    ///   2 PRIME_IMPORT — a foreign prime import (a=fd, b=size)
    ///   3 SIGABRT      — first SIGABRT raise (a=pid, b=rip)
    ///   4 MOUNT_TAP    — a mount/pivot_root step (a=flag word, b=id)
    ///   5 DBG_LINE     — a NOBLEDBG/UNIXCONNECT style lifecycle line
    ///                    (a/b=the line's two payload words)
    EVENT_OHHUNT / ohhunt_fmt / trace_ohhunt :
        "rux", "ohhunt", 66,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"DRM_IOCTL\" }, { 1, \"MMAP_PLACE\" }, { 2, \"PRIME_IMPORT\" }, { 3, \"SIGABRT\" }, { 4, \"MOUNT_TAP\" }, { 5, \"DBG_LINE\" }), REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] as u32 {
            0 => "DRM_IOCTL",
            1 => "MMAP_PLACE",
            2 => "PRIME_IMPORT",
            3 => "SIGABRT",
            4 => "MOUNT_TAP",
            5 => "DBG_LINE",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:sigtrace — one signal-delivery forensics row (dfx-migrate
    /// migration of `rux:sigtrace (retired dfx=sigtrace)`; the event IS the family's gate).
    /// `kind`: 0 FRAME_SETUP (setup_frame: sp before, frame addr,
    /// handler pc) 1 FRAME_RESTORE (restore_sigcontext: frame addr,
    /// restored pc) 2 SIGDEATH (a signal took a task down: a=sig,
    /// b=code) 3 SFDDBG (a signalfd disposition trace: a=sig,
    /// b=disposition bits).
    EVENT_SIGTRACE / sigtrace_fmt / trace_sigtrace :
        "rux", "sigtrace", 67,
    print: "\"kind=%s pid=%d sig=%d sp=%#lx frame=%#lx pc=%#lx\", __print_symbolic(REC->kind, { 0, \"FRAME_SETUP\" }, { 1, \"FRAME_RESTORE\" }, { 2, \"SIGDEATH\" }, { 3, \"SFDDBG\" }), REC->pid, REC->sig, REC->sp, REC->frame, REC->pc",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:int sig;\toffset:16;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long sp;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long frame;\toffset:32;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long pc;\toffset:40;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, sig: i32, sp: u64, frame: u64, pc: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] as u32 {
            0 => "FRAME_SETUP",
            1 => "FRAME_RESTORE",
            2 => "SIGDEATH",
            3 => "SFDDBG",
            _ => "?",
        };
        format!(
            "kind={} pid={} sig={} sp={:#x} frame={:#x} pc={:#x}",
            kind,
            args[1] as i32,
            args[2] as i32,
            args[3],
            args[4],
            args[5],
        )
    };

    /// rux:futex_miss — the futex wake-miss probe's hit row (dfx-migrate
    /// migration of `rux:futextrace (retired dfx=futextrace)`; the event IS the family's gate).
    /// A FUTEX_WAKE wanted more waiters than it found on its key; the
    /// probe scanned every bucket for same-uaddr waiters under a
    /// non-matching key. The row carries the uaddr, the waker's and
    /// the waiter's mm identities (the lost-wake signature when they
    /// disagree) and the scan's found count.
    EVENT_FUTEX_MISS / futex_miss_fmt / trace_futex_miss :
        "rux", "futex_miss", 68,
    print: "\"uaddr=%#lx waker_mm=%#lx waiter_mm=%#lx found=%d\", REC->uaddr, REC->waker_mm, REC->waiter_mm, REC->found",
    fields: "\tfield:unsigned long uaddr;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long waker_mm;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long waiter_mm;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:int found;\toffset:32;\tsize:4;\tsigned:1;\n",
    call (uaddr: u64, waker_mm: u64, waiter_mm: u64, found: i32),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "uaddr={:#x} waker_mm={:#x} waiter_mm={:#x} found={}",
            args[0],
            args[1],
            args[2],
            args[3] as i32,
        )
    };

    /// rux:taskdump — one task-state snapshot trigger (dfx-migrate
    /// migration of the `rux:taskdump (retired dfx=taskdump)` / `rux:periodic (retired dfx=periodic)` / `rux:watchdog (retired dfx=watchdog)`
    /// debug aids; the event IS the gate for all three triggers). The
    /// multi-line dump itself stays serial (echo); this record names the
    /// trigger and when it fired. `kind`:
    ///   0 SYSRQ   — the UART magic/sysrq hook (old rux:taskdump (retired dfx=taskdump))
    ///   1 PERIODIC — the timer-cadence snapshot (old rux:periodic (retired dfx=periodic))
    ///   2 WATCHDOG — the snapshot after a spinlock deadlock print
    ///                (old rux:watchdog (retired dfx=watchdog))
    /// a carries the trigger's discriminator (jiffies at fire, or the
    /// watchdog's lock address).
    EVENT_TASKDUMP / taskdump_fmt / trace_taskdump :
        "rux", "taskdump", 69,
    print: "\"kind=%s a=%#lx\", __print_symbolic(REC->kind, { 0, \"SYSRQ\" }, { 1, \"PERIODIC\" }, { 2, \"WATCHDOG\" }), REC->a",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n",
    call (kind: u32, a: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] as u32 {
            0 => "SYSRQ",
            1 => "PERIODIC",
            2 => "WATCHDOG",
            _ => "?",
        };
        format!("kind={} a={:#x}", kind, args[1])
    };

    /// rux:memwatch — the heap-leak census's gate row (dfx-migrate
    /// migration of `rux:memwatch (retired dfx=memwatch)`; the event IS the switch — the
    /// allocator-prologue counters, the size-class histograms and the
    /// periodic report all key off it). Each periodic report records
    /// one row with the census totals: buddy used kB, memwatch
    /// alloc/free totals kB, and the dealloc-refusal (silent page
    /// leak) counter. The report itself stays on the raw-UART echo
    /// path (no printk, no allocation — record() is atomics-only, so
    /// it is safe from the same contexts).
    EVENT_MEMWATCH / memwatch_fmt / trace_memwatch :
        "rux", "memwatch", 70,
    print: "\"used_kb=%lu alloc_kb=%lu free_kb=%lu dref=%llu\", REC->used_kb, REC->alloc_kb, REC->free_kb, REC->dref",
    fields: "\tfield:unsigned long used_kb;\toffset:8;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long alloc_kb;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long free_kb;\toffset:24;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long long dref;\toffset:32;\tsize:8;\tsigned:0;\n",
    call (used_kb: u64, alloc_kb: u64, free_kb: u64, dref: u64),
    render |args: &[u64; TRACE_ARGS]| {
        format!(
            "used_kb={} alloc_kb={} free_kb={} dref={}",
            args[0],
            args[1],
            args[2],
            args[3],
        )
    };

    /// rux:schb — the soft-wedge heartbeat family (dfx-migrate round 5, retired
    /// token `rux:schb (retired dfx=schb)`; the event IS the family's gate — the schbd
    /// kthread start, the COW/reclaim pace counters, the proc-open ring
    /// and the wedge census all key off it). Each heartbeat beat records
    /// one row; pid=pidmax, a=flow, b=bw15. The SC-HB / SC-ANAT /
    /// SC-WEDGE serial lines stay as echo of the same enable.
    EVENT_SCHB / schb_fmt / trace_schb :
        "rux", "schb", 71,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"BEAT\" }, { 1, \"CENSUS\" }, { 2, \"PROC_OPEN\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "BEAT",
            1 => "CENSUS",
            2 => "PROC_OPEN",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:parkdump — the futex park-dump family (retired token `rux:parkdump (retired dfx=parkdump)`; the
    /// event IS the gate — the RWFRZ writer-park dump and the APP-PARK
    /// child dump with their APPMAP/fd-table companions). One row per
    /// park dump: pid=the parked task, a=jiffies. The multi-line dumps
    /// stay serial (echo consumers of the same enable).
    EVENT_PARKDUMP / parkdump_fmt / trace_parkdump :
        "rux", "parkdump", 72,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"RWFRZ_PARK\" }, { 1, \"APP_PARK\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "RWFRZ_PARK",
            1 => "APP_PARK",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:sleepsnap — the S-state entry-frame snapshot family (retired token
    /// `rux:sleepsnap (retired dfx=sleepsnap)`; the event IS the gate — the khungtaskd-cadence
    /// snapshot of every S-state task's user entry frame). One row per
    /// snapshot round: pid=task count sampled. The per-task lines stay
    /// serial echo.
    EVENT_SLEEPSNAP / sleepsnap_fmt / trace_sleepsnap :
        "rux", "sleepsnap", 73,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"SNAP\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "SNAP",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:ksprobe — the kernel-stack high-water probe (retired token `rux:ksprobe (retired dfx=ksprobe)`;
    /// the event IS the gate — zero-at-alloc / scan-at-free over every
    /// fresh kernel stack plus the SC-KREC stash; consumed by the
    /// rux:schb anatomy lines, so boots that want the kHW column arm
    /// both events). Gate-only this round: residue hits stay serial.
    EVENT_KSPROBE / ksprobe_fmt / trace_ksprobe :
        "rux", "ksprobe", 74,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"HIT\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "HIT",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:wwcensus — the wakewatch/timer census heartbeat family (retired token
    /// `rux:wwcensus (retired dfx=wwcensus)`; the event IS the gate — the WW/WW2/WW3 ~1 Hz
    /// census lines, the wakewatch wake/pick line and the periodic
    /// PREEMPT-LEAK reporter). Gate-only this round: every census line
    /// is already the observation; the ring row per beat is the WW
    /// summary (a=refused total).
    EVENT_WWCENSUS / wwcensus_fmt / trace_wwcensus :
        "rux", "wwcensus", 75,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"BEAT\" }, { 1, \"LEAK_REPORT\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "BEAT",
            1 => "LEAK_REPORT",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:bindertrace — the per-transaction binder trace (retired token `rux:bindertrace (retired dfx=bindertrace)`;
    /// the event IS the gate for the `btx:` per-transaction lines).
    /// Gate-only: the btx: line is the observation; the reference
    /// binder:* events already carry the transaction timeline in the
    /// ring.
    EVENT_BINDERTRACE / bindertrace_fmt / trace_bindertrace :
        "rux", "bindertrace", 76,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:syscalltrace — the OH bring-up syscall-trace family (retired token
    /// `rux:syscalltrace (retired dfx=syscalltrace)`; the event IS the gate for the so-open /
    /// FIXED-MAP / PROTNONE-MAP / mremap / GET_SENDER_INFO taps).
    /// Gate-only: the prints are the observation; raw_syscalls:*
    /// already carries the syscall boundary in the ring.
    EVENT_SYSCALLTRACE / syscalltrace_fmt / trace_syscalltrace :
        "rux", "syscalltrace", 77,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:inputtrace — the input-event payload trace (retired token `rux:inputtrace (retired dfx=inputtrace)`;
    /// the event IS the gate for the per-event evdev push records).
    /// Gate-only: each pushed event prints one line (echo); volume
    /// makes per-event ring rows noise.
    EVENT_INPUTTRACE / inputtrace_fmt / trace_inputtrace :
        "rux", "inputtrace", 78,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:exthunt — the ext4 extent-tree hunt (retired token `rux:exthunt (retired dfx=exthunt)`; the
    /// event IS the gate — read-side walks that conclude hole/error on
    /// a depth>=1 tree, and root promotions). One row per hit: a=ino,
    /// b=iblock (HOLE) or new depth (PROMOTE). The header-byte dumps
    /// stay serial echo.
    EVENT_EXTHUNT / exthunt_fmt / trace_exthunt :
        "rux", "exthunt", 79,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"HOLE\" }, { 1, \"PROMOTE\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "HOLE",
            1 => "PROMOTE",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:sfddbg — the signalfd probes (retired token `rux:sfddbg (retired dfx=sfddbg)`; the event IS
    /// the gate — pid-1 signal delivery traces and the signalfd
    /// registry notify hook). Gate-only: the prints are the
    /// observation.
    EVENT_SFDDBG / sfddbg_fmt / trace_sfddbg :
        "rux", "sfddbg", 80,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:dbtrace — the udev-db tmpfs tracer (retired token `rux:dbtrace (retired dfx=dbtrace)`; the
    /// event IS the gate for the I:/G:/Q:/S:/E:/V: payload prints).
    /// Gate-only.
    EVENT_DBTRACE / dbtrace_fmt / trace_dbtrace :
        "rux", "dbtrace", 81,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:datatap — the /data namespace mutation tap (retired token `rux:datatap (retired dfx=datatap)`;
    /// the event IS the gate — mkdir/rmdir/unlink/rename/chown/xattr
    /// lines, bindwalk ENOENT dumps, negative-dentry hits). Gate-only:
    /// every mutation prints one line (echo).
    EVENT_DATATAP / datatap_fmt / trace_datatap :
        "rux", "datatap", 82,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:ams46 — the StartUser(46) lifecycle arsenal (retired token `rux:ams46 (retired dfx=ams46)`;
    /// the event IS the gate — enqueue/route/read/free/sweep/silence
    /// traces plus the ~5 s node census). Gate-only: the census prints
    /// are the observation.
    EVENT_AMS46 / ams46_fmt / trace_ams46 :
        "rux", "ams46", 83,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:vmap — the VMA-origin adjudication taps (retired token `rux:vmap (retired dfx=vmap)`; the
    /// event IS the gate — PROT_NONE mprotect and small anonymous
    /// PROT_NONE mmap traces). Gate-only.
    EVENT_VMAP / vmap_fmt / trace_vmap :
        "rux", "vmap", 84,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:poolcensus — the binder thread-pool census (retired token `rux:poolcensus (retired dfx=poolcensus)`;
    /// the event IS the gate — the ~5 s per-proc pool census lines and
    /// the POOL-SPAWN prints). One row per census round: a=procs with
    /// todo or pool. The per-proc lines stay serial echo.
    EVENT_POOLCENSUS / poolcensus_fmt / trace_poolcensus :
        "rux", "poolcensus", 85,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"CENSUS\" }, { 1, \"SPAWN\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "CENSUS",
            1 => "SPAWN",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:slowtask — the slow-kernel-entry audit (retired token `rux:slowtask (retired dfx=slowtask)`; the
    /// event IS the gate — the ~4 s rounds of unchanged-entry tasks
    /// with their parked kernel-stack chains). One row per reported
    /// task: pid, a=syscall nr, b=epc.
    EVENT_SLOWTASK / slowtask_fmt / trace_slowtask :
        "rux", "slowtask", 86,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"SLOWTASK\" }, { 1, \"SUMMARY\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "SLOWTASK",
            1 => "SUMMARY",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:execcost — the execve per-stage cost ladder (retired token `rux:execcost (retired dfx=execcost)`;
    /// the event IS the gate for the ladder/image lines). Gate-only:
    /// the printed ladder is the observation.
    EVENT_EXECCOST / execcost_fmt / trace_execcost :
        "rux", "execcost", 87,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:tfdcensus — the windowed timerfd_create caller census (retired token
    /// `rux:tfdcensus (retired dfx=tfdcensus)`; the event IS the gate — first 16 calls of
    /// every 5 s window). Gate-only this round: the window prints are
    /// the observation.
    EVENT_TFDCENSUS / tfdcensus_fmt / trace_tfdcensus :
        "rux", "tfdcensus", 88,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"WINDOW\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "WINDOW",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:scmtap — the SCM_RIGHTS relay tap (retired token `rux:scmtap (retired dfx=scmtap)`; the
    /// event IS the gate — per sendmsg/recvmsg/drop fd-relay lines).
    /// Gate-only.
    EVENT_SCMTAP / scmtap_fmt / trace_scmtap :
        "rux", "scmtap", 89,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:sysforensic — the per-syscall forensic instruments (retired token
    /// `rux:sysforensic (retired dfx=sysforensic)`; the event IS the gate — the fail rings, the
    /// comm-scanning sc-hooks and the double-record tap). Gate-only.
    EVENT_SYSFORENSIC / sysforensic_fmt / trace_sysforensic :
        "rux", "sysforensic", 90,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:filerd — the cached-read cost anatomy (retired token `rux:filerd (retired dfx=filerd)`; the
    /// event IS the gate — the RDTSC phase counters on the ext4 read
    /// fast path, reported via /proc/filerd). Gate-only: the report
    /// file is the observation.
    EVENT_FILERD / filerd_fmt / trace_filerd :
        "rux", "filerd", 91,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:lostpark — the SMP lost-park forensics (retired token `rux:lostpark (retired dfx=lostpark)`; the
    /// event IS the gate — the idle-loop lie detector, the wake-skip
    /// census and the LOSTPARK ring). One row per ring dump: a=entries.
    /// The per-event lines stay serial echo.
    EVENT_LOSTPARK / lostpark_fmt / trace_lostpark :
        "rux", "lostpark", 92,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"DUMP\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "DUMP",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:allocwatch — the allocator class-lock holder watch (retired token
    /// `rux:allocwatch (retired dfx=allocwatch)`; the event IS the gate — acquire stamps plus
    /// the scheduler_tick cross-CPU scan). One row per stuck report:
    /// pid=holder, a=site, b=held ms. The STUCK-CLASS lines stay
    /// serial echo.
    EVENT_ALLOCWATCH / allocwatch_fmt / trace_allocwatch :
        "rux", "allocwatch", 93,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"STUCK\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "STUCK",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:r83scan — the periodic 2 MiB-slice heap fingerprint scan (retired token
    /// `rux:r83scan (retired dfx=r83scan)`; the event IS the gate for the magic_scan sweep).
    /// Gate-only: hit prints stay serial.
    EVENT_R83SCAN / r83scan_fmt / trace_r83scan :
        "rux", "r83scan", 94,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:leakhunt — the preempt-leak origin probe (retired token `rux:leakhunt (retired dfx=leakhunt)`;
    /// the event IS the engine gate — the outermost-acquire side
    /// table, the user-return checks and the PREEMPT-LEAK reports all
    /// key off it). Gate-only: the reports are the observation.
    EVENT_LEAKHUNT / leakhunt_fmt / trace_leakhunt :
        "rux", "leakhunt", 95,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:acqdiv — the acquire-divergent live print (retired token `rux:acqdiv (retired dfx=acqdiv)`;
    /// the event IS the gate for the ACQUIRE-DIVERGENT print inside
    /// the leakorigin tap — it fires only when rux:leakhunt is armed
    /// too; the retired boot token arms both). Gate-only.
    EVENT_ACQDIV / acqdiv_fmt / trace_acqdiv :
        "rux", "acqdiv", 96,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:metawatch — the buddy-meta shadow audit (retired token `rux:metawatch (retired dfx=metawatch)`;
    /// the event IS the gate — the 10 s shadow free-set cross-check).
    /// Gate-only: META-SMASH findings stay serial (multi-line).
    EVENT_METAWATCH / metawatch_fmt / trace_metawatch :
        "rux", "metawatch", 97,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:scribble — the byte-level scribble hunter engine (retired token
    /// `rux:scribble (retired dfx=scribble)`; the event IS the engine gate — the shadow
    /// canary writes, the switch-out/timer verification and the CONS
    /// report ring). The gdb-park companions (rux:scribblepark (retired dfx=scribblepark) /
    /// -pid1 / -sweep) remain bespoke switches: parking a CPU for an
    /// external debugger is an action, not observation.
    EVENT_SCRIBBLE / scribble_fmt / trace_scribble :
        "rux", "scribble", 98,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:monowatch — the CLOCK_MONOTONIC jump tripwire (retired token
    /// `rux:monowatch (retired dfx=monowatch)`; the event IS the gate for the ~1 Hz timebase
    /// samples). One row per jump/spike report: a=backwards ns,
    /// b=spike ns.
    EVENT_MONOWATCH / monowatch_fmt / trace_monowatch :
        "rux", "monowatch", 99,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"JUMP\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "JUMP",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:epollscan — the epoll interest-scan trace (retired token `rux:epollscan (retired dfx=epollscan)`;
    /// the event IS the gate for the per-epoll_wait scan lines; the
    /// round-3 rux:epoll_* family carries the structured rows).
    /// Gate-only.
    EVENT_EPOLLSCAN / epollscan_fmt / trace_epollscan :
        "rux", "epollscan", 100,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:treehunt — the process-tree invariant validator (retired token
    /// `rux:treehunt (retired dfx=treehunt)`; the event IS the gate for the ~1 Hz walk). One
    /// row per flagged task: pid, a=parent snapshot, b=leader
    /// parent.
    EVENT_TREEHUNT / treehunt_fmt / trace_treehunt :
        "rux", "treehunt", 101,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"IMPLAUSIBLE\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "IMPLAUSIBLE",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:tcptrace — the TCP per-segment forensics (retired token `rux:tcptrace (retired dfx=tcptrace)`;
    /// the event IS the gate for the seq/ack/len/flags lines).
    /// Gate-only: every segment prints (budget-capped echo).
    EVENT_TCPTRACE / tcptrace_fmt / trace_tcptrace :
        "rux", "tcptrace", 102,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:strace1 — the PID 1 syscall trace (retired token `rux:strace1 (retired dfx=strace1)`; the
    /// event IS the gate for the per-syscall pathname-decoded lines).
    /// Gate-only.
    EVENT_STRACE1 / strace1_fmt / trace_strace1 :
        "rux", "strace1", 103,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:ripsample — the user-mode rip histogram rider (retired token
    /// `rux:ripsample (retired dfx=ripsample)`; the event IS the gate for the 60 s tick-path
    /// sampling). Gate-only: the histogram report stays serial.
    EVENT_RIPSAMPLE / ripsample_fmt / trace_ripsample :
        "rux", "ripsample", 104,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:socksnap — the AF_UNIX namespace + epoll interest dump (retired token
    /// `rux:socksnap (retired dfx=socksnap)`; the event IS the gate). One row per dump: pid=
    /// listeners, a=epoll instances. The per-object lines stay serial
    /// echo.
    EVENT_SOCKSNAP / socksnap_fmt / trace_socksnap :
        "rux", "socksnap", 105,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"SNAP\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "SNAP",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:writetrace — the short-write printable capture (retired token
    /// `rux:writetrace (retired dfx=writetrace)`; the event IS the gate for the hex-prefixed
    /// frame prints). Gate-only.
    EVENT_WRITETRACE / writetrace_fmt / trace_writetrace :
        "rux", "writetrace", 106,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:ledger — the physical-accounting ledger (retired token `rux:ledger (retired dfx=ledger)`;
    /// the event IS the gate — the UART `LEDGER!` magic and the
    /// OOM-moment census). One row per census dump: a=used kb,
    /// b=leaked kb estimate.
    EVENT_LEDGER / ledger_fmt / trace_ledger :
        "rux", "ledger", 107,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"CENSUS\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "CENSUS",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:pid1spin — the pid-1 RUNNING-spin watch (retired token `rux:pid1spin (retired dfx=pid1spin)`;
    /// the event IS the gate — the ~2 s heartbeat's kernel-entry
    /// frame while init spins). One row per spin line: a=syscall nr,
    /// b=user rip.
    EVENT_PID1SPIN / pid1spin_fmt / trace_pid1spin :
        "rux", "pid1spin", 108,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"SPIN\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "SPIN",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:steptrace — the per-trap/per-return syscall trace (retired token
    /// `rux:steptrace (retired dfx=steptrace)`; the event IS the gate for the two-line
    /// entry+return prints). Gate-only.
    EVENT_STEPTRACE / steptrace_fmt / trace_steptrace :
        "rux", "steptrace", 109,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:pctlmon — the param-service socket monitor (dfx-migrate
    /// round 5, retired token `rux:pctlmon (retired dfx=pctlmon)`; the event IS the family's
    /// gate — the PCTL-SEND tap plus the connect/accept/close lifecycle
    /// of every paramservice-classified unix socket with queue depths).
    /// Gate-only: the lifecycle prints are the observation.
    EVENT_PCTLMON / pctlmon_fmt / trace_pctlmon :
        "rux", "pctlmon", 110,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:hardlockup — the NMI hard-lockup detector (debug-alignment
    /// GAP 1, nmi-watch lane; the event IS the detector's structured
    /// observation — the human splat goes to the lockless console
    /// because NMI context cannot printk). Emitted once per lockup
    /// episode from NMI context (rate-limited by the episode latch):
    /// kind=0 SPLAT, pid= the interrupted task, a= the frozen
    /// serviced-tick count, b= the elapsed seconds.
    EVENT_HARDLOCKUP / hardlockup_fmt / trace_hardlockup :
        "rux", "hardlockup", 111,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = args[0];
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };

    /// rux:chbracket — the silent-child-hang bracket (childhang lane;
    /// the event IS the gate for the fatal-signal bracket dump). When a
    /// bench-shaped task (comm prefix "lat_") receives SIGTERM/SIGKILL
    /// from userspace, the delivery site dumps the victim's exact
    /// position: task state, trap frame (user rip/rsp/orig_rax), and a
    /// low-fd snapshot with per-pipe readable counts — the byte-level
    /// state of the benchmp control pipes at kill time. Budget lives at
    /// the call site (8/boot); the human splat is serial pr_warn
    /// because the hang windows die with the boot.
    EVENT_CHBRACKET / chbracket_fmt / trace_chbracket :
        "rux", "chbracket", 112,
    print: "\"kind=%s pid=%d a=%#lx b=%#lx\", __print_symbolic(REC->kind, { 0, \"BRACKET\" }), REC->kind, REC->pid, REC->a, REC->b",
    fields: "\tfield:__u32 kind;\toffset:8;\tsize:4;\tsigned:0;\n\
             \tfield:pid_t pid;\toffset:12;\tsize:4;\tsigned:1;\n\
             \tfield:unsigned long a;\toffset:16;\tsize:8;\tsigned:0;\n\
             \tfield:unsigned long b;\toffset:24;\tsize:8;\tsigned:0;\n",
    call (kind: u32, pid: u32, a: u64, b: u64),
    render |args: &[u64; TRACE_ARGS]| {
        let kind = match args[0] {
            0 => "BRACKET",
            _ => "?",
        };
        format!("kind={} pid={} a={:#x} b={:#x}", kind, args[1] as i32, args[2], args[3])
    };
}
/// The trace_marker pseudo-event. NOT in EVENTS on purpose: a marker
/// is not an enable-gated tracepoint (the reference records marker
/// writes whenever tracing is on, with no event switch), so it does
/// not appear in available_events or the events tree. The reference
/// renders the line's FUNCTION column with the writing function's
/// symbol (tracing_mark_write); Rux names the event exactly that.
/// The id is deliberately out of the table's range.
pub static EVENT_TRACE_MARKER: TraceEvent = TraceEvent {
    group: "ftrace",
    name: "tracing_mark_write",
    id: 0xfff,
    print_fmt: "\"%s\", REC->buf",
    fields: "\tfield:char buf[];\toffset:8;\tsize:0;\tsigned:0;\n",
    enabled: AtomicBool::new(true),
    fmt_args: fmt_trace_marker,
};

/// Arm/disarm an event by id (the perf tracepoint-bpf ENABLE/DISABLE
/// coupling). Returns false for an unknown id.
pub fn set_event_enabled_by_id(id: u32, on: bool) -> bool {
    match EVENTS.iter().find(|e| e.id as u32 == id) {
        Some(ev) => {
            ev.enabled.store(on, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

/// Find an event by group and name (static table first, then the
/// dynamic kprobe-created events).
pub fn find_event(group: &str, name: &str) -> Option<&'static TraceEvent> {
    EVENTS
        .iter()
        .find(|e| e.group == group && e.name == name)
        .copied()
        .or_else(|| {
            #[cfg(feature = "debug-active")]
            {
                kprobe_dyn::events()
                    .iter()
                    .find(|e| e.group == group && e.name == name)
                    .copied()
            }
            #[cfg(not(feature = "debug-active"))]
            {
                None
            }
        })
}

// ============================================================================
// The global switch
// ============================================================================

/// The global "tracing_on" switch.
static TRACING_ON: AtomicBool = AtomicBool::new(false);

/// Is tracing enabled globally?
pub fn tracing_on() -> bool {
    TRACING_ON.load(Ordering::Relaxed)
}

/// Turn tracing on or off (the tracefs `tracing_on` file).
pub fn set_tracing_on(on: bool) {
    TRACING_ON.store(on, Ordering::Relaxed);
}

// ============================================================================
// The event pid filter (tracefs `set_event_pid`)
// ============================================================================

/// Capacity of the `set_event_pid` set (the reference grows a list
/// dynamically; a fixed 16-slot table keeps the record path lock-free —
/// every slot is an independent atomic word).
const EVENT_PID_SLOTS: usize = 16;

static EVENT_PIDS: [AtomicU32; EVENT_PID_SLOTS] =
    [const { AtomicU32::new(0) }; EVENT_PID_SLOTS];
static EVENT_PID_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Replace the `set_event_pid` set (the tracefs file write). Pids are
/// stored first, then the count with release — readers that load the
/// count with acquire see a coherent table. Entries beyond the parsed
/// list are zeroed so a shrinking write cannot leave stale matches.
pub fn set_event_pids(pids: &[u32]) {
    for (slot, pid) in EVENT_PIDS.iter().zip(pids.iter()) {
        slot.store(*pid, Ordering::Relaxed);
    }
    for slot in EVENT_PIDS.iter().skip(pids.len()) {
        slot.store(0, Ordering::Relaxed);
    }
    EVENT_PID_COUNT.store(pids.len().min(EVENT_PID_SLOTS), Ordering::Release);
}

/// The current `set_event_pid` set, in write order (the tracefs read).
pub fn event_pids() -> alloc::vec::Vec<u32> {
    let n = EVENT_PID_COUNT.load(Ordering::Acquire).min(EVENT_PID_SLOTS);
    let mut out = alloc::vec::Vec::with_capacity(n);
    for slot in EVENT_PIDS.iter().take(n) {
        out.push(slot.load(Ordering::Relaxed));
    }
    out
}

/// Does the CURRENT task pass the `set_event_pid` filter? Matches the
/// task's tid OR its process tgid: the reference filters on the task
/// pid alone, but the OH hunts write one service tgid expecting the
/// whole process tree (every OS_IPC/OS_FFRT worker shares the tgid) —
/// matching both keeps single-threaded tools identical while making a
/// tgid capture complete. The check is a bounded scan over ≤16 relaxed
/// loads and only runs when a filter is armed (count > 0).
#[inline]
fn event_pid_passes() -> bool {
    let n = EVENT_PID_COUNT.load(Ordering::Acquire);
    if n == 0 {
        return true; // no filter armed — everything passes
    }
    let (tid, tgid) = match crate::sched::current() {
        Some(cur) => (cur.pid() as u32, cur.tgid() as u32),
        None => return false, // no task context (early IRQ) — filtered
    };
    for slot in EVENT_PIDS.iter().take(n) {
        let pid = slot.load(Ordering::Relaxed);
        if pid != 0 && (pid == tid || pid == tgid) {
            return true;
        }
    }
    false
}

// ============================================================================
// The trace options (tracefs `options/` — one boolean file per option)
// ============================================================================

/// One trace option: a boolean with the reference's default.
///
/// Round 1 implements the options the renderer and the ring actually
/// consume; the reference's remaining options (tracer-specific or
/// output-format switches with no counterpart here) are omitted rather
/// than faked — see the migration ledger in the lane TASK.md.
pub struct TraceOption {
    /// The option name (the file name under `options/`).
    pub name: &'static str,
    /// The option's value.
    pub set: AtomicBool,
}

/// context-info — print the trace header (pid/cpu/time columns block).
/// Reference default: on (TRACE_ITER_CONTEXT_INFO in TRACE_DEFAULT_FLAGS).
pub static OPT_CONTEXT_INFO: TraceOption = TraceOption {
    name: "context-info",
    set: AtomicBool::new(true),
};

/// overwrite — overwrite the oldest records when a ring is full. When
/// off, NEW records are dropped instead (counted in per-CPU `stats` as
/// "dropped events", the reference's accounting). Reference default:
/// on (TRACE_ITER_OVERWRITE).
pub static OPT_OVERWRITE: TraceOption = TraceOption {
    name: "overwrite",
    set: AtomicBool::new(true),
};

/// sym-addr — print the raw address after every resolved symbol
/// (` <0xADDR>`, the reference's seq_print_ip_suffix). Reference
/// default: off.
pub static OPT_SYM_ADDR: TraceOption = TraceOption {
    name: "sym-addr",
    set: AtomicBool::new(false),
};

/// sym-offset — print symbols as `name+0xoff/0xsize` instead of the
/// bare name (the reference's trace_seq_print_sym offset argument).
/// Reference default: off.
pub static OPT_SYM_OFFSET: TraceOption = TraceOption {
    name: "sym-offset",
    set: AtomicBool::new(false),
};

/// Every option, in the reference's declaration order.
pub static OPTIONS: &[&TraceOption] = &[
    &OPT_CONTEXT_INFO,
    &OPT_OVERWRITE,
    &OPT_SYM_ADDR,
    &OPT_SYM_OFFSET,
];

/// Look an option up by name.
pub fn find_option(name: &str) -> Option<&'static TraceOption> {
    OPTIONS.iter().find(|o| o.name == name).copied()
}

/// Is an option set?
pub fn option_enabled(option: &TraceOption) -> bool {
    option.set.load(Ordering::Relaxed)
}

// ============================================================================
// The per-CPU ring buffers
// ============================================================================

/// The DEFAULT capacity of one CPU's ring buffer, in records.
///
/// 1024 records x 128 bytes = 128 KiB per CPU. Runtime-adjustable via
/// the tracefs `buffer_size_kb` knob (see `set_buffer_size_kb`); this
/// is the size the rings are allocated with at boot. Divergence note
/// (checked against the reference host's live tracefs, 2026-11-28): a
/// 7.0 host defaults its per-CPU buffer to 1408 KiB; Rux keeps 128 KiB
/// — 2 MiB total heap across MAX_CPUS live + snapshot rings — so the
/// quiet-boot footprint the perf gate measures stays unchanged. The
/// resize knob recovers the reference-scale window on demand.
pub const RING_CAPACITY: usize = 1024;

/// The minimum ring size in KiB (the reference's 2-page floor; live
/// probe: `echo 1 > buffer_size_kb` reads back the page-rounded
/// minimum, 7 on the compressed-buffer reference host).
pub const RING_MIN_KB: usize = 8;

/// The maximum ring size in KiB per buffer. The reference has no fixed
/// maximum — a too-big write fails the allocation and keeps the old
/// size (live probe: `echo 99999999 > buffer_size_kb` keeps the old
/// value). Rux clamps explicitly instead of attempting the allocation:
/// a silent no-op resize reads as a bug, a clamped read-back does not.
pub const RING_MAX_KB: usize = 8192;

/// The tracefs `events/header_page` body: the ring-buffer header format
/// description the reference exposes for its binary page consumers
/// (trace-cmd parses this file to learn the buffer layout). The
/// reference's shape is four `field:` lines over its variable-length
/// sub-buffer page (timestamp / commit / overwrite / data); Rux's ring
/// is a per-CPU FIXED-SLOT ring, so the file describes the actual slot
/// header — every line is generated from the `TraceRecord` layout
/// (`core::mem::offset_of!` / `size_of`, so the description cannot
/// drift from the struct), in the reference's exact line grammar:
/// `\tfield: <type> <name>;\toffset:<o>;\tsize:<s>;\tsigned:<b>;\n`.
///
/// Delta vs the reference (honest, documented): no commit/overwrite
/// split — Rux records are whole-slot writes under the ring's seqlock
/// discipline (INV-TRACERING-2), so there is no partial-commit word to
/// describe; `data` corresponds to the whole fixed 128-byte slot.
pub fn header_page() -> String {
    let mut out = String::with_capacity(512);
    let mut line = |out: &mut String, ty: &str, name: &str, off: usize, size: usize, signed: bool| {
        out.push_str("\tfield: ");
        out.push_str(ty);
        out.push(' ');
        out.push_str(name);
        out.push_str(";\toffset:");
        push_usize(out, off);
        out.push_str(";\tsize:");
        push_usize(out, size);
        out.push_str(";\tsigned:");
        out.push_str(if signed { "1" } else { "0" });
        out.push_str(";\n");
    };
    line(&mut out, "u64", "seq", core::mem::offset_of!(TraceRecord, seq), core::mem::size_of::<u64>(), false);
    line(&mut out, "u64", "timestamp", core::mem::offset_of!(TraceRecord, ts_ns), core::mem::size_of::<u64>(), false);
    line(&mut out, "u32", "pid", core::mem::offset_of!(TraceRecord, pid), core::mem::size_of::<u32>(), false);
    line(&mut out, "u16", "cpu", core::mem::offset_of!(TraceRecord, cpu), core::mem::size_of::<u16>(), false);
    line(&mut out, "u16", "event_id", core::mem::offset_of!(TraceRecord, event_id), core::mem::size_of::<u16>(), false);
    line(&mut out, "char[5]", "flags", core::mem::offset_of!(TraceRecord, flags), 5, false);
    line(&mut out, "char[16]", "comm", core::mem::offset_of!(TraceRecord, comm), 16, false);
    line(&mut out, "u64[10]", "args", core::mem::offset_of!(TraceRecord, args), core::mem::size_of::<[u64; TRACE_ARGS]>(), false);
    out
}

/// Decimal push helper for the header_page lines (no allocation).
fn push_usize(out: &mut String, mut v: usize) {
    let mut buf = [0u8; 20];
    let mut n = 0;
    if v == 0 {
        buf[0] = b'0';
        n = 1;
    }
    while v > 0 {
        buf[n] = b'0' + (v % 10) as u8;
        v /= 10;
        n += 1;
    }
    for i in (0..n).rev() {
        out.push(buf[i] as char);
    }
}

/// One buffer's size in KiB -> capacity in records (TraceRecord is
/// 128 bytes, so exactly 8 records per KiB; the arithmetic below
/// asserts it).
const fn kb_to_records(kb: usize) -> usize {
    kb * 1024 / core::mem::size_of::<TraceRecord>()
}

/// One ring's current size in KiB.
pub fn ring_capacity_kb(ring: &TraceRing) -> usize {
    ring.capacity_kb()
}

/// One recorded event.
#[derive(Clone, Copy)]
pub struct TraceRecord {
    /// The per-CPU sequence number: the recording CPU's own ring
    /// counter, so records from one CPU share one order (ring order)
    /// while records from different CPUs do NOT. Cross-CPU order is
    /// reconstructed at read time by timestamp — the reference's shape
    /// (per-CPU ring buffers sequenced by local_t; `__find_next_entry`
    /// merges by picking the smallest timestamp). A single global
    /// sequence counter would put one shared atomic in every record
    /// path — a cross-CPU serialization point the reference does not
    /// have.
    pub seq: u64,
    /// The timestamp in nanoseconds since boot.
    pub ts_ns: u64,
    /// The recording task's pid.
    pub pid: u32,
    /// The recording CPU.
    pub cpu: u16,
    /// The event id.
    pub event_id: u16,
    /// The five standard flag characters, pre-rendered at record time
    /// (irqs-off, need-resched, hardirq/softirq, preempt-depth,
    /// migrate-disable).
    pub flags: [u8; 5],
    /// The recording task's comm, copied at record time (the reference host saves
    /// comms at record time too — a pid looked up later may be gone
    /// or reused).
    pub comm: [u8; COMM_LEN],
    /// The event's arguments.
    pub args: [u64; TRACE_ARGS],
}

/// One CPU's ring buffer.
///
/// The slot storage is HEAP-allocated (init_buffers / resize) instead
/// of the former static array, so the tracefs `buffer_size_kb` knob
/// can resize it at runtime — the reference's ring_buffer_resize
/// shape. Resize protocol (INV-TRACERING-2, contracts in unsafe.rs):
///
/// - a writer loads (gen, capacity, records) and RE-loads gen after
///   the head hand-out; a gen change means a resize raced the push and
///   the record is DROPPED (counted) — the same class of debug-facility
///   trade save_snapshot documents, here guarding against writing
///   through a stale pointer after the swap;
/// - a resize allocates the new zeroed storage, retires the old
///   pointer ONE DEEP (`retired`), and frees the PREVIOUSLY retired
///   buffer: by the next resize (a manual tracefs action) no writer
///   from the previous transition can still hold the old pointer.
///   The reference frees the old buffer after a grace period
///   (synchronize_rcu in ring_buffer_resize); the retire-one-deep
///   scheme is Rux's lock-free grace.
///
/// Records are CLEARED on resize (head/count reset, fresh zeroed
/// storage) — the reference preserves data on a same-size resize and
/// drops it on re-allocation; the mission line (2026-11-28) accepts
/// cleared contents.
pub struct TraceRing {
    /// The record slots (`capacity` of them valid; the allocation is
    /// exactly `capacity` records), null until init_buffers runs.
    records: AtomicPtr<TraceRecord>,
    /// The live capacity in records — the `buffer_size_kb` knob.
    /// Zero until the buffers are allocated (records are dropped,
    /// counted in dropped_events, in that window).
    capacity: AtomicUsize,
    /// The resize seqlock: even = stable, odd = a resize is between
    /// its stores. Writers validate it around the head hand-out.
    gen: AtomicU64,
    /// The PREVIOUS transition's storage, freed at the next resize
    /// (the one-deep retirement; see the struct doc). Null when none.
    retired: AtomicPtr<TraceRecord>,
    /// Its size in records (the dealloc needs the layout).
    retired_len: AtomicUsize,
    /// The next slot to write.
    pub head: AtomicUsize,
    /// How many records are stored.
    pub count: AtomicUsize,
    /// This CPU's sequence counter (one counter per ring, so recording
    /// on one CPU never writes a cache line another CPU's records
    /// read-modify-write — the reference's local_t sequencing).
    pub seq: AtomicU64,
    /// How many records this CPU has ever attempted (including drops),
    /// never reset — the per-CPU counterpart of the entries-written
    /// total, summed at read time like the reference's
    /// entries+overrun per-CPU stats.
    pub written: AtomicU64,
    /// How many records a trace_pipe reader has consumed (the stats
    /// file's "read events" column).
    pub read_events: AtomicU64,
    /// Records dropped because the ring was full and the `overwrite`
    /// option was off — or because a resize raced the record (the
    /// stats file's "dropped events" column).
    pub dropped_events: AtomicU64,
}

// Send/Sync commitments and the slot-protocol edges (slot/slot_mut)
// for TraceRing live in unsafe.rs (the subsystem's one audited unsafe
// file, INV-TRACERING-1/2).

impl TraceRing {
    const fn new() -> Self {
        Self {
            // Null storage until init_buffers() allocates: the rings
            // carry NO stored-image bytes (the former .bss array is a
            // heap allocation now), and the pre-init window drops
            // records (counted) instead of needing .bss to record in.
            records: AtomicPtr::new(core::ptr::null_mut()),
            capacity: AtomicUsize::new(0),
            gen: AtomicU64::new(0),
            retired: AtomicPtr::new(core::ptr::null_mut()),
            retired_len: AtomicUsize::new(0),
            head: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
            seq: AtomicU64::new(0),
            written: AtomicU64::new(0),
            read_events: AtomicU64::new(0),
            dropped_events: AtomicU64::new(0),
        }
    }

    /// The live capacity in records (0 before init_buffers).
    #[inline]
    fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Acquire)
    }

    /// The live buffer size in KiB (the `buffer_size_kb` read-back).
    fn capacity_kb(&self) -> usize {
        self.capacity() * core::mem::size_of::<TraceRecord>() / 1024
    }

    /// Append a record. With the `overwrite` option on (the reference
    /// default) the oldest record is overwritten when full; with it
    /// off, a full ring DROPS the new record and counts it in
    /// `dropped_events` — the reference's two ring policies.
    ///
    /// INV-TRACERING-2: the (records, capacity) pair is validated
    /// against the resize seqlock (gen) around the head hand-out — a
    /// resize that raced the push turns the record into a counted
    /// drop instead of a write through a swapped-away buffer.
    fn push(&self, record: TraceRecord) {
        // Counted per CPU before the drop check: one attempted record,
        // stored or dropped, one increment (the reference's per-CPU
        // entries counter; summed at read time for the trace header).
        self.written.fetch_add(1, Ordering::Relaxed);
        // The gen/capacity/records triple: all SeqCst so the load set
        // sits in one total order with the resize's stores (the
        // seqlock argument in INV-TRACERING-2). On x86_64 these are
        // plain loads; the enabled-path cost is four cache-hot reads.
        let gen1 = self.gen.load(Ordering::SeqCst);
        let cap = self.capacity.load(Ordering::SeqCst);
        let buf = self.records.load(Ordering::SeqCst);
        if cap == 0 || buf.is_null() {
            // Buffers not yet allocated (pre-init window): the
            // record is dropped, counted like any other drop.
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if !OPT_OVERWRITE.set.load(Ordering::Relaxed)
            && self.count.load(Ordering::Relaxed) >= cap
        {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let idx = self.head.fetch_add(1, Ordering::Relaxed) % cap;
        // The seqlock validate: a resize between gen1 and here moved
        // the buffer under us — drop instead of racing the swap.
        if self.gen.load(Ordering::SeqCst) != gen1 {
            self.dropped_events.fetch_add(1, Ordering::Relaxed);
            return;
        }
        // INV-TRACERING-1/2: the head hand-out owns this slot until
        // the count publishes it, and the gen validation above proves
        // `buf`/`cap` were the live pair (contract named at slot_mut).
        *self.slot_mut(buf, idx) = record;
        let mut count = self.count.load(Ordering::Relaxed);
        while count < cap {
            match self.count.compare_exchange(
                count,
                count + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => count = actual,
            }
        }
    }

    /// Resize to `new_cap` records, clearing the contents (the
    /// reference's re-allocation shape; the mission line accepts
    /// cleared contents). Returns false when the allocation failed —
    /// the old buffer stays live (the reference's too-big-write
    /// behavior: the size is unchanged).
    fn resize(&self, new_cap: usize) -> bool {
        let new_buf = edges::alloc_slots(new_cap);
        if new_buf.is_null() {
            return false;
        }
        let old_cap = self.capacity();
        // Enter the transition (odd gen): every push that validates
        // afterwards drops instead of racing the swap.
        self.gen.fetch_add(1, Ordering::SeqCst);
        self.head.store(0, Ordering::Relaxed);
        self.count.store(0, Ordering::Relaxed);
        self.capacity.store(new_cap, Ordering::SeqCst);
        let old = self.records.swap(new_buf, Ordering::SeqCst);
        // Leave the transition (even gen): writers see a stable pair.
        self.gen.fetch_add(1, Ordering::SeqCst);
        // Free the PREVIOUSLY retired buffer (its writers are two
        // manual resizes gone — the one-deep grace, struct doc), then
        // retire the old buffer for THIS transition.
        let prev = self.retired.swap(old, Ordering::SeqCst);
        let prev_len = self.retired_len.swap(old_cap, Ordering::SeqCst);
        if !prev.is_null() {
            edges::free_slots(prev, prev_len);
        }
        true
    }
}

static RINGS: [TraceRing; crate::config::MAX_CPUS] =
    [const { TraceRing::new() }; crate::config::MAX_CPUS];

/// The SNAPSHOT buffer set — the second ring array behind the tracefs
/// `snapshot` file (the reference's max_buffer). Heap-allocated like
/// the live rings (init_buffers), resized with them.
static SNAPSHOT_RINGS: [TraceRing; crate::config::MAX_CPUS] =
    [const { TraceRing::new() }; crate::config::MAX_CPUS];

/// Allocate the ring storages (live + snapshot sets) at the default
/// size. Called from `files::register()` — before `trace_event=` can
/// arm anything — in process context, where the allocator is up.
///
/// An allocation failure halves the size down to the minimum before
/// giving up; a ring that cannot even hold the minimum stays at
/// capacity 0 (records drop, counted, until a successful resize).
pub fn init_buffers() {
    let mut kb = RING_CAPACITY * core::mem::size_of::<TraceRecord>() / 1024;
    loop {
        let cap = kb_to_records(kb);
        let mut all_ok = true;
        for ring in RINGS.iter().chain(SNAPSHOT_RINGS.iter()) {
            if ring.capacity() > 0 {
                continue;
            }
            if !ring.resize(cap) {
                all_ok = false;
            }
        }
        if all_ok || kb <= RING_MIN_KB {
            if !all_ok {
                crate::pr_warn!(
                    "[trace] ring allocation failed; rings stay disabled until a buffer_size_kb write\n"
                );
            }
            break;
        }
        kb = (kb / 2).max(RING_MIN_KB);
    }
}

/// The live buffer size in KiB (the `buffer_size_kb` read-back): the
/// reference reports the global buffer's size — cpu0's ring here; the
/// per_cpu/cpuN files report their own ring.
pub fn buffer_size_kb() -> usize {
    RINGS
        .first()
        .map(ring_capacity_kb)
        .unwrap_or(0)
}

/// One CPU's ring size in KiB (the per_cpu/cpuN/buffer_size_kb
/// read-back).
pub fn ring_kb_cpu(cpu: usize) -> usize {
    RINGS.get(cpu).map(ring_capacity_kb).unwrap_or(0)
}

/// Set the buffer size (KiB) for EVERY ring (live + snapshot sets) —
/// the global `buffer_size_kb` write. Returns 0, or EINVAL below the
/// floor (the reference rejects 0; its sub-minimum writes clamp up,
/// and so does this — but a 0 write is a request to disable, which
/// the reference refuses too), or ENOMEM when the allocation failed
/// (rings keep their old size, the reference's too-big behavior).
pub fn set_buffer_size_kb(kb: usize) -> i32 {
    if kb == 0 {
        return crate::errno::Errno::InvalidArgument.as_neg_i32();
    }
    let kb = kb.clamp(RING_MIN_KB, RING_MAX_KB);
    let cap = kb_to_records(kb);
    for ring in RINGS.iter().chain(SNAPSHOT_RINGS.iter()) {
        if !ring.resize(cap) {
            return crate::errno::Errno::OutOfMemory.as_neg_i32();
        }
    }
    0
}

/// Set ONE CPU's buffer size (KiB) — the per_cpu/cpuN/buffer_size_kb
/// write. The snapshot twin keeps the old size (a per-CPU resize is
/// a targeted drill action; the swap pair's window difference is the
/// documented per-CPU divergence). Same error contract as the global.
pub fn set_buffer_size_kb_cpu(cpu: usize, kb: usize) -> i32 {
    if kb == 0 || cpu >= RINGS.len() {
        return crate::errno::Errno::InvalidArgument.as_neg_i32();
    }
    let kb = kb.clamp(RING_MIN_KB, RING_MAX_KB);
    if !RINGS[cpu].resize(kb_to_records(kb)) {
        return crate::errno::Errno::OutOfMemory.as_neg_i32();
    }
    0
}

/// The total number of records ever written (every CPU's attempted
/// count summed at read time — the reference has no global counter
/// either; its entries-written total is the sum of per-CPU stats).
pub fn records_written() -> u64 {
    RINGS
        .iter()
        .map(|r| r.written.load(Ordering::Relaxed))
        .sum()
}

/// The number of records currently buffered.
pub fn records_buffered() -> usize {
    RINGS
        .iter()
        .map(|r| r.count.load(Ordering::Relaxed).min(r.capacity()))
        .sum()
}

/// Render the five flag characters (render_flags below).
fn render_flags() -> [u8; 5] {
    let mut out = [b'.'; 5];
    // 1: irqs-off — 'd' when the interrupt flag is clear, exactly the
    // condition the reference reports (a sched_switch line reads d..1. or
    // d..2. because __schedule runs with irqs off; a syscall line
    // reads ...).
    if !crate::arch::cpu::get_interrupts_state() {
        out[0] = b'd';
    }
    // 2: need-resched — cleared before the switch is recorded;
    // Rux clears it the same way at __schedule entry, so '.'.
    // 3: hardirq/softirq.
    if crate::interrupt::preempt::in_irq() {
        out[2] = b'h';
    } else if crate::interrupt::preempt::in_softirq() {
        out[2] = b's';
    }
    // 4: preempt-depth (the low nibble of the count, as a digit).
    let depth = crate::interrupt::preempt::preempt_count() & 0xf;
    if (1..=9).contains(&depth) {
        out[3] = b'0' + depth as u8;
    }
    // 5: migrate-disable — Rux does not migrate-disable; always '.'.
    out
}

/// Record an event on the current CPU.
///
/// `record` re-checks the event switch and the `tracing_on` master (a
/// call site that already called `armed()` pays one extra relaxed load
/// of a now-cache-hot word; an event that is armed while tracing is
/// off marshals its arguments and is dropped here — the reference's
/// ring_buffer_lock_reserve behaves the same).
pub fn record(event: &TraceEvent, args: [u64; TRACE_ARGS]) -> bool {
    if !event.armed() {
        return false;
    }
    // eBPF tracepoint programs fire independent of tracing_on (the
    // reference's perf-attached progs don't consult the ring gate);
    // one relaxed load per record — record only runs for armed events,
    // already the slow path. The hook is allocation-free
    // (bpf::tp::INV-BPF-NOALLOC-1) so allocator-internal events
    // (kmem:kmalloc) cannot re-enter the allocator through it.
    if crate::bpf::tp::TP_ANY.load(Ordering::Relaxed) {
        let pid = crate::sched::current().map(|t| t.pid() as u32).unwrap_or(0);
        crate::bpf::tp::tp_fire(event.id as u32, &args, pid);
    }
    if !TRACING_ON.load(Ordering::Relaxed) {
        return false;
    }
    // set_event_pid: one acquire load when a filter is armed; a single
    // relaxed zero-load when not (the common case).
    if !event_pid_passes() {
        return false;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= crate::config::MAX_CPUS {
        return false;
    }
    // Copy the comm at record time (pid lookup later could hit a
    // recycled pid). The idle task's comm is empty; the reference names it
    // swapper/N in the sched_switch arguments and <idle> in the
    // TASK-PID column — the renderer handles the column name.
    let mut comm = [0u8; COMM_LEN];
    let mut pid = 0u32;
    if let Some(cur) = crate::sched::current() {
        comm = *cur.comm();
        pid = cur.pid() as u32;
    }
    let ring = &RINGS[cpu];
    // Per-CPU sequencing: this CPU's ring counter, not a global one —
    // the fetch only moves this ring's line (the reference's local_t
    // per-buffer sequencing). The ts_ns below is the cross-CPU merge
    // key at read time.
    let seq = ring.seq.fetch_add(1, Ordering::Relaxed);
    ring.push(TraceRecord {
        seq,
        ts_ns: crate::drivers::timer::monotonic_ns_since_boot(),
        pid,
        cpu: cpu as u16,
        event_id: event.id,
        flags: render_flags(),
        comm,
        args,
    });
    true
}

/// Drop every buffered record (the tracefs `trace` file accepts a
/// write to clear the buffer).
pub fn clear() {
    for ring in RINGS.iter() {
        ring.head.store(0, Ordering::Relaxed);
        ring.count.store(0, Ordering::Relaxed);
    }
}

/// Drop one CPU's buffered records (per_cpu/cpuN/trace's write).
pub fn clear_cpu(cpu: usize) {
    if cpu < RINGS.len() {
        RINGS[cpu].head.store(0, Ordering::Relaxed);
        RINGS[cpu].count.store(0, Ordering::Relaxed);
    }
}

/// Record a trace_marker write (the write-only tracefs file): markers
/// are gated by tracing_on alone, never by an event switch — the
/// reference's marker path has no enable file. The text is capped at
/// what the argument slots carry (80 bytes).
pub fn record_marker(text: &[u8]) -> bool {
    if !TRACING_ON.load(Ordering::Relaxed) {
        return false;
    }
    let cpu = crate::arch::cpu_id() as usize;
    if cpu >= crate::config::MAX_CPUS {
        return false;
    }
    let bytes = &text[..text.len().min(TRACE_ARGS * 8)];
    let mut args = [0u64; TRACE_ARGS];
    for (i, word) in args.iter_mut().enumerate() {
        let off = i * 8;
        if off >= bytes.len() {
            break;
        }
        let end = (off + 8).min(bytes.len());
        let mut chunk = [0u8; 8];
        chunk[..end - off].copy_from_slice(&bytes[off..end]);
        *word = u64::from_le_bytes(chunk);
    }
    record(&EVENT_TRACE_MARKER, args)
}

/// Merge the per-CPU record streams into read order, by timestamp —
/// the reference's `__find_next_entry`: the reader walks every CPU's
/// buffer and picks the pending entry with the smallest timestamp;
/// per-CPU order is the buffer's own ring order. `collect_ring` feeds
/// this Vec grouped by CPU (cpu 0's records first, each CPU's in ring
/// order), and `sort_by_key` is stable, so timestamp ties keep the
/// same tie-break the reference's pick loop produces (lowest CPU
/// first, and within a CPU the ring order). There is no global
/// sequence number to sort by: records from different CPUs are only
/// ordered by their timestamps at merge time.
fn merge_by_timestamp(out: &mut [TraceRecord]) {
    out.sort_by_key(|r| r.ts_ns);
}

/// The records of every CPU, merged by timestamp, without consuming
/// them (the `trace` file).
pub fn snapshot() -> Vec<TraceRecord> {
    let mut out: Vec<TraceRecord> = Vec::new();
    for ring in RINGS.iter() {
        collect_ring(ring, &mut out);
    }
    merge_by_timestamp(&mut out);
    out
}

/// Take and consume the buffered records (the `trace_pipe` file: a
/// read spools the records out of the buffer).
pub fn drain() -> Vec<TraceRecord> {
    let mut out: Vec<TraceRecord> = Vec::new();
    for ring in RINGS.iter() {
        let taken = collect_ring(ring, &mut out) as u64;
        // Consume: a racing writer may land one record into the slots
        // we just read; it is dropped with the reset — the same
        // spool-and-reset contract the reference host's pipe reader has.
        ring.head.store(0, Ordering::Release);
        ring.count.store(0, Ordering::Release);
        ring.read_events.fetch_add(taken, Ordering::Relaxed);
    }
    merge_by_timestamp(&mut out);
    out
}

/// One CPU's buffered records, unconsumed (per_cpu/cpuN/trace).
pub fn snapshot_cpu(cpu: usize) -> Vec<TraceRecord> {
    let mut out: Vec<TraceRecord> = Vec::new();
    if cpu < RINGS.len() {
        collect_ring(&RINGS[cpu], &mut out);
    }
    out
}

/// Take and consume one CPU's records (per_cpu/cpuN/trace_pipe).
pub fn drain_cpu(cpu: usize) -> Vec<TraceRecord> {
    let mut out: Vec<TraceRecord> = Vec::new();
    if cpu < RINGS.len() {
        let ring = &RINGS[cpu];
        collect_ring(ring, &mut out);
        ring.head.store(0, Ordering::Release);
        ring.count.store(0, Ordering::Release);
        ring.read_events
            .fetch_add(out.len() as u64, Ordering::Relaxed);
    }
    out
}

// ============================================================================
// The snapshot buffer (the tracefs `snapshot` file — the reference's
// max_buffer: a write of 1 swaps it with the live buffer, a read shows
// the saved records like `trace` does)
// ============================================================================

/// Save the live buffer into the snapshot set and restart the live
/// buffer — the reference's `echo 1 > snapshot` (buffer swap + reset of
/// the new current buffer): afterwards `snapshot` reads the old trace
/// and `trace` restarts empty. Debug-facility trade (documented, same
/// class as drain's): the reference excludes writers with the per-CPU
/// max_lock; a lock on this ring would sit in record()'s path, so the
/// copy runs lock-free — head/count are read BEFORE the record copy
/// (a writer landing in between drops out of the saved window instead
/// of tearing into it), and a record racing the copy may be missed.
pub fn save_snapshot() {
    // One save at a time: a second concurrent save (two writers to the
    // same tracefs file) just returns — the copy below writes the spare
    // slots through raw pointers, and exclusive ownership is what makes
    // that not a same-address race.
    static SAVING: AtomicBool = AtomicBool::new(false);
    if SAVING
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    for (ring, spare) in RINGS.iter().zip(SNAPSHOT_RINGS.iter()) {
        let cap = ring.capacity();
        let spare_cap = spare.capacity();
        if cap == 0 || spare_cap == 0 {
            // Unallocated ring (init_buffers failed) has no window.
            continue;
        }
        let count = ring.count.load(Ordering::Acquire).min(cap);
        let head = ring.head.load(Ordering::Acquire);
        // The copy: same-capacity rings take the plain whole-array
        // element copy (the saved head/count keep the same window
        // semantics as the live ring). A size-divergent pair (a
        // per_cpu/buffer_size_kb resize) repacks the logical window
        // from slot 0 — a snapshot's ring layout is private, only the
        // record sequence matters.
        //
        // SAFETY: SAVING above excludes a concurrent save, so this
        // thread owns every spare slot — the same discipline
        // TraceRing::push relies on for its own slot writes.
        let src = ring.buffer();
        let dst = spare.buffer();
        if spare_cap == cap {
            for i in 0..cap {
                *spare.slot_mut(dst, i) = *ring.slot(src, i);
            }
            spare.head.store(head, Ordering::Release);
            spare.count.store(count, Ordering::Release);
        } else {
            let start = (head + cap - count) % cap;
            let n = count.min(spare_cap);
            for i in 0..n {
                *spare.slot_mut(dst, i) = *ring.slot(src, (start + i) % cap);
            }
            spare.head.store(n, Ordering::Release);
            spare.count.store(n, Ordering::Release);
        }
        spare
            .read_events
            .store(ring.read_events.load(Ordering::Relaxed), Ordering::Relaxed);
        spare.dropped_events.store(
            ring.dropped_events.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        // Restart the live ring.
        ring.head.store(0, Ordering::Release);
        ring.count.store(0, Ordering::Release);
    }
    SAVING.store(false, Ordering::Release);
}

/// Clear the snapshot set — the reference's `echo 0 > snapshot`.
pub fn clear_snapshot() {
    for spare in SNAPSHOT_RINGS.iter() {
        spare.head.store(0, Ordering::Release);
        spare.count.store(0, Ordering::Release);
    }
}

/// The snapshot set's records, every CPU merged by timestamp (the
/// `snapshot` file's read side).
pub fn snapshot_records() -> Vec<TraceRecord> {
    let mut out: Vec<TraceRecord> = Vec::new();
    for spare in SNAPSHOT_RINGS.iter() {
        collect_ring(spare, &mut out);
    }
    merge_by_timestamp(&mut out);
    out
}

/// Render the snapshot buffer the way `trace` renders the live one
/// (header with the snapshot set's own counts + every saved record).
pub fn render_snapshot() -> String {
    let mut out = String::new();
    if option_enabled(&OPT_CONTEXT_INFO) {
        let buffered: usize = SNAPSHOT_RINGS
            .iter()
            .map(|r| r.count.load(Ordering::Acquire).min(r.capacity()))
            .sum();
        let written: u64 = SNAPSHOT_RINGS
            .iter()
            .map(|r| r.head.load(Ordering::Acquire) as u64)
            .sum();
        out.push_str("# tracer: nop\n");
        out.push_str("#\n");
        out.push_str(&format!(
            "# entries-in-buffer/entries-written: {}/{}   #P:{}\n",
            buffered,
            written,
            crate::arch::smp::num_started_cpus().min(crate::config::MAX_CPUS)
        ));
        out.push_str("#\n");
        out.push_str("#                                _-----=> irqs-off/BH-disabled\n");
        out.push_str("#                               / _----=> need-resched\n");
        out.push_str("#                              | / _---=> hardirq/softirq\n");
        out.push_str("#                              || / _--=> preempt-depth\n");
        out.push_str("#                              ||| / _-=> migrate-disable\n");
        out.push_str("#                              |||| /     delay\n");
        out.push_str("#           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION\n");
        out.push_str("#              | |         |   |||||     |         |\n");
    }
    for record in snapshot_records().iter() {
        out.push_str(&render_record(record));
    }
    out
}

/// The per_cpu/cpuN/stats file text, in the reference's eight-field
/// shape. Mapping: entries = buffered count; overrun = records
/// overwritten by newer ones (pushes minus live count); commit
/// overrun = 0 (no commit-overrun concept in this ring); bytes =
/// entries x the fixed record size; oldest event ts / now ts in the
/// reference's seconds.6-digit shape; dropped events = 0 (nothing but
/// overwrites drops records here); read events = the pipe readers'
/// consumption.
pub fn cpu_stats(cpu: usize) -> String {
    if cpu >= RINGS.len() {
        return String::new();
    }
    let ring = &RINGS[cpu];
    let cap = ring.capacity();
    let count = ring.count.load(Ordering::Acquire).min(cap);
    let head = ring.head.load(Ordering::Acquire);
    let overrun = head.saturating_sub(count);
    let record_bytes = core::mem::size_of::<TraceRecord>();
    let start = (head + cap - count) % cap.max(1);
    let buf = ring.buffer();
    let oldest = (0..count)
        .map(|i| ring.slot(buf, (start + i) % cap).ts_ns)
        .min()
        .unwrap_or(0);
    let now = crate::drivers::timer::monotonic_ns_since_boot();
    let secs = |ns: u64| format!("{}.{:06}", ns / 1_000_000_000, (ns % 1_000_000_000) / 1000);
    format!(
        "entries: {}\noverrun: {}\ncommit overrun: 0\nbytes: {}\noldest event ts: {}\nnow ts: {}\ndropped events: {}\nread events: {}\n",
        count,
        overrun,
        count * record_bytes,
        secs(oldest),
        secs(now),
        ring.dropped_events.load(Ordering::Relaxed),
        ring.read_events.load(Ordering::Relaxed),
    )
}

/// Copy one ring's live records out in ring order; returns how many
/// were taken.
fn collect_ring(ring: &TraceRing, out: &mut Vec<TraceRecord>) -> usize {
    let cap = ring.capacity();
    let count = ring.count.load(Ordering::Acquire).min(cap);
    let head = ring.head.load(Ordering::Acquire);
    let start = (head + cap - count) % cap.max(1);
    let buf = ring.buffer();
    for i in 0..count {
        out.push(*ring.slot(buf, (start + i) % cap));
    }
    count
}

// ============================================================================
// The text renderer
// ============================================================================

/// The trace-file header, byte-for-byte the live reference host's (7.0
/// host; older kernels say "irqs-off" where this one says
/// "irqs-off/BH-disabled").
fn trace_header() -> String {
    let mut out = String::new();
    out.push_str("# tracer: nop\n");
    out.push_str("#\n");
    out.push_str(&format!(
        "# entries-in-buffer/entries-written: {}/{}   #P:{}\n",
        records_buffered(),
        records_written(),
        crate::arch::smp::num_started_cpus().min(crate::config::MAX_CPUS)
    ));
    out.push_str("#\n");
    out.push_str("#                                _-----=> irqs-off/BH-disabled\n");
    out.push_str("#                               / _----=> need-resched\n");
    out.push_str("#                              | / _---=> hardirq/softirq\n");
    out.push_str("#                              || / _--=> preempt-depth\n");
    out.push_str("#                              ||| / _-=> migrate-disable\n");
    out.push_str("#                              |||| /     delay\n");
    out.push_str("#           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION\n");
    out.push_str("#              | |         |   |||||     |         |\n");
    out
}

/// One record line, the reference host's `%16s-%-7d [%03d] %c%c%c%c%c %5lu.%06lu:
/// %s: %s` shape.
fn render_record(record: &TraceRecord) -> String {
    let event = if record.event_id == EVENT_TRACE_MARKER.id {
        Some(&EVENT_TRACE_MARKER)
    } else {
        EVENTS.iter().find(|e| e.id == record.event_id).copied()
    }
    .or_else(|| {
        // Dynamic (kprobe-created) events + the ftrace pseudo-events
        // (debug builds only).
        #[cfg(feature = "debug-active")]
        {
            crate::trace::kprobe_dyn::event_by_id(record.event_id)
                .or_else(|| crate::trace::ftrace::event_by_id(record.event_id))
        }
        #[cfg(not(feature = "debug-active"))]
        {
            None
        }
    });
    let Some(event) = event else {
        return String::new();
    };
    // The ftrace function/function_graph tracers render their own line
    // shapes (the reference's `func <- caller` / graph tree forms —
    // NOT the `name: args` event shape).
    #[cfg(feature = "debug-active")]
    if crate::trace::ftrace::owns(record.event_id) {
        return crate::trace::ftrace::render_record(record);
    }
    // The dynamic kprobe events render `(sym) name=val ...` off their
    // probe spec (dyn_fmt is a placeholder — the spec lives on the
    // probe entry).
    #[cfg(feature = "debug-active")]
    if record.event_id >= crate::trace::kprobe::DYN_ID_BASE {
        return crate::trace::kprobe::render_record(event, &record.args);
    }
    // The TASK-PID column: 16-wide right-aligned comm (the idle task
    // shows <idle>), '-', 7-wide left-aligned pid.
    let comm = if record.pid == 0 {
        "<idle>".to_string()
    } else {
        let end = record
            .comm
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(COMM_LEN);
        String::from_utf8_lossy(&record.comm[..end]).into_owned()
    };
    format!(
        "{comm:>16}-{pid:<7} [{cpu:03}] {flags} {sec:5}.{usec:06}: {name}: {args}\n",
        comm = comm,
        pid = record.pid,
        cpu = record.cpu,
        flags = core::str::from_utf8(&record.flags).unwrap_or("....."),
        sec = record.ts_ns / 1_000_000_000,
        usec = (record.ts_ns % 1_000_000_000) / 1000,
        name = event.name,
        args = (event.fmt_args)(&record.args),
    )
}

/// Render the buffered records the way the reference host's `trace` file does
/// (header + every record; the `context-info` option off drops the
/// header, the reference's TRACE_ITER_CONTEXT_INFO). The `trace_pipe`
/// reader uses `render_pipe`, which has no header.
pub fn render_trace() -> String {
    let mut out = String::new();
    if option_enabled(&OPT_CONTEXT_INFO) {
        out.push_str(&trace_header());
    }
    for record in snapshot().iter() {
        out.push_str(&render_record(record));
    }
    out
}

/// Render and consume, the `trace_pipe` way (records only, no header).
pub fn render_pipe() -> String {
    let mut out = String::new();
    for record in drain().iter() {
        out.push_str(&render_record(record));
    }
    out
}

/// per_cpu/cpuN/trace: the same header shape with that CPU's counts,
/// then that CPU's records only (the `context-info` option drops the
/// header here too).
pub fn render_trace_cpu(cpu: usize) -> String {
    let mut out = String::new();
    if cpu < RINGS.len() {
        if option_enabled(&OPT_CONTEXT_INFO) {
            let ring = &RINGS[cpu];
            let count = ring.count.load(Ordering::Acquire).min(ring.capacity());
            let written = ring.head.load(Ordering::Acquire);
            out.push_str("# tracer: nop\n");
            out.push_str("#\n");
            out.push_str(&format!(
                "# entries-in-buffer/entries-written: {}/{}   #P:{}\n",
                count,
                written,
                crate::arch::smp::num_started_cpus().min(crate::config::MAX_CPUS)
            ));
            out.push_str("#\n");
            out.push_str("#                                _-----=> irqs-off/BH-disabled\n");
            out.push_str("#                               / _----=> need-resched\n");
            out.push_str("#                              | / _---=> hardirq/softirq\n");
            out.push_str("#                              || / _--=> preempt-depth\n");
            out.push_str("#                              ||| / _-=> migrate-disable\n");
            out.push_str("#                              |||| /     delay\n");
            out.push_str("#           TASK-PID     CPU#  |||||  TIMESTAMP  FUNCTION\n");
            out.push_str("#              | |         |   |||||     |         |\n");
        }
        for record in snapshot_cpu(cpu).iter() {
            out.push_str(&render_record(record));
        }
    }
    out
}

/// per_cpu/cpuN/trace_pipe: consume that CPU's records, no header.
pub fn render_pipe_cpu(cpu: usize) -> String {
    let mut out = String::new();
    for record in drain_cpu(cpu).iter() {
        out.push_str(&render_record(record));
    }
    out
}

// ============================================================================
// The argument formatters
// ============================================================================

/// A comm carried in two argument slots back to bytes.
fn comm_from_words(lo: u64, hi: u64) -> [u8; COMM_LEN] {
    let mut out = [0u8; COMM_LEN];
    out[..8].copy_from_slice(&lo.to_le_bytes());
    out[8..].copy_from_slice(&hi.to_le_bytes());
    out
}

/// A comm as two little-endian words (the mirror of comm_from_words).
pub fn comm_to_words(comm: &[u8; COMM_LEN]) -> [u64; 2] {
    let mut lo = [0u8; 8];
    let mut hi = [0u8; 8];
    lo.copy_from_slice(&comm[..8]);
    hi.copy_from_slice(&comm[8..]);
    [u64::from_le_bytes(lo), u64::from_le_bytes(hi)]
}

/// The sched_switch prev_state letters — the reference host's __print_flags table
/// masked to the task-state bits ({1,S},{2,D},{4,T},{8,t},{0x10,X},
/// {0x20,Z},{0x40,P},{0x80,I}), "R" when no bit is set.
fn task_state_str(bits: u64) -> String {
    const LETTERS: [(u64, &str); 8] = [
        (0x1, "S"),
        (0x2, "D"),
        (0x4, "T"),
        (0x8, "t"),
        (0x10, "X"),
        (0x20, "Z"),
        (0x40, "P"),
        (0x80, "I"),
    ];
    let masked = bits & 0xff;
    let mut parts: Vec<&str> = Vec::new();
    for (bit, letter) in LETTERS.iter() {
        if masked & bit != 0 {
            parts.push(letter);
        }
    }
    if parts.is_empty() {
        "R".to_string()
    } else {
        parts.join("|")
    }
}

/// The one-slot ASCII tag packed by `PackArg for &str` back to text (the
/// rwbs column of the block events).
fn ascii_from_word(word: u64) -> String {
    let bytes = word.to_le_bytes();
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// The ioprio class name — the reference's __print_symbolic table over
/// the class bits (IOPRIO_CLASS_NONE..INVALID); a value outside the
/// table prints as hex, exactly as __print_symbolic does.
fn ioprio_class(ioprio: u16) -> String {
    match (ioprio >> 13) & 7 {
        0 => "none".to_string(),
        1 => "rt".to_string(),
        2 => "be".to_string(),
        3 => "idle".to_string(),
        4 => "invalid".to_string(),
        v => format!("{:#x}", v),
    }
}

/// sched_waking / sched_wakeup / sched_wakeup_new share one field set:
/// comm (two slots), pid, prio, target_cpu.
fn fmt_sched_wakeup(args: &[u64; TRACE_ARGS]) -> String {
    let comm = comm_from_words(args[0], args[1]);
    let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
    format!(
        "comm={} pid={} prio={} target_cpu={:03}",
        String::from_utf8_lossy(&comm[..end]),
        args[2] as u32,
        args[3] as i32,
        args[4] as i32,
    )
}

/// sched_process_fork: parent comm (two slots), parent pid, child comm
/// (two slots), child pid.
fn fmt_sched_process_fork(args: &[u64; TRACE_ARGS]) -> String {
    let comm = |bytes: &[u8; COMM_LEN]| -> String {
        let end = bytes.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    };
    let parent = comm_from_words(args[0], args[1]);
    let child = comm_from_words(args[3], args[4]);
    format!(
        "comm={} pid={} child_comm={} child_pid={}",
        comm(&parent),
        args[2] as u32,
        comm(&child),
        args[5] as u32,
    )
}

/// sched_process_exit: comm (two slots), pid, prio, group_dead.
fn fmt_sched_process_exit(args: &[u64; TRACE_ARGS]) -> String {
    let comm = comm_from_words(args[0], args[1]);
    let end = comm.iter().position(|&b| b == 0).unwrap_or(COMM_LEN);
    format!(
        "comm={} pid={} prio={} group_dead={}",
        String::from_utf8_lossy(&comm[..end]),
        args[2] as u32,
        args[3] as i32,
        if args[4] != 0 { "true" } else { "false" },
    )
}

/// The trace_marker record's text: the argument slots unpacked back
/// to bytes (the marker writes zero-fill the tail).
fn fmt_trace_marker(args: &[u64; TRACE_ARGS]) -> String {
    let mut bytes = [0u8; TRACE_ARGS * 8];
    for (i, word) in args.iter().enumerate() {
        bytes[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
    }
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// `%ps`/`%pS` rendering — the reference's trace_seq_print_sym +
/// seq_print_ip_suffix exactly: `sym-offset` picks `name+0xoff/0xsize`
/// vs the bare name, `sym-addr` appends ` <0xADDR>`, and an unknown
/// address falls back to `0x%08lx`-style raw hex. Shared by the
/// page_fault pair and the kmem origin column.
pub fn ps_render(addr: u64) -> String {
    let sym_offset = option_enabled(&OPT_SYM_OFFSET);
    let sym_addr = option_enabled(&OPT_SYM_ADDR);
    let mut out = match crate::debug::ksyms::lookup(addr) {
        Some((name, sym, size)) => {
            if sym_offset {
                if size > 0 {
                    format!("{}+0x{:x}/0x{:x}", name, addr - sym, size)
                } else {
                    format!("{}+0x{:x}", name, addr - sym)
                }
            } else {
                format!("{}", name)
            }
        }
        // No symbol covers the address: the reference prints the
        // raw value (0x%08lx / IP_FMT).
        None => format!("0x{:016x}", addr),
    };
    if sym_addr {
        out.push_str(&format!(" <0x{:016x}>", addr));
    }
    out
}

/// page_fault_user / page_fault_kernel: address, ip, error_code.
fn fmt_page_fault(args: &[u64; TRACE_ARGS]) -> String {
    format!(
        "address={} ip={} error_code=0x{:x}",
        ps_render(args[0]),
        ps_render(args[1]),
        args[2]
    )
}

/// gfp_flags rendered the print fmt's way — the reference's
/// show_gfp_flags: 0 is "none", otherwise the __print_flags walk over
/// the composite-first table (a name prints when its mask is fully
/// present, its bits clear, leftover bits append as hex — the exact
/// iteration include/linux/trace_events.h generates). The table's
/// order is the blob's order in the kmalloc format capture; the masks
/// are the reference gfp_types.h compositions (x86_64 bit layout,
/// which the sites carry: they translate Rux's private GfpFlags onto
/// these values).
pub fn gfp_flags_text(gfp: u64) -> String {
    /// The {mask, name} pairs in the reference's order.
    const FLAGS: &[(u64, &str)] = &[
        (0x140cca, "GFP_TRANSHUGE"),
        (0x14088a, "GFP_TRANSHUGE_LIGHT"),
        (0x100cca, "GFP_HIGHUSER_MOVABLE"),
        (0x100cc2, "GFP_HIGHUSER"),
        (0x100cc0, "GFP_USER"),
        (0x400cc0, "GFP_KERNEL_ACCOUNT"),
        (0xcc0, "GFP_KERNEL"),
        (0xc40, "GFP_NOFS"),
        (0x820, "GFP_ATOMIC"),
        (0xc00, "GFP_NOIO"),
        (0x800, "GFP_NOWAIT"),
        (0x1, "GFP_DMA"),
        (0x4, "GFP_DMA32"),
        (0xc00, "__GFP_RECLAIM"),
        (0x1, "__GFP_DMA"),
        (0x2, "__GFP_HIGHMEM"),
        (0x4, "__GFP_DMA32"),
        (0x8, "__GFP_MOVABLE"),
        (0x10, "__GFP_RECLAIMABLE"),
        (0x20, "__GFP_HIGH"),
        (0x40, "__GFP_IO"),
        (0x80, "__GFP_FS"),
        (0x100, "__GFP_ZERO"),
        (0x400, "__GFP_DIRECT_RECLAIM"),
        (0x800, "__GFP_KSWAPD_RECLAIM"),
        (0x1000, "__GFP_WRITE"),
        (0x2000, "__GFP_NOWARN"),
        (0x4000, "__GFP_RETRY_MAYFAIL"),
        (0x8000, "__GFP_NOFAIL"),
        (0x10000, "__GFP_NORETRY"),
        (0x20000, "__GFP_MEMALLOC"),
        (0x40000, "__GFP_COMP"),
        (0x80000, "__GFP_NOMEMALLOC"),
        (0x100000, "__GFP_HARDWALL"),
        (0x200000, "__GFP_THISNODE"),
        (0x400000, "__GFP_ACCOUNT"),
        (0x800000, "__GFP_ZEROTAGS"),
        (0x1000000, "__GFP_NO_OBJ_EXT"),
    ];
    if gfp == 0 {
        return "none".into();
    }
    let mut val = gfp;
    let mut out = String::new();
    for &(mask, name) in FLAGS {
        if val & mask == mask {
            if !out.is_empty() {
                out.push('|');
            }
            out.push_str(name);
            val &= !mask;
        }
    }
    if val != 0 {
        if !out.is_empty() {
            out.push('|');
        }
        out.push_str(&format!("0x{:x}", val));
    }
    out
}

/// The __print_flags walk shared by every flag table below (and by
/// gfp_flags_text above): iterate the {mask, name} pairs in order,
/// print every fully-matched mask, consume it, and suffix any leftover
/// bits as hex — fs/trace_output.c flags_str exactly. A zero input
/// renders the empty string (the reference's __print_flags of 0).
fn print_flags_walk(value: u64, delim: &str, table: &[(u64, &str)]) -> String {
    let mut val = value;
    let mut out = String::new();
    for &(mask, name) in table {
        if val & mask == mask {
            if !out.is_empty() {
                out.push_str(delim);
            }
            out.push_str(name);
            val &= !mask;
        }
    }
    if val != 0 {
        if !out.is_empty() {
            out.push_str(delim);
        }
        out.push_str(&format!("0x{:x}", val));
    }
    out
}

/// show_map_flags — the EXT4_GET_BLOCKS_* table of the ext4
/// map_blocks pair, values as TRACE_DEFINE_ENUM resolves them in the
/// live format file.
fn map_flags_text(flags: u64) -> String {
    const FLAGS: &[(u64, &str)] = &[
        (0x1, "CREATE"),
        (0x2, "UNWRIT"),
        (0x4, "DELALLOC"),
        (0x8, "SPLIT_NOMERGE"),
        (0x10, "CONVERT"),
        (0x20, "METADATA_NOFAIL"),
        (0x40, "NO_NORMALIZE"),
        (0x100, "CONVERT_UNWRITTEN"),
        (0x200, "ZERO"),
        (0x400, "IO_SUBMIT"),
        (0x40000000, "EX_NOCACHE"),
    ];
    print_flags_walk(flags, "|", FLAGS)
}

/// show_mflags — the EXT4_MAP_* table (N new / M mapped / U unwritten /
/// B boundary), bit values from the reference's BH_* enumeration;
/// concatenated with no delimiter, as show_mflags prints them.
fn mflags_text(mflags: u64) -> String {
    const FLAGS: &[(u64, &str)] = &[
        (0x20, "N"),
        (0x10, "M"),
        (0x800, "U"),
        (0x200, "B"),
    ];
    print_flags_walk(mflags, "", FLAGS)
}

/// show_free_flags — the EXT4_FREE_BLOCKS_* table of ext4_free_blocks.
fn free_flags_text(flags: u32) -> String {
    const FLAGS: &[(u64, &str)] = &[
        (0x1, "METADATA"),
        (0x2, "FORGET"),
        (0x4, "VALIDATED"),
        (0x8, "NO_QUOTA"),
        (0x10, "1ST_CLUSTER"),
        (0x20, "LAST_CLUSTER"),
    ];
    print_flags_walk(flags as u64, "|", FLAGS)
}

/// Pick the kmalloc/kfree `call_site` out of a frame walk done at the
/// GlobalAlloc boundary: the first frame ABOVE the allocation plumbing.
/// The reference's `_RET_IP_` names the caller of kmalloc — which is
/// inline at the interesting site — while a Rust GlobalAlloc hop adds
/// TWO OR THREE shim frames (current_frame_pointer's own frame, the
/// GlobalAlloc impl, `__rust_alloc`, the alloc crate's wrapper), and
/// the shims are not always in the symbol table (an address inside
/// `__rust_alloc` then resolves to the closest-below symbol — the
/// GlobalAlloc impl itself). The skip table names every frame the walk
/// can legitimately pass through while still inside the allocator; the
/// first frame resolving elsewhere is the allocating kernel function —
/// the address the heap-leak hunt needs.
///
/// GAP-4 filter (dbg-gaps, 2026-11-28): a frame is a candidate ONLY
/// when the symbol table resolves it (a real kernel-text symbol, with
/// ksyms::lookup's zero-size contiguity bound so an assembly label or
/// the table tail cannot "resolve" a junk value). A frame walk that
/// yields nothing resolvable returns 0 — `call_site=0x0`, the honest
/// no-origin answer (the former behavior fell back to the FIRST
/// NON-ZERO frame, so junk walk values like 0x400 / 0x1000 / a direct-
/// map heap pointer printed verbatim or wrapped onto
/// __boot_page_tables_end on x86_64). The resolution happens once per
/// DISTINCT frame through the verdict cache below; record-time cost on
/// the armed path is two relaxed loads per frame.
pub fn alloc_call_site(frames: &[u64]) -> u64 {
    // One pass, two candidates: the best origin is a frame in the
    // kernel's own rux:: namespace (trait impls render as "<rux::...")
    // that is not itself plumbing — the GlobalAlloc impl IS a rux::
    // frame, so the plumbing test runs first. A non-rux frame that is
    // not plumbing (early boot, foreign code) serves as the fallback
    // when no kernel frame is within the walk.
    //
    // 52nd session (oh-crash) — the verdicts are CACHED per frame
    // address. This classification used to run per EVENT: ksyms lookup
    // + name extraction + 13 substring searches per frame, on every
    // kmalloc/kfree record. That is the OH wedge's monopolist engine:
    // OH's tooling arms the kmem events through tracefs, every
    // allocation then paid 10-100+us of unpreemptible string matching
    // inside the allocator path, and under the boot's fork storms the
    // allocator CPUs became rolling monopolists (FROZEN-CPU TRUTH
    // probes caught tasks mid-StrSearcher/TwoWaySearcher/ksyms::name_at
    // with the RCU quiescent report frozen behind them — ohc21-ohc23).
    // The reference's kmalloc tracepoint records _RET_IP_, one pointer
    // with zero record-time symbol work; a per-frame verdict cache keeps
    // our (shim-climbing) classification but pays the symbolization
    // once per distinct site instead of once per allocation.
    let mut fallback = 0u64;
    for &f in frames {
        if f == 0 {
            break;
        }
        let (skip, is_rux) = plumbing_verdict(f);
        if skip {
            continue;
        }
        if is_rux {
            return f;
        }
        if fallback == 0 {
            fallback = f;
        }
    }
    fallback
}

/// Direct-mapped per-frame verdict cache for [`alloc_call_site`]:
/// key = the frame address, value = (skip?, rux?). 512 slots alias
/// by address bits — an alias recompute is correct, just cold. The
/// shim frames repeat on every allocation, so steady-state hit rate is
/// near 100% and the per-event cost drops to two relaxed loads per
/// frame. Invalid entries carry key 0 (frame addresses are never 0 —
/// the walk's own terminator).
///
/// `skip` = the frame is allocator plumbing OR does not resolve to a
/// kernel-text symbol (the GAP-4 filter: unresolved frames are never
/// candidates — they used to leak through as call_site junk on
/// x86_64). `rux` is only meaningful when `skip` is false.
fn plumbing_verdict(f: u64) -> (bool, bool) {
    use core::sync::atomic::Ordering::Relaxed;
    const N: usize = 512;
    static KEYS: [core::sync::atomic::AtomicU64; N] =
        [const { core::sync::atomic::AtomicU64::new(0) }; N];
    static PLUMB: [core::sync::atomic::AtomicBool; N] =
        [const { core::sync::atomic::AtomicBool::new(false) }; N];
    static RUX: [core::sync::atomic::AtomicBool; N] =
        [const { core::sync::atomic::AtomicBool::new(false) }; N];

    let idx = ((f >> 4) as usize) & (N - 1);
    if KEYS[idx].load(Relaxed) == f {
        return (PLUMB[idx].load(Relaxed), RUX[idx].load(Relaxed));
    }
    // Cold path (first sight of this frame): resolve + classify once.
    // SAFETY-free: ksyms::lookup is a plain sorted-table search.
    let verdict = match crate::debug::ksyms::lookup(f) {
        Some((name, _, _)) if !name.is_empty() => {
            let is_rux = name.starts_with("rux::") || name.starts_with("<rux::");
            let plumb = name.contains("mm::buddy_allocator")
                || name.contains("mm::small_alloc")
                || name.contains("debug::memwatch")
                || name.contains("debug::backtrace")
                || name.contains("__rust_alloc")
                || name.contains("__rust_dealloc")
                || name.contains("__rust_realloc")
                || name.contains("alloc::alloc::")
                || name.contains("alloc::raw_vec")
                || name.contains("alloc::vec")
                || name.contains("alloc::string")
                || name.contains("alloc::boxed")
                || name.contains("alloc::fmt")
                || name.contains("alloc::collections")
                || name.contains("alloc::sync");
            (plumb, is_rux)
        }
        // Unresolved or blank-named frames: not candidates (GAP-4).
        _ => (true, false),
    };
    // Publish key LAST (readers treat a stale key as miss and
    // recompute; a key published before its values would be a
    // correctness hole).
    PLUMB[idx].store(verdict.0, Relaxed);
    RUX[idx].store(verdict.1, Relaxed);
    KEYS[idx].store(f, Relaxed);
    verdict
}

/// Copy a `&'static str` (an IRQ action name) into the 16-byte comm
/// layout the irq events carry (truncating at 15 bytes + NUL, like
/// strscpy into TASK_COMM_LEN).
pub fn str_to_comm16(name: &str) -> [u8; COMM_LEN] {
    let mut out = [0u8; COMM_LEN];
    let n = name.len().min(COMM_LEN - 1);
    out[..n].copy_from_slice(&name.as_bytes()[..n]);
    out
}

// unsafe-home2 repatriation of the safe buffer() accessor from the
// audited trace edges file (atomic load only; verbatim).

impl TraceRing {
    /// The live slot buffer, as a raw pointer (the caller passes it
    /// back to slot/slot_mut; passing it explicitly keeps one coherent
    /// buffer per read pass instead of re-loading the atomic per slot).
    #[inline]
    pub(super) fn buffer(&self) -> *mut TraceRecord {
        self.records.load(Ordering::SeqCst)
    }
}
